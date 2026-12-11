// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! The configuration for the dataflow engine.

mod io;
mod resolve;
pub mod state_dir;
mod validate;

use crate::ExtensionId;
use crate::PipelineGroupId;
use crate::PipelineId;
use crate::TopicName;
use crate::codecs::CodecsConfig;
use crate::context::policy::ContextPolicy;
use crate::extension::ExtensionUserConfig;
use crate::health::HealthPolicy;
use crate::observed_state::ObservedStateSettings;
use crate::pipeline::telemetry::TelemetryConfig;
use crate::pipeline::{PipelineConfig, PipelineConnection, PipelineExtensions, PipelineNodes};
use crate::pipeline_group::PipelineGroupConfig;
use crate::policy::{ChannelCapacityPolicy, Policies, TelemetryPolicy};
use crate::topic::{TopicImplSelectionPolicy, TopicSpec};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

pub use self::resolve::{
    ResolvedOtelDataflowSpec, ResolvedPipelineConfig, ResolvedPipelineRole,
    SYSTEM_OBSERVABILITY_PIPELINE_ID, SYSTEM_PIPELINE_GROUP_ID,
};

#[cfg(test)]
use crate::error::Error;

/// Current engine configuration schema version.
pub const ENGINE_CONFIG_VERSION_V1: &str = "otel_dataflow/v1";

/// Root configuration for the pipeline engine.
/// Contains engine-level settings and all pipeline groups.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct OtelDataflowSpec {
    /// Version of the engine configuration schema.
    pub version: String,

    /// Top-level policy set.
    #[serde(default)]
    pub policies: Policies,

    /// Codec bindings and named configurations inherited by pipelines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codecs: Option<CodecsConfig>,

    /// Global topic declarations visible to all pipeline groups.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub topics: HashMap<TopicName, TopicSpec>,

    /// Engine-wide shared capability extensions visible to all pipeline groups.
    ///
    /// Separate from `engine.controller.extensions`, which are bootstrap-only
    /// controller hooks not exposed to pipeline nodes as capabilities.
    #[serde(default, skip_serializing_if = "PipelineExtensions::is_empty")]
    pub extensions: PipelineExtensions,

    /// Engine-wide runtime declarations.
    #[serde(default)]
    pub engine: EngineConfig,

    /// All groups managed by this engine, keyed by group ID.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub groups: HashMap<PipelineGroupId, PipelineGroupConfig>,
}

impl OtelDataflowSpec {
    /// Returns a clone of this engine config with every node's and
    /// extension's credential header values redacted, for safe exposure
    /// through the admin config snapshot API (`GET /api/v1/config`). This
    /// covers both pipeline groups and engine-scoped config. See
    /// [`PipelineConfig::redacted_for_snapshot`] and
    /// [`EngineConfig::redacted_for_snapshot`] (the latter enumerates the
    /// engine subtrees). The stored config is left
    /// unchanged.
    #[must_use]
    pub fn redacted_for_snapshot(&self) -> OtelDataflowSpec {
        let mut redacted = self.clone();
        redacted.extensions = redacted.extensions.redacted_for_snapshot();
        redacted.engine = redacted.engine.redacted_for_snapshot();
        for group in redacted.groups.values_mut() {
            *group = group.redacted_for_snapshot();
        }
        redacted
    }

    /// Returns `true` if any engine-scoped or group-scoped capability extension is declared.
    #[must_use]
    pub fn has_scoped_extensions(&self) -> bool {
        !self.extensions.is_empty()
            || self
                .groups
                .values()
                .any(|group| !group.extensions.is_empty())
    }

    /// Returns extension declaration layers ordered broadest-to-narrowest:
    /// engine, then group, and optionally pipeline.
    fn extension_scope_layers<'a>(
        &'a self,
        pipeline_group_id: &PipelineGroupId,
        pipeline_id: Option<&PipelineId>,
    ) -> Vec<ExtensionScopeLayer<'a>> {
        let pipeline_group = self
            .groups
            .get(pipeline_group_id)
            .expect("requested extension scope group must exist");
        let mut layers = vec![
            ExtensionScopeLayer {
                path: "extensions".to_owned(),
                extensions: &self.extensions,
            },
            ExtensionScopeLayer {
                path: format!("groups.{pipeline_group_id}.extensions"),
                extensions: &pipeline_group.extensions,
            },
        ];
        if let Some(pipeline_id) = pipeline_id {
            let pipeline = pipeline_group
                .pipelines
                .get(pipeline_id)
                .expect("requested extension scope pipeline must exist");
            layers.push(ExtensionScopeLayer {
                path: format!("groups.{pipeline_group_id}.pipelines.{pipeline_id}.extensions"),
                extensions: pipeline.extensions(),
            });
        }
        layers
    }

    /// Returns layers ordered broadest-to-narrowest: engine, then group, then pipeline.
    /// When`pipeline_id` is `None`, only engine and group layers are returned
    fn context_policy_layers<'a>(
        &'a self,
        pipeline_group_id: &PipelineGroupId,
        pipeline_id: Option<&PipelineId>,
    ) -> Vec<ContextPolicyLayer<'a>> {
        let pipeline_group = self
            .groups
            .get(pipeline_group_id)
            .expect("requested context policy group must exist");
        let mut layers = vec![ContextPolicyLayer {
            path: "policies".to_owned(),
            context: self.policies.context.as_ref(),
        }];
        layers.push(ContextPolicyLayer {
            path: format!("groups.{pipeline_group_id}.policies"),
            context: pipeline_group
                .policies
                .as_ref()
                .and_then(|policies| policies.context.as_ref()),
        });
        if let Some(pipeline_id) = pipeline_id {
            let pipeline = pipeline_group
                .pipelines
                .get(pipeline_id)
                .expect("requested context policy pipeline must exist");
            layers.push(ContextPolicyLayer {
                path: format!("groups.{pipeline_group_id}.pipelines.{pipeline_id}.policies"),
                context: pipeline
                    .policies()
                    .and_then(|policies| policies.context.as_ref()),
            });
        }
        layers
    }
}

/// A single tier in the context-policy inheritance chain.
///
/// Context policies are declared at three nesting levels in the config:
/// - engine-wide (`policies.context`)
/// - per-group (`groups.<id>.policies.context`)
/// - per-pipeline (`groups.<id>.pipelines.<id>.policies.context`).
///
/// This captures one of these levels together with its config `path`.
struct ContextPolicyLayer<'a> {
    /// Dot-delimited path to this layer's policy section in the user config
    /// (e.g. `"groups.default.policies"`), included in validation error messages to identify the
    /// declaration site.
    path: String,
    context: Option<&'a ContextPolicy>,
}

/// A single tier in the extension declaration hierarchy.
///
/// Capability extensions can be declared at three nesting levels in the config:
/// - engine-wide (`extensions`)
/// - per-group (`groups.<id>.extensions`)
/// - per-pipeline (`groups.<id>.pipelines.<id>.extensions`).
struct ExtensionScopeLayer<'a> {
    path: String,
    extensions: &'a PipelineExtensions,
}

/// Top-level engine configuration section.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EngineConfig {
    /// Optional absolute state root. Linux only; immutable until engine restart.
    /// No default or implicit environment lookup. Legacy checkpoints are not migrated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<std::path::PathBuf>,

    /// Optional HTTP admin server configuration.
    pub http_admin: Option<HttpAdminSettings>,

    /// Telemetry backend configuration shared across pipelines.
    #[serde(default)]
    pub telemetry: TelemetryConfig,

    /// Observed state store settings shared across pipelines.
    #[serde(default)]
    pub observed_state: ObservedStateSettings,

    /// Engine-wide topic runtime settings.
    #[serde(default)]
    pub topics: EngineTopicsConfig,

    /// Engine-wide runtime settings.
    #[serde(default)]
    pub runtime: EngineRuntimeConfig,

    /// Controller-owned runtime extensions.
    #[serde(default, skip_serializing_if = "EngineControllerConfig::is_empty")]
    pub controller: EngineControllerConfig,

    /// Engine observability declarations.
    #[serde(default)]
    pub observability: EngineObservabilityConfig,

    /// Opaque metadata for applications that embed the dataflow engine.
    ///
    /// The engine ignores this field entirely -- embedding binaries can
    /// read namespaced keys for their own engine-level concerns
    /// (remote management, auth, fleet coordination, etc.).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[schemars(extend("x-kubernetes-preserve-unknown-fields" = true))]
    pub custom: HashMap<String, Value>,
}

impl EngineConfig {
    /// Returns a clone of this engine config with credential header values
    /// redacted from the engine-scoped config that the admin/config snapshot
    /// API (`GET /api/v1/config`) exposes. Three engine subtrees carry raw,
    /// header-bearing config and are redacted with the same policy as pipeline
    /// nodes/extensions:
    ///
    /// - `controller.extensions` -- controller-owned extensions whose `config`
    ///   is the same opaque [`Value`] as a node's. See
    ///   [`ControllerExtensions::redacted_for_snapshot`].
    /// - `observability.pipeline.nodes` and `observability.pipeline.extensions`
    ///   -- the engine observability pipeline's components.
    /// - `custom` -- opaque, freeform metadata the engine never interprets, but
    ///   the most likely place an embedder stashes arbitrary config (including
    ///   auth `headers`). The whole map is walked with the same
    ///   `redact_secret_headers` helper
    ///   used by the structured arms, so any value under a `headers` key -- map
    ///   or `[{key, value}]` list form, at any depth, including a top-level
    ///   `custom.headers` -- is masked. Matching is on the conventional
    ///   lowercase `headers` key only.
    ///
    /// The remaining strongly-typed engine settings (`telemetry`,
    /// `observed_state`, `topics`) have no opaque `headers`-bearing config, so
    /// none are touched. Metric exporter credentials that previously lived
    /// under `telemetry` now belong to `observability.pipeline.nodes` and are
    /// covered by that subtree's redaction above.
    /// This masks credential *header* values only; other secret classes that can
    /// appear in raw config (inline TLS keys, proxy URLs with embedded
    /// passwords, component-specific secrets, and credentials hidden under
    /// non-`headers` or case-variant keys) are out of scope here and tracked in
    /// #3347. The stored config is left unchanged.
    #[must_use]
    pub fn redacted_for_snapshot(&self) -> EngineConfig {
        let mut redacted = self.clone();
        redacted.controller.extensions = redacted.controller.extensions.redacted_for_snapshot();
        redacted.observability.pipeline.nodes = redacted
            .observability
            .pipeline
            .nodes
            .redacted_for_snapshot();
        redacted.observability.pipeline.extensions = redacted
            .observability
            .pipeline
            .extensions
            .redacted_for_snapshot();
        // Redact `headers` anywhere in the freeform `custom` metadata. Wrap the
        // whole map into one `Value::Object` so a top-level key literally named
        // `headers` is matched the same way it is in the structured arms: the
        // helper only masks a `headers` key found as a *child* of the object it
        // is handed, so walking each value individually would drop that
        // top-level key layer and leak `custom.headers.*`.
        let mut custom = Value::Object(std::mem::take(&mut redacted.custom).into_iter().collect());
        crate::node::redact_secret_headers(&mut custom);
        if let Value::Object(map) = custom {
            redacted.custom = map.into_iter().collect();
        }
        redacted
    }
}

/// Controller-specific configuration.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EngineControllerConfig {
    /// Controller-level extensions started by the embedding application.
    ///
    /// These extensions run with controller handles and are not exposed to
    /// pipeline nodes as extension capabilities.
    #[serde(default, skip_serializing_if = "ControllerExtensions::is_empty")]
    pub extensions: ControllerExtensions,
}

impl EngineControllerConfig {
    /// Returns true if the controller configuration is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.extensions.is_empty()
    }
}

/// A collection of controller-level extensions, keyed by extension ID.
///
/// Controller extensions are protocol-neutral bootstrap hooks for applications
/// embedding the dataflow engine. The engine owns the common config envelope
/// (`type`, optional `description`, opaque `config`), while the embedding
/// application decides which extension factories to register for each type.
#[derive(Debug, Clone, Serialize, JsonSchema, Default, PartialEq)]
#[serde(transparent)]
pub struct ControllerExtensions(HashMap<ExtensionId, Arc<ExtensionUserConfig>>);

// Keep a custom deserializer instead of deriving `Deserialize` so YAML/JSON
// bootstrap configs get the same duplicate-key protection as pipeline-level
// extension maps. The inner storage uses `Arc<ExtensionUserConfig>` so
// controller extensions can share the parsed config envelope without cloning
// potentially large opaque payloads.
impl<'de> Deserialize<'de> for ControllerExtensions {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::{MapAccess, Visitor};
        use std::fmt;

        struct NoDupExtensionVisitor;

        impl<'de> Visitor<'de> for NoDupExtensionVisitor {
            type Value = ControllerExtensions;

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
                Ok(ControllerExtensions(result))
            }
        }

        deserializer.deserialize_map(NoDupExtensionVisitor)
    }
}

impl ControllerExtensions {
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

    /// Returns a clone of these controller extensions with every extension's
    /// credential header values redacted, for safe exposure through the
    /// admin/config snapshot APIs. See
    /// [`ExtensionUserConfig::redacted_for_snapshot`]. The stored config is left
    /// unchanged.
    #[must_use]
    pub fn redacted_for_snapshot(&self) -> ControllerExtensions {
        let mut redacted = self.clone();
        for extension in redacted.0.values_mut() {
            *extension = Arc::new(extension.redacted_for_snapshot());
        }
        redacted
    }
}

impl IntoIterator for ControllerExtensions {
    type Item = (ExtensionId, Arc<ExtensionUserConfig>);
    type IntoIter = std::collections::hash_map::IntoIter<ExtensionId, Arc<ExtensionUserConfig>>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl FromIterator<(ExtensionId, Arc<ExtensionUserConfig>)> for ControllerExtensions {
    fn from_iter<T: IntoIterator<Item = (ExtensionId, Arc<ExtensionUserConfig>)>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

/// Engine-wide topic runtime settings.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EngineTopicsConfig {
    /// Default topic implementation selection policy.
    #[serde(default)]
    pub impl_selection: TopicImplSelectionPolicy,
}

/// Engine-wide runtime settings.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EngineRuntimeConfig {
    /// Advanced startup-only Tokio settings shared by all pipeline instances.
    /// Omit to keep Tokio's scheduler defaults with task poll timing disabled.
    #[serde(default)]
    pub tokio: TokioRuntimeSettings,
}

/// Maximum entries per Tokio I/O event buffer. Each pipeline instance reserves its own buffers.
pub const MAX_LOCAL_RUNTIME_IO_EVENTS: usize = 4096;

/// Settings for pipeline-local Tokio `LocalRuntime` instances.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TokioRuntimeSettings {
    /// Scheduler ticks (not milliseconds) between timer and I/O checks while tasks are runnable.
    ///
    /// Smaller values favor I/O and timer responsiveness under load; larger values
    /// reduce driver checks but may delay wakeups. Omit to use Tokio's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_interval: Option<u32>,

    /// Maximum I/O readiness events returned by one driver poll, not pipeline records.
    ///
    /// Larger batches drain bursts in fewer passes; smaller ones return to runnable
    /// tasks sooner. Omit to use Tokio's default.
    /// Valid overrides are 1 through 4096, inclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = MAX_LOCAL_RUNTIME_IO_EVENTS))]
    pub max_io_events_per_tick: Option<usize>,

    /// Maximum I/O readiness events processed by a nonblocking driver poll.
    ///
    /// A smaller busy batch can improve ready-task responsiveness under I/O
    /// bursts without reducing idle-poll batching. Too small a value can
    /// increase driver polls and reduce throughput; tune against real traffic.
    /// When omitted, Tokio uses `max_io_events_per_tick` for both cases.
    /// Valid overrides are 1 through 4096, inclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = MAX_LOCAL_RUNTIME_IO_EVENTS))]
    pub max_io_events_per_busy_tick: Option<usize>,

    /// Times individual task polls, not I/O waits or end-to-end pipeline latency.
    ///
    /// Disabled by default. Enabling timing adds two clock reads per poll, even
    /// when `policies.telemetry.tokio_metrics` disables reporting. Requires a
    /// binary built with `RUSTFLAGS="--cfg tokio_unstable"`.
    #[serde(default)]
    pub task_poll_time_histogram: bool,
}

impl TokioRuntimeSettings {
    /// Checks numeric overrides without constructing a runtime or allocating I/O buffers.
    #[must_use]
    pub fn validation_errors(&self, path_prefix: &str) -> Vec<String> {
        let mut errors = Vec::new();
        if matches!(self.event_interval, Some(0)) {
            errors.push(format!(
                "{path_prefix}.event_interval must be greater than 0"
            ));
        }
        for (field, value) in [
            ("max_io_events_per_tick", self.max_io_events_per_tick),
            (
                "max_io_events_per_busy_tick",
                self.max_io_events_per_busy_tick,
            ),
        ] {
            match value {
                Some(0) => errors.push(format!("{path_prefix}.{field} must be greater than 0")),
                Some(n) if n > MAX_LOCAL_RUNTIME_IO_EVENTS => errors.push(format!(
                    "{path_prefix}.{field} must not exceed {MAX_LOCAL_RUNTIME_IO_EVENTS} (got {n})"
                )),
                _ => {}
            }
        }
        errors
    }
}

/// Engine observability declarations.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EngineObservabilityConfig {
    /// Dedicated observability pipeline for the engine.
    ///
    /// When omitted, the engine installs a pipeline that provides a console
    /// route for explicitly enabled ITS logs and continuously consumes internal
    /// metrics with a no-op exporter.
    #[serde(default)]
    pub pipeline: EngineObservabilityPipelineConfig,
}

/// Canonical URN for the internal telemetry receiver required by the engine
/// observability pipeline.
///
/// This constant lives in the config crate so configuration validation and
/// downstream runtime crates can share it without depending on the receiver
/// implementation crate.
pub const INTERNAL_TELEMETRY_RECEIVER_URN: &str = "urn:otel:receiver:internal_telemetry";

/// Configuration for the dedicated engine observability pipeline.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EngineObservabilityPipelineConfig {
    /// Codec bindings and definitions overriding the root scope for observability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codecs: Option<CodecsConfig>,
    /// Optional policy set for this observability pipeline.
    ///
    /// Note: resources policy is intentionally unsupported for observability for now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policies: Option<EngineObservabilityPolicies>,

    /// Nodes of the observability pipeline.
    #[serde(default)]
    pub nodes: PipelineNodes,

    /// Extensions scoped to the observability pipeline.
    #[serde(default, skip_serializing_if = "PipelineExtensions::is_empty")]
    pub extensions: PipelineExtensions,

    /// Explicit graph connections for observability nodes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connections: Vec<PipelineConnection>,
}

impl Default for EngineObservabilityPipelineConfig {
    fn default() -> Self {
        serde_json::from_value(serde_json::json!({
            "nodes": {
                "internal_telemetry": {
                    "type": INTERNAL_TELEMETRY_RECEIVER_URN,
                    "config": {}
                },
                "signal_router": {
                    "type": "urn:otel:processor:type_router",
                    "outputs": ["logs", "metrics"],
                    "config": {}
                },
                "logs_console": {
                    "type": "urn:otel:exporter:console",
                    "config": {}
                },
                "metrics_noop": {
                    "type": "urn:otel:exporter:noop",
                    "config": {}
                }
            },
            "connections": [
                { "from": "internal_telemetry", "to": "signal_router" },
                { "from": "signal_router[\"logs\"]", "to": "logs_console" },
                { "from": "signal_router[\"metrics\"]", "to": "metrics_noop" }
            ]
        }))
        .expect("built-in observability pipeline must be valid")
    }
}

impl EngineObservabilityPipelineConfig {
    /// Converts this config into a runtime [`PipelineConfig`].
    #[must_use]
    pub fn into_pipeline_config(self) -> PipelineConfig {
        PipelineConfig::for_observability_pipeline(
            self.policies
                .map(EngineObservabilityPolicies::into_policies),
            self.codecs,
            self.nodes,
            self.extensions,
            self.connections,
        )
    }
}

/// Policy declarations allowed on the dedicated engine observability pipeline.
///
/// Note: `resources` is intentionally not supported yet for observability.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EngineObservabilityPolicies {
    /// Channel capacity policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) channel_capacity: Option<ChannelCapacityPolicy>,
    /// Health policy used by observed-state liveness/readiness evaluation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) health: Option<HealthPolicy>,
    /// Runtime telemetry policy controlling pipeline-local metric collection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) telemetry: Option<TelemetryPolicy>,
}

impl EngineObservabilityPolicies {
    #[must_use]
    pub(crate) fn into_policies(self) -> Policies {
        Policies {
            channel_capacity: self.channel_capacity,
            health: self.health,
            telemetry: self.telemetry,
            resources: None,
            runtime_recovery: None,
            transport_headers: None,
            authorized_identity: None,
            context: None,
        }
    }

    #[must_use]
    pub(crate) fn validation_errors(&self, path_prefix: &str) -> Vec<String> {
        self.clone().into_policies().validation_errors(path_prefix)
    }
}

/// Configuration for the HTTP admin endpoints.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HttpAdminSettings {
    /// Whether to start the HTTP admin server. Defaults to true.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// The address to bind the HTTP server to (e.g., "127.0.0.1:8080").
    #[serde(default = "default_bind_address")]
    pub bind_address: String,
}

impl Default for HttpAdminSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            bind_address: default_bind_address(),
        }
    }
}

const fn default_true() -> bool {
    true
}

fn default_bind_address() -> String {
    "127.0.0.1:8080".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kube::{CustomResource, CustomResourceExt};
    use std::fmt::Write;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Scenario: HTTP admin settings are omitted, null, empty, bind-only, or explicitly enabled/disabled.
    /// Guarantees: YAML and JSON keep admin enabled by default and preserve an explicit opt-out.
    #[test]
    fn http_admin_enabled_defaults_and_roundtrips() {
        assert!(HttpAdminSettings::default().enabled);
        for (yaml, expected_enabled, expected_bind) in [
            ("{}", true, "127.0.0.1:8080"),
            ("http_admin: null", true, "127.0.0.1:8080"),
            ("http_admin: {}", true, "127.0.0.1:8080"),
            (
                "http_admin:\n  bind_address: '127.0.0.1:18080'",
                true,
                "127.0.0.1:18080",
            ),
            ("http_admin:\n  enabled: true", true, "127.0.0.1:8080"),
            ("http_admin:\n  enabled: false", false, "127.0.0.1:8080"),
        ] {
            let value: Value = serde_yaml::from_str(yaml).expect("valid settings");
            let from_yaml: EngineConfig = serde_yaml::from_str(yaml).expect("valid YAML config");
            let from_json: EngineConfig = serde_json::from_value(value).expect("valid JSON config");
            assert_eq!(from_yaml, from_json);
            let settings = from_yaml.http_admin.clone().unwrap_or_default();
            assert_eq!(settings.enabled, expected_enabled);
            assert_eq!(settings.bind_address, expected_bind);

            let serialized = serde_json::to_string(&from_yaml).expect("config serializes");
            let roundtrip: EngineConfig =
                serde_json::from_str(&serialized).expect("serialized config parses");
            assert_eq!(roundtrip, from_yaml);
        }
    }

    fn valid_engine_yaml(version: &str) -> String {
        format!(
            r#"
version: {version}
engine: {{}}
groups:
  default:
    pipelines:
      main:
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
"#
        )
    }

    fn context_engine_yaml(
        engine_entries: Option<&str>,
        group_entries: Option<&str>,
        pipeline_entries: Option<&str>,
    ) -> String {
        let mut yaml = format!("version: {ENGINE_CONFIG_VERSION_V1}\n");
        if let Some(entries) = engine_entries {
            writeln!(yaml, "policies:\n  context:\n    entries: {entries}")
                .expect("writing to a String cannot fail");
        }
        yaml.push_str("engine: {}\ngroups:\n  default:\n");
        if let Some(entries) = group_entries {
            writeln!(
                yaml,
                "    policies:\n      context:\n        entries: {entries}"
            )
            .expect("writing to a String cannot fail");
        }
        yaml.push_str("    pipelines:\n      main:\n");
        if let Some(entries) = pipeline_entries {
            writeln!(
                yaml,
                "        policies:\n          context:\n            entries: {entries}"
            )
            .expect("writing to a String cannot fail");
        }
        yaml.push_str(
            r#"        nodes:
          receiver: {type: "urn:test:receiver:example", config: null}
          exporter: {type: "urn:test:exporter:example", config: null}
        connections: [{from: receiver, to: exporter}]
"#,
        );
        yaml
    }

    #[test]
    fn redacted_for_snapshot_masks_node_headers_across_groups() {
        let yaml = r#"
version: otel_dataflow/v1
engine: {}
groups:
  default:
    pipelines:
      main:
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config:
              endpoint: "https://backend.example"
              headers:
                authorization: "Bearer super-secret-token"
        connections:
          - from: receiver
            to: exporter
"#;
        let spec = OtelDataflowSpec::from_yaml(yaml).expect("spec should parse and validate");
        let redacted = spec.redacted_for_snapshot();

        let redacted_json = serde_json::to_string(&redacted).expect("redacted spec serializes");
        assert!(
            !redacted_json.contains("Bearer super-secret-token"),
            "credential must not survive redaction: {redacted_json}"
        );
        assert!(
            redacted_json.contains(crate::node::REDACTED_HEADER_VALUE),
            "redaction placeholder should be present: {redacted_json}"
        );

        // Redaction is a copy: the original snapshot keeps the cleartext for the
        // controller's own use (it is never the thing serialized to clients).
        let original_json = serde_json::to_string(&spec).expect("spec serializes");
        assert!(
            original_json.contains("Bearer super-secret-token"),
            "original spec must retain the cleartext credential"
        );
    }

    #[test]
    fn redacted_for_snapshot_masks_engine_scoped_headers() {
        // `/api/v1/config` serializes the whole spec, including engine-scoped
        // config. Controller extensions and the engine observability pipeline's
        // nodes carry raw header-bearing config, so redaction must reach them
        // too -- not just `groups`. Deserialize directly (no validation) to keep
        // the test focused on redaction.
        let yaml = r#"
version: otel_dataflow/v1
engine:
  controller:
    extensions:
      ctrl_auth:
        type: "urn:otap:extension:headers_setter"
        config:
          headers:
            authorization: "Bearer controller-super-secret"
  observability:
    pipeline:
      extensions:
        obs_auth:
          type: "urn:otel:extension:headers_setter"
          config:
            headers:
              authorization: "Bearer observability-extension-super-secret"
      nodes:
        obs_exporter:
          type: "urn:otel:exporter:otlp"
          config:
            headers:
              authorization: "Bearer observability-super-secret"
"#;
        let spec: OtelDataflowSpec = serde_yaml::from_str(yaml).expect("spec should deserialize");
        let redacted = spec.redacted_for_snapshot();

        let redacted_json = serde_json::to_string(&redacted).expect("redacted spec serializes");
        assert!(
            !redacted_json.contains("controller-super-secret"),
            "controller extension credential must not survive redaction: {redacted_json}"
        );
        assert!(
            !redacted_json.contains("observability-super-secret"),
            "observability node credential must not survive redaction: {redacted_json}"
        );
        assert!(
            !redacted_json.contains("observability-extension-super-secret"),
            "observability extension credential must not survive redaction: {redacted_json}"
        );
        assert!(
            redacted_json.contains(crate::node::REDACTED_HEADER_VALUE),
            "redaction placeholder should be present: {redacted_json}"
        );

        // Redaction is a copy: the stored spec keeps the cleartext for the
        // controller's own use (it is never the thing serialized to clients).
        let original_json = serde_json::to_string(&spec).expect("spec serializes");
        assert!(
            original_json.contains("controller-super-secret")
                && original_json.contains("observability-super-secret")
                && original_json.contains("observability-extension-super-secret"),
            "original spec must retain the cleartext credentials: {original_json}"
        );
    }

    #[test]
    fn redacted_for_snapshot_masks_headers_under_engine_custom() {
        // `engine.custom` is freeform metadata the engine never interprets, but
        // `/api/v1/config` still serializes it -- so auth `headers` an embedder
        // stashes there must be masked too, matching the policy applied to the
        // structured engine arms. The whole map is treated as one object so a
        // *top-level* `custom.headers` is caught just like a nested one, and the
        // list form (`[{key, value}]`) and non-object scalars are handled.
        let yaml = r#"
version: otel_dataflow/v1
engine:
  custom:
    headers:
      authorization: "Bearer toplevel-super-secret"
    fleet_management:
      endpoint: "https://fleet.example/api"
      headers:
        authorization: "Bearer nested-super-secret"
    setter:
      headers:
        - key: Authorization
          value: "Bearer list-super-secret"
    schema_version: 3
"#;
        let spec: OtelDataflowSpec = serde_yaml::from_str(yaml).expect("spec should deserialize");
        let redacted = spec.redacted_for_snapshot();

        let redacted_json = serde_json::to_string(&redacted).expect("redacted spec serializes");
        // Top-level (map form), nested, and list-form `headers` under `custom`
        // must all be masked.
        for secret in [
            "toplevel-super-secret",
            "nested-super-secret",
            "list-super-secret",
        ] {
            assert!(
                !redacted_json.contains(secret),
                "custom header credential `{secret}` must not survive redaction: {redacted_json}"
            );
        }
        assert!(
            redacted_json.contains(crate::node::REDACTED_HEADER_VALUE),
            "redaction placeholder should be present: {redacted_json}"
        );
        // Non-header values under `custom`, including non-object scalars, are
        // preserved.
        assert!(
            redacted_json.contains("https://fleet.example/api")
                && redacted_json.contains("schema_version"),
            "non-header custom values must be preserved: {redacted_json}"
        );

        // Redaction is a copy: the stored spec keeps the cleartext.
        let original_json = serde_json::to_string(&spec).expect("spec serializes");
        for secret in [
            "toplevel-super-secret",
            "nested-super-secret",
            "list-super-secret",
        ] {
            assert!(
                original_json.contains(secret),
                "original spec must retain cleartext `{secret}`: {original_json}"
            );
        }
    }

    fn write_temp_file(ext: &str, contents: &str) -> PathBuf {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after unix epoch")
            .as_nanos();
        let sequence = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "otel-arrow-dfe-config-engine-tests-{}-{}-{}.{}",
            std::process::id(),
            suffix,
            sequence,
            ext
        ));
        fs::write(&path, contents).expect("failed to write temporary test file");
        path
    }

    #[test]
    fn from_yaml_requires_version_field() {
        let yaml = r#"
engine: {}
groups:
  default:
    pipelines:
      main:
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
"#;

        let err = OtelDataflowSpec::from_yaml(yaml).unwrap_err();
        match err {
            Error::DeserializationError { details, .. } => {
                assert!(details.contains("missing field `version`"));
            }
            other => panic!("expected deserialization error, got: {other:?}"),
        }
    }

    #[test]
    fn from_yaml_accepts_supported_version() {
        let yaml = valid_engine_yaml(ENGINE_CONFIG_VERSION_V1);
        let config = OtelDataflowSpec::from_yaml(&yaml).expect("v1 config should be accepted");
        assert_eq!(config.version, ENGINE_CONFIG_VERSION_V1);
    }

    #[test]
    fn from_yaml_accepts_controller_extension_bootstrap_with_empty_groups() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  controller:
    extensions:
      remote_control:
        type: "urn:test:extension:remote_control"
        config:
          endpoint: "https://controller.example.com"
groups: {}
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("bootstrap config should parse");
        assert!(config.groups.is_empty());
        let extension = config
            .engine
            .controller
            .extensions
            .get("remote_control")
            .expect("controller extension should be present");
        assert_eq!(
            extension.r#type.as_str(),
            "urn:test:extension:remote_control"
        );
        assert_eq!(
            extension.config["endpoint"],
            "https://controller.example.com"
        );
    }

    #[test]
    fn from_yaml_accepts_missing_groups() {
        let yaml = r#"
version: otel_dataflow/v1
engine: {}
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("bootstrap config should parse");
        assert!(config.groups.is_empty());
    }

    #[test]
    fn from_yaml_rejects_unsupported_version() {
        let yaml = valid_engine_yaml("otel_dataflow/v2");
        let err = OtelDataflowSpec::from_yaml(&yaml).unwrap_err();
        assert!(
            err.to_string()
                .contains("unsupported engine config version `otel_dataflow/v2`")
        );
    }

    #[test]
    fn from_yaml_accepts_observability_pipeline() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  observability:
    pipeline:
      nodes:
        itr:
          type: "urn:otel:receiver:internal_telemetry"
          config: {}
        sink:
          type: "urn:otel:exporter:console"
          config: {}
      connections:
        - from: itr
          to: sink
groups:
  default:
    pipelines:
      main:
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
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse");
        assert_eq!(
            config
                .engine
                .observability
                .pipeline
                .nodes
                .iter()
                .filter(|(_, node)| node.r#type.as_str() == INTERNAL_TELEMETRY_RECEIVER_URN)
                .count(),
            1
        );
    }

    /// Scenario: a configuration omits `engine.observability` entirely.
    /// Guarantees: the exact built-in nodes, router outputs, and signal routes are installed.
    #[test]
    fn from_yaml_installs_default_observability_pipeline() {
        let config = OtelDataflowSpec::from_yaml(
            r#"
version: otel_dataflow/v1
groups: {}
"#,
        )
        .expect("default observability pipeline should be valid");
        assert_eq!(
            serde_json::to_value(&config.engine.observability.pipeline)
                .expect("default pipeline should serialize"),
            serde_json::json!({
                "nodes": {
                    "internal_telemetry": {
                        "type": "urn:otel:receiver:internal_telemetry",
                        "config": {}
                    },
                    "signal_router": {
                        "type": "urn:otel:processor:type_router",
                        "outputs": ["logs", "metrics"],
                        "config": {}
                    },
                    "logs_console": {
                        "type": "urn:otel:exporter:console",
                        "config": {}
                    },
                    "metrics_noop": {
                        "type": "urn:otel:exporter:noop",
                        "config": {}
                    }
                },
                "connections": [
                    { "from": "internal_telemetry", "to": "signal_router" },
                    { "from": "signal_router[\"logs\"]", "to": "logs_console" },
                    { "from": "signal_router[\"metrics\"]", "to": "metrics_noop" }
                ]
            })
        );
    }

    /// Scenario: a configuration explicitly disables the observability pipeline with null.
    /// Guarantees: deserialization rejects removal of the mandatory pipeline.
    #[test]
    fn from_yaml_rejects_null_observability_pipeline() {
        let error = OtelDataflowSpec::from_yaml(
            r#"
version: otel_dataflow/v1
engine:
  observability:
    pipeline: null
groups: {}
"#,
        )
        .expect_err("the observability pipeline cannot be disabled");

        assert!(
            error.to_string().contains("pipeline"),
            "unexpected validation error: {error}"
        );
    }

    /// Scenario: an observability pipeline contains one connected internal receiver.
    /// Guarantees: the mandatory receiver topology is accepted.
    #[test]
    fn from_yaml_accepts_observability_pipeline_with_one_internal_receiver() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  observability:
    pipeline:
      nodes:
        itr:
          type: "receiver:internal_telemetry"
          config:
            metrics: {}
        sink:
          type: "exporter:console"
          config: {}
      connections:
        - from: itr
          to: sink
groups: {}
"#;

        let _config = OtelDataflowSpec::from_yaml(yaml).expect("ITS metrics config should parse");
    }

    /// Scenario: an observability pipeline declares an extension and binds its capability.
    /// Guarantees: parsing and conversion retain the pipeline-scoped extension.
    #[test]
    fn from_yaml_accepts_observability_pipeline_extensions_and_capability_bindings() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  observability:
    pipeline:
      nodes:
        itr:
          type: "receiver:internal_telemetry"
          config:
            metrics: {}
        sink:
          type: "exporter:otlp_grpc"
          capabilities:
            bearer_token_provider: auth
          config:
            grpc_endpoint: "https://example.com:4317"
      extensions:
        auth:
          type: "urn:microsoft:extension:azure_identity_auth"
          config:
            method: managed_identity
            scope: "https://example.com/.default"
      connections:
        - from: itr
          to: sink
groups: {}
"#;

        let config = OtelDataflowSpec::from_yaml(yaml)
            .expect("observability extension and capability binding should be valid");
        let pipeline = config.engine.observability.pipeline.into_pipeline_config();

        assert_eq!(pipeline.extensions().len(), 1);
        assert!(pipeline.extensions().contains_key("auth"));
    }

    /// Scenario: a regular pipeline binds an extension declared by the observability pipeline.
    /// Guarantees: validation rejects cross-pipeline capability binding.
    #[test]
    fn from_yaml_does_not_expose_observability_extensions_to_regular_pipelines() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  observability:
    pipeline:
      extensions:
        auth:
          type: "urn:microsoft:extension:azure_identity_auth"
          config: {}
groups:
  default:
    pipelines:
      main:
        nodes:
          receiver:
            type: "receiver:otlp"
            config: {}
          exporter:
            type: "exporter:otlp_grpc"
            capabilities:
              bearer_token_provider: auth
            config:
              grpc_endpoint: "https://example.com:4317"
        connections:
          - from: receiver
            to: exporter
"#;

        let error = OtelDataflowSpec::from_yaml(yaml)
            .expect_err("regular pipeline must not see observability extension");
        assert!(
            error.to_string().contains(
                "binds capability 'bearer_token_provider' to extension 'auth', but no extension"
            ),
            "unexpected validation error: {error}"
        );
    }

    /// Scenario: a configuration uses the removed engine telemetry metrics field.
    /// Guarantees: startup rejects the legacy SDK configuration instead of ignoring it.
    #[test]
    fn from_yaml_rejects_legacy_metrics_configuration() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  telemetry:
    metrics:
      provider: its
groups: {}
"#;

        let err = OtelDataflowSpec::from_yaml(yaml)
            .expect_err("legacy SDK metrics configuration must be rejected");
        assert!(
            err.to_string().contains("unknown field `metrics`"),
            "unexpected validation error: {err}"
        );
    }

    /// Scenario: an observability pipeline contains no internal telemetry receiver.
    /// Guarantees: validation rejects the pipeline because metrics are always consumed.
    #[test]
    fn from_yaml_rejects_observability_without_internal_receiver() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  observability:
    pipeline:
      nodes:
        source:
          type: "urn:test:receiver:example"
          config: {}
        sink:
          type: "exporter:console"
          config: {}
      connections:
        - from: source
          to: sink
groups: {}
"#;

        let err = OtelDataflowSpec::from_yaml(yaml)
            .expect_err("observability without an internal receiver must be rejected");
        assert!(
            err.to_string()
                .contains("requires exactly one internal telemetry receiver; found 0"),
            "unexpected validation error: {err}"
        );
    }

    /// Scenario: an observability pipeline contains multiple internal receivers.
    /// Guarantees: validation rejects the ambiguous telemetry source topology.
    #[test]
    fn from_yaml_rejects_observability_pipeline_with_multiple_internal_receivers() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  observability:
    pipeline:
      nodes:
        itr_a:
          type: "receiver:internal_telemetry"
          config:
            metrics: {}
        itr_b:
          type: "urn:otel:receiver:internal_telemetry"
          config:
            metrics: {}
        sink:
          type: "exporter:console"
          config: {}
      connections:
        - from: itr_a
          to: sink
        - from: itr_b
          to: sink
groups: {}
"#;

        let err = OtelDataflowSpec::from_yaml(yaml)
            .expect_err("ITS metrics with multiple receivers must be rejected");
        assert!(
            err.to_string().contains("found 2"),
            "unexpected validation error: {err}"
        );
    }

    /// Scenario: the internal telemetry receiver has no downstream connection.
    /// Guarantees: validation rejects it before graph pruning can hide the error.
    #[test]
    fn from_yaml_rejects_unconnected_internal_receiver() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  observability:
    pipeline:
      nodes:
        itr:
          type: "receiver:internal_telemetry"
          config:
            metrics: {}
        other_source:
          type: "urn:test:receiver:example"
          config: {}
        sink:
          type: "exporter:console"
          config: {}
      connections:
        - from: other_source
          to: sink
groups: {}
"#;

        let err = OtelDataflowSpec::from_yaml(yaml)
            .expect_err("an unconnected ITS receiver must be rejected before build pruning");
        assert!(
            err.to_string().contains(
                "internal telemetry receiver 'itr' must remain connected to a valid downstream path"
            ),
            "unexpected validation error: {err}"
        );
    }

    /// Scenario: the internal receiver feeds a processor chain with no exporter.
    /// Guarantees: validation rejects a source that graph pruning would remove.
    #[test]
    fn from_yaml_rejects_internal_receiver_connected_only_to_orphan_chain() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  observability:
    pipeline:
      nodes:
        itr:
          type: "receiver:internal_telemetry"
          config:
            metrics: {}
        orphan_processor:
          type: "urn:test:processor:example"
          config: {}
      connections:
        - from: itr
          to: orphan_processor
groups: {}
"#;

        let err = OtelDataflowSpec::from_yaml(yaml)
            .expect_err("an ITS receiver feeding an orphan chain must be rejected");
        assert!(
            err.to_string().contains(
                "internal telemetry receiver 'itr' must remain connected to a valid downstream path"
            ),
            "unexpected validation error: {err}"
        );
    }

    /// Scenario: receiver signals are omitted while an engine log provider uses ITS.
    /// Guarantees: omitted signals are treated as the default logs-and-metrics selection.
    #[test]
    fn from_yaml_defaults_internal_receiver_signals_for_its_logs() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  telemetry:
    logs:
      providers:
        engine: its
  observability:
    pipeline:
      nodes:
        itr:
          type: "receiver:internal_telemetry"
          config:
            metrics:
              interval: 2s
        sink:
          type: "exporter:console"
          config: {}
      connections:
        - from: itr
          to: sink
groups: {}
"#;

        let config = OtelDataflowSpec::from_yaml(yaml)
            .expect("default receiver signals should include logs");
        assert!(config.engine.telemetry.routes_logs_through_its());
    }

    /// Scenario: a receiver selects only metrics while log providers are omitted.
    /// Guarantees: the ConsoleAsync log defaults remain independent from ITS metrics.
    #[test]
    fn from_yaml_accepts_metrics_only_receiver_with_default_log_providers() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  observability:
    pipeline:
      nodes:
        itr:
          type: receiver:internal_telemetry
          config:
            signals: [metrics]
        sink:
          type: exporter:console
          config: {}
      connections:
        - from: itr
          to: sink
groups: {}
"#;

        let config = OtelDataflowSpec::from_yaml(yaml)
            .expect("metrics-only receiver should preserve default console logging");
        assert!(!config.engine.telemetry.routes_logs_through_its());
    }

    /// Scenario: a receiver selects only metrics while an ITS log producer is configured.
    /// Guarantees: global, engine, and admin ITS providers each require receiver log output.
    #[test]
    fn from_yaml_rejects_metrics_only_receiver_with_its_log_provider() {
        for provider in ["global", "engine", "admin"] {
            let yaml = format!(
                r#"
version: otel_dataflow/v1
engine:
  telemetry:
    logs:
      providers:
        {provider}: its
  observability:
    pipeline:
      nodes:
        itr:
          type: receiver:internal_telemetry
          config:
            signals: [metrics]
        sink:
          type: exporter:console
          config: {{}}
      connections:
        - from: itr
          to: sink
groups: {{}}
"#
            );

            let error = OtelDataflowSpec::from_yaml(&yaml)
                .expect_err("metrics-only receiver must reject an ITS log producer");
            assert!(
                error.to_string().contains(
                    "internal telemetry receiver 'itr' must enable logs while the global, engine, or admin telemetry log provider uses ITS"
                ),
                "unexpected validation error for {provider}: {error}"
            );
        }
    }

    /// Scenario: an internal telemetry receiver explicitly sets `signals: [logs]`.
    /// Guarantees: logs-only output remains valid when an engine log provider uses ITS.
    #[test]
    fn from_yaml_accepts_logs_only_receiver_with_its_logs() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  telemetry:
    logs:
      providers:
        global: noop
        engine: its
        internal: noop
        admin: console_direct
  observability:
    pipeline:
      nodes:
        itr:
          type: receiver:internal_telemetry
          config:
            signals: [logs]
        sink:
          type: exporter:console
          config: {}
      connections:
        - from: itr
          to: sink
groups: {}
"#;

        let _config = OtelDataflowSpec::from_yaml(yaml)
            .expect("logs-only receiver should be valid for ITS log producers");
    }

    #[test]
    fn from_yaml_accepts_custom_config() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  custom:
    remote_management:
      server_url: "ws://mgmt.example.com/v1"
      heartbeat_interval_secs: 10
    custom_auth:
      provider: "oidc"
      token_endpoint: "https://auth.example.com/token"
groups:
  default:
    pipelines:
      main:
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
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse custom config");
        assert_eq!(config.engine.custom.len(), 2);

        let mgmt = config
            .engine
            .custom
            .get("remote_management")
            .expect("should have remote_management key");
        assert_eq!(mgmt["server_url"], "ws://mgmt.example.com/v1");
        assert_eq!(mgmt["heartbeat_interval_secs"], 10);

        let auth = config
            .engine
            .custom
            .get("custom_auth")
            .expect("should have custom_auth key");
        assert_eq!(auth["provider"], "oidc");
    }

    #[test]
    fn custom_defaults_to_empty() {
        let yaml = valid_engine_yaml(ENGINE_CONFIG_VERSION_V1);
        let config = OtelDataflowSpec::from_yaml(&yaml).expect("should parse");
        assert!(config.engine.custom.is_empty());
    }

    /// Scenario: engine configuration omits all pipeline-local runtime settings.
    /// Guarantees: no scheduler override or diagnostic histogram is enabled by default.
    #[test]
    fn local_runtime_event_interval_defaults_to_tokio_default() {
        let yaml = valid_engine_yaml(ENGINE_CONFIG_VERSION_V1);
        let config = OtelDataflowSpec::from_yaml(&yaml).expect("should parse");
        assert_eq!(config.engine.runtime.tokio.event_interval, None);
        assert_eq!(config.engine.runtime.tokio.max_io_events_per_tick, None);
        assert_eq!(
            config.engine.runtime.tokio.max_io_events_per_busy_tick,
            None
        );
        assert!(!config.engine.runtime.tokio.task_poll_time_histogram);
    }

    /// Scenario: YAML configures every supported Tokio runtime setting and is serialized to JSON.
    /// Guarantees: the scheduler values and task timing switch retain their public names and values.
    #[test]
    fn from_yaml_accepts_local_runtime_settings() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  runtime:
    tokio:
      event_interval: 127
      max_io_events_per_tick: 512
      max_io_events_per_busy_tick: 32
      task_poll_time_histogram: true
groups:
  default:
    pipelines:
      main:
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
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse");
        assert_eq!(
            serde_json::to_value(&config.engine.runtime).unwrap(),
            serde_json::json!({"tokio": {
                "event_interval": 127,
                "max_io_events_per_tick": 512,
                "max_io_events_per_busy_tick": 32,
                "task_poll_time_histogram": true
            }})
        );
    }

    /// Scenario: YAML uses an obsolete runtime key or the benchmark-only global queue interval.
    /// Guarantees: production config rejects these keys instead of silently ignoring them.
    #[test]
    fn local_runtime_rejects_unsupported_config_keys() {
        for (block, key) in [
            ("local_runtime: {event_interval: 127}", "local_runtime"),
            ("tokio: {poll_time_histogram: true}", "poll_time_histogram"),
            ("tokio: {global_queue_interval: 7}", "global_queue_interval"),
        ] {
            let yaml = format!(
                "version: otel_dataflow/v1\ngroups: {{}}\nengine:\n  runtime:\n    {block}"
            );
            let error = OtelDataflowSpec::from_yaml(&yaml).unwrap_err().to_string();
            assert!(error.contains(&format!("unknown field `{key}`")), "{error}");
        }
    }

    /// Scenario: YAML sets all numeric pipeline-local runtime settings to zero.
    /// Guarantees: validation rejects the config and identifies every invalid setting path.
    #[test]
    fn from_yaml_rejects_zero_local_runtime_intervals() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  runtime:
    tokio:
      event_interval: 0
      max_io_events_per_tick: 0
      max_io_events_per_busy_tick: 0
groups:
  default:
    pipelines:
      main:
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
"#;

        let err = OtelDataflowSpec::from_yaml(yaml).expect_err("should reject zero interval");
        assert!(
            err.to_string()
                .contains("engine.runtime.tokio.event_interval must be greater than 0")
        );
        assert!(
            err.to_string()
                .contains("engine.runtime.tokio.max_io_events_per_tick must be greater than 0")
        );
        assert!(
            err.to_string().contains(
                "engine.runtime.tokio.max_io_events_per_busy_tick must be greater than 0"
            )
        );
    }

    /// Scenario: both I/O buffers request the largest supported capacity or one more entry.
    /// Guarantees: the boundary is inclusive and preflight names each oversized buffer without allocating it.
    #[test]
    fn local_runtime_io_capacity_boundaries() {
        for (size, valid) in [
            (MAX_LOCAL_RUNTIME_IO_EVENTS, true),
            (MAX_LOCAL_RUNTIME_IO_EVENTS + 1, false),
        ] {
            let yaml = format!(
                "version: otel_dataflow/v1\ngroups: {{}}\nengine:\n  runtime:\n    tokio:\n      max_io_events_per_tick: {size}\n      max_io_events_per_busy_tick: {size}"
            );
            let result = OtelDataflowSpec::from_yaml(&yaml);
            if valid {
                let settings = result.unwrap().engine.runtime.tokio;
                assert_eq!(settings.max_io_events_per_tick, Some(size));
                assert_eq!(settings.max_io_events_per_busy_tick, Some(size));
            } else {
                let error = result.unwrap_err().to_string();
                for field in ["max_io_events_per_tick", "max_io_events_per_busy_tick"] {
                    assert!(error.contains(&format!("engine.runtime.tokio.{field} must not exceed {MAX_LOCAL_RUNTIME_IO_EVENTS}")), "{error}");
                }
            }
        }
    }

    /// Scenario: runtime settings with omitted or explicit busy I/O limits are serialized to JSON.
    /// Guarantees: defaults omit the override and explicit values survive serialization and parsing.
    #[test]
    fn local_runtime_busy_io_limit_roundtrips() {
        let defaults = serde_json::to_value(TokioRuntimeSettings::default()).unwrap();
        assert!(defaults.get("max_io_events_per_busy_tick").is_none());
        let settings: TokioRuntimeSettings = serde_json::from_value(serde_json::json!({
            "max_io_events_per_busy_tick": 8
        }))
        .unwrap();
        assert!(
            settings
                .validation_errors("engine.runtime.tokio")
                .is_empty()
        );
        assert_eq!(settings.max_io_events_per_tick, None);
        let json = serde_json::to_value(&settings).unwrap();
        assert_eq!(json["max_io_events_per_busy_tick"], 8);
        assert_eq!(
            serde_json::from_value::<TokioRuntimeSettings>(json).unwrap(),
            settings
        );
    }

    #[test]
    fn controller_extensions_default_to_empty() {
        let yaml = valid_engine_yaml(ENGINE_CONFIG_VERSION_V1);
        let config = OtelDataflowSpec::from_yaml(&yaml).expect("should parse");
        assert!(config.engine.controller.extensions.is_empty());
        assert!(
            !config
                .engine
                .controller
                .extensions
                .contains_key("remote_control")
        );
    }

    #[test]
    fn custom_roundtrips_through_json() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  custom:
    my_app:
      key: "value"
groups:
  default:
    pipelines:
      main:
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
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse");
        let json = serde_json::to_string(&config).expect("should serialize to json");
        let roundtripped: OtelDataflowSpec =
            serde_json::from_str(&json).expect("should deserialize from json");
        assert_eq!(roundtripped.engine.custom.len(), 1);
        assert_eq!(roundtripped.engine.custom["my_app"]["key"], "value");
    }

    #[test]
    fn controller_extensions_roundtrip_through_json() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  controller:
    extensions:
      remote_control:
        type: "urn:test:extension:remote_control"
        config:
          endpoint: "https://controller.example.com"
groups:
  default:
    pipelines:
      main:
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
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse");
        assert!(
            config
                .engine
                .controller
                .extensions
                .contains_key("remote_control")
        );
        assert!(!config.engine.controller.extensions.contains_key("missing"));

        let json = serde_json::to_string(&config).expect("should serialize to json");
        let roundtripped: OtelDataflowSpec =
            serde_json::from_str(&json).expect("should deserialize from json");
        let extension = roundtripped
            .engine
            .controller
            .extensions
            .get("remote_control")
            .expect("controller extension should roundtrip");
        assert_eq!(
            extension.config["endpoint"],
            "https://controller.example.com"
        );
    }

    #[test]
    fn controller_extensions_collect_from_iterator() {
        let extension = Arc::new(ExtensionUserConfig::new(
            "urn:test:extension:remote_control".into(),
            serde_json::json!({
                "endpoint": "https://controller.example.com",
            }),
        ));

        let extensions: ControllerExtensions =
            vec![("remote_control".into(), Arc::clone(&extension))]
                .into_iter()
                .collect();

        assert_eq!(extensions.len(), 1);
        assert!(extensions.contains_key("remote_control"));
        assert_eq!(
            extensions
                .get("remote_control")
                .expect("extension should exist")
                .config["endpoint"],
            "https://controller.example.com"
        );
    }

    #[test]
    fn controller_extensions_reject_duplicate_keys_yaml() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  controller:
    extensions:
      remote_control:
        type: "urn:test:extension:remote_control"
      remote_control:
        type: "urn:test:extension:other_remote_control"
"#;

        let err = OtelDataflowSpec::from_yaml(yaml).expect_err("duplicate key should fail");
        assert!(err.to_string().contains("duplicate extension key"));
    }

    #[test]
    fn engine_extensions_path_is_rejected() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  extensions:
    remote_control:
      type: "urn:test:extension:remote_control"
groups: {}
"#;

        let err =
            OtelDataflowSpec::from_yaml(yaml).expect_err("engine.extensions should be rejected");
        assert!(err.to_string().contains("extensions"));
    }

    #[test]
    fn from_yaml_requires_explicit_memory_limiter_mode() {
        let yaml = r#"
version: otel_dataflow/v1
policies:
  resources:
    memory_limiter:
      source: auto
      soft_limit: 1 GiB
      hard_limit: 2 GiB
engine: {}
groups:
  default:
    pipelines:
      main:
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
"#;

        let err = OtelDataflowSpec::from_yaml(yaml).expect_err("should reject missing mode");
        match err {
            Error::DeserializationError { details, .. } => {
                assert!(details.contains("missing field `mode`"));
            }
            other => panic!("expected deserialization error, got: {other:?}"),
        }
    }

    #[test]
    fn from_yaml_rejects_reserved_system_group() {
        let yaml = r#"
version: otel_dataflow/v1
engine: {}
groups:
  system:
    pipelines:
      main:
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
"#;

        let err = OtelDataflowSpec::from_yaml(yaml).expect_err("should reject reserved group");
        assert!(err.to_string().contains(&format!(
            "groups.{} is reserved for engine-managed pipelines and cannot be configured by users",
            SYSTEM_PIPELINE_GROUP_ID
        )));
    }

    #[test]
    fn from_yaml_uses_default_top_level_channel_capacity_policy() {
        let yaml = valid_engine_yaml(ENGINE_CONFIG_VERSION_V1);
        let config = OtelDataflowSpec::from_yaml(&yaml).expect("should parse");
        let defaults = Policies::resolve([&config.policies]);
        assert_eq!(defaults.channel_capacity.control.node, 256);
        assert_eq!(defaults.channel_capacity.control.pipeline, 256);
        assert_eq!(defaults.channel_capacity.control.completion, 512);
        assert_eq!(defaults.channel_capacity.pdata, 128);
        assert_eq!(defaults.health, HealthPolicy::default());
        assert!(defaults.telemetry.pipeline_metrics);
        assert!(defaults.telemetry.tokio_metrics);
        assert_eq!(
            defaults.telemetry.runtime_metrics,
            crate::policy::MetricLevel::Basic
        );
        assert_eq!(
            defaults.resources.core_allocation,
            crate::policy::CoreAllocation::all_cores()
        );
    }

    #[test]
    fn resolve_channel_capacity_policy_respects_scope_precedence() {
        let yaml = r#"
version: otel_dataflow/v1
policies:
  channel_capacity:
      control:
        node: 200
        pipeline: 201
        completion: 203
      pdata: 202
  health:
    ready_if: [Running]
  telemetry:
    runtime_metrics: none
  resources:
    core_allocation:
      type: core_count
      count: 9
engine: {}
groups:
  g1:
    policies:
      channel_capacity:
          control:
            node: 150
            pipeline: 151
            completion: 153
          pdata: 152
      health:
        ready_if: [Running, Updating]
      telemetry:
        runtime_metrics: basic
      resources:
        core_allocation:
          type: core_count
          count: 5
    pipelines:
      p1:
        policies:
          channel_capacity:
              control:
                node: 50
                pipeline: 51
                completion: 53
              pdata: 52
          health:
            ready_if: [Failed]
          telemetry:
            runtime_metrics: none
          resources:
            core_allocation:
              type: core_count
              count: 2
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
      p2:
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
  g2:
    pipelines:
      p3:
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
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse");

        let resolved = config.resolve();
        assert_eq!(resolved.pipelines.len(), 4);
        assert!(
            resolved
                .pipelines
                .iter()
                .filter(|p| p.role == ResolvedPipelineRole::ObservabilityInternal)
                .count()
                == 1
        );
        let resolved_ids: Vec<(String, String)> = resolved
            .pipelines
            .iter()
            .filter(|p| p.role == ResolvedPipelineRole::Regular)
            .map(|p| (p.pipeline_group_id.to_string(), p.pipeline_id.to_string()))
            .collect();
        assert_eq!(
            resolved_ids,
            vec![
                ("g1".to_string(), "p1".to_string()),
                ("g1".to_string(), "p2".to_string()),
                ("g2".to_string(), "p3".to_string()),
            ]
        );

        let p1_resolved = resolved
            .pipelines
            .iter()
            .find(|p| p.pipeline_group_id.as_ref() == "g1" && p.pipeline_id.as_ref() == "p1")
            .expect("g1/p1 should be resolved");
        assert_eq!(p1_resolved.policies.channel_capacity.control.node, 50);
        assert_eq!(p1_resolved.policies.channel_capacity.control.pipeline, 51);
        assert_eq!(p1_resolved.policies.channel_capacity.control.completion, 53);
        assert_eq!(p1_resolved.policies.channel_capacity.pdata, 52);
        assert_eq!(
            p1_resolved.policies.resources.core_allocation,
            crate::policy::CoreAllocation::core_count(2)
        );
        assert_eq!(
            p1_resolved.policies.health.ready_if,
            vec![crate::health::PhaseKind::Failed]
        );
        assert_eq!(
            p1_resolved.policies.telemetry.runtime_metrics,
            crate::policy::MetricLevel::None
        );

        let p2_resolved = resolved
            .pipelines
            .iter()
            .find(|p| p.pipeline_group_id.as_ref() == "g1" && p.pipeline_id.as_ref() == "p2")
            .expect("g1/p2 should be resolved");
        assert_eq!(p2_resolved.policies.channel_capacity.control.node, 150);
        assert_eq!(p2_resolved.policies.channel_capacity.control.pipeline, 151);
        assert_eq!(
            p2_resolved.policies.channel_capacity.control.completion,
            153
        );
        assert_eq!(p2_resolved.policies.channel_capacity.pdata, 152);
        assert_eq!(
            p2_resolved.policies.health.ready_if,
            vec![
                crate::health::PhaseKind::Running,
                crate::health::PhaseKind::Updating,
            ]
        );
        assert_eq!(
            p2_resolved.policies.telemetry.runtime_metrics,
            crate::policy::MetricLevel::Basic
        );
        assert_eq!(
            p2_resolved.policies.resources.core_allocation,
            crate::policy::CoreAllocation::core_count(5)
        );

        let p3_resolved = resolved
            .pipelines
            .iter()
            .find(|p| p.pipeline_group_id.as_ref() == "g2" && p.pipeline_id.as_ref() == "p3")
            .expect("g2/p3 should be resolved");
        assert_eq!(p3_resolved.policies.channel_capacity.control.node, 200);
        assert_eq!(p3_resolved.policies.channel_capacity.control.pipeline, 201);
        assert_eq!(
            p3_resolved.policies.channel_capacity.control.completion,
            203
        );
        assert_eq!(p3_resolved.policies.channel_capacity.pdata, 202);
        assert_eq!(
            p3_resolved.policies.health.ready_if,
            vec![crate::health::PhaseKind::Running]
        );
        assert_eq!(
            p3_resolved.policies.telemetry.runtime_metrics,
            crate::policy::MetricLevel::None
        );
        assert_eq!(
            p3_resolved.policies.resources.core_allocation,
            crate::policy::CoreAllocation::core_count(9)
        );
    }

    #[test]
    fn resolve_policies_inherit_from_parent_scope() {
        let yaml = r#"
version: otel_dataflow/v1
policies:
  telemetry:
    runtime_metrics: detailed
  channel_capacity:
      control:
        node: 500
        pipeline: 501
        completion: 503
      pdata: 502
  health:
    ready_if: [Running, Updating]
engine: {}
groups:
  default:
    pipelines:
      partial:
        policies:
          channel_capacity:
              control:
                node: 100
                pipeline: 100
                completion: 101
              pdata: 128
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
      explicit:
        policies:
          telemetry:
            runtime_metrics: none
          channel_capacity:
              control:
                node: 10
                pipeline: 11
                completion: 13
              pdata: 12
          health:
            ready_if: [Failed]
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
      no_policies:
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
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse");
        let resolved = config.resolve();

        let find = |name: &str| {
            resolved
                .pipelines
                .iter()
                .find(|p| p.pipeline_id.as_ref() == name)
                .unwrap_or_else(|| panic!("{name} pipeline should be resolved"))
        };

        // Pipeline with only channel_capacity inherits telemetry and health.
        let partial = find("partial");
        assert_eq!(partial.policies.channel_capacity.control.node, 100);
        assert_eq!(
            partial.policies.telemetry.runtime_metrics,
            crate::policy::MetricLevel::Detailed,
            "should inherit telemetry from top level"
        );
        assert_eq!(
            partial.policies.health.ready_if,
            vec![
                crate::health::PhaseKind::Running,
                crate::health::PhaseKind::Updating,
            ],
            "should inherit health from top level"
        );

        // Pipeline with explicit overrides.
        let explicit = find("explicit");
        assert_eq!(
            explicit.policies.telemetry.runtime_metrics,
            crate::policy::MetricLevel::None
        );
        assert_eq!(explicit.policies.channel_capacity.control.node, 10);
        assert_eq!(
            explicit.policies.health.ready_if,
            vec![crate::health::PhaseKind::Failed]
        );

        // Pipeline with no policies inherits everything.
        let no_policies = find("no_policies");
        assert_eq!(
            no_policies.policies.telemetry.runtime_metrics,
            crate::policy::MetricLevel::Detailed
        );
        assert_eq!(no_policies.policies.channel_capacity.control.node, 500);
        assert_eq!(
            no_policies.policies.channel_capacity.control.completion,
            503
        );
        assert_eq!(no_policies.policies.channel_capacity.pdata, 502);
        assert_eq!(
            no_policies.policies.health.ready_if,
            vec![
                crate::health::PhaseKind::Running,
                crate::health::PhaseKind::Updating,
            ],
        );
    }

    #[test]
    fn resolve_policies_mixed_engine_and_group_inheritance() {
        // The reviewer asked for a test where some policies come from the
        // group level and others from the engine (top) level, exercising
        // the full three-level precedence chain.
        let yaml = r#"
version: otel_dataflow/v1
policies:
  telemetry:
    runtime_metrics: detailed
  channel_capacity:
      control:
        node: 500
        pipeline: 501
        completion: 503
      pdata: 502
  health:
    ready_if: [Running, Updating]
engine: {}
groups:
  default:
    policies:
      # Group sets telemetry and health but NOT channel_capacity.
      telemetry:
        runtime_metrics: normal
        pipeline_metrics: false
      health:
        ready_if: [Failed]
    pipelines:
      # Pipeline sets only channel_capacity -> gets telemetry from group,
      # health from group, channel_capacity from itself.
      pipeline_with_capacity:
        policies:
          channel_capacity:
              control:
                node: 10
                pipeline: 11
                completion: 13
              pdata: 12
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
      # Pipeline sets only health -> gets channel_capacity from group
      # (absent) -> falls through to engine; telemetry from group.
      pipeline_with_health:
        policies:
          health:
            ready_if: [Starting]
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
      # No pipeline-level policies -> inherits everything from group,
      # with channel_capacity falling through to engine level.
      pipeline_no_policies:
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
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse");
        let resolved = config.resolve();

        let find = |name: &str| {
            resolved
                .pipelines
                .iter()
                .find(|p| p.pipeline_id.as_ref() == name)
                .unwrap_or_else(|| panic!("{name} pipeline should be resolved"))
        };

        // pipeline_with_capacity: channel_capacity from pipeline, rest from group.
        let p = find("pipeline_with_capacity");
        assert_eq!(p.policies.channel_capacity.control.node, 10);
        assert_eq!(p.policies.channel_capacity.control.pipeline, 11);
        assert_eq!(p.policies.channel_capacity.pdata, 12);
        assert_eq!(
            p.policies.telemetry.runtime_metrics,
            crate::policy::MetricLevel::Normal,
            "telemetry should come from group"
        );
        assert!(
            !p.policies.telemetry.pipeline_metrics,
            "pipeline_metrics should come from group"
        );
        assert_eq!(
            p.policies.health.ready_if,
            vec![crate::health::PhaseKind::Failed],
            "health should come from group"
        );

        // pipeline_with_health: health from pipeline, telemetry from group,
        // channel_capacity absent at both pipeline and group -> falls through to engine.
        let p = find("pipeline_with_health");
        assert_eq!(
            p.policies.health.ready_if,
            vec![crate::health::PhaseKind::Starting],
            "health should come from pipeline"
        );
        assert_eq!(
            p.policies.telemetry.runtime_metrics,
            crate::policy::MetricLevel::Normal,
            "telemetry should come from group"
        );
        assert_eq!(
            p.policies.channel_capacity.control.node, 500,
            "channel_capacity should fall through group (absent) to engine"
        );
        assert_eq!(p.policies.channel_capacity.control.pipeline, 501);
        assert_eq!(p.policies.channel_capacity.pdata, 502);

        // pipeline_no_policies: telemetry and health from group, channel_capacity from engine.
        let p = find("pipeline_no_policies");
        assert_eq!(
            p.policies.telemetry.runtime_metrics,
            crate::policy::MetricLevel::Normal,
            "telemetry should come from group"
        );
        assert_eq!(
            p.policies.health.ready_if,
            vec![crate::health::PhaseKind::Failed],
            "health should come from group"
        );
        assert_eq!(
            p.policies.channel_capacity.control.node, 500,
            "channel_capacity should come from engine"
        );
        assert_eq!(p.policies.channel_capacity.pdata, 502);
    }

    #[test]
    fn from_yaml_parses_topic_declarations_with_queue_policy() {
        let yaml = r#"
version: otel_dataflow/v1
topics:
  global_default:
    description: "global topic"
  global_queue:
    backend: quiver
    policies:
      balanced:
        queue_capacity: 42
        on_full: drop_newest
      broadcast:
        queue_capacity: 43
        on_lag: disconnect
groups:
  g1:
    topics:
      local_queue:
        backend: quiver
        policies:
          balanced:
            queue_capacity: 7
            on_full: drop_newest
          broadcast:
            queue_capacity: 8
            on_lag: disconnect
    pipelines:
      main:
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
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse");

        let global_default = config
            .topics
            .get("global_default")
            .expect("global_default topic should exist");
        assert_eq!(
            global_default.backend,
            crate::topic::TopicBackendKind::InMemory
        );
        assert_eq!(global_default.policies.balanced.queue_capacity, 128);
        assert_eq!(global_default.policies.broadcast.queue_capacity, 128);
        assert_eq!(
            global_default.policies.balanced.on_full,
            crate::topic::TopicQueueOnFullPolicy::Block
        );
        assert_eq!(
            global_default.policies.broadcast.on_lag,
            crate::topic::TopicBroadcastOnLagPolicy::DropOldest
        );

        let global_queue = config
            .topics
            .get("global_queue")
            .expect("global_queue topic should exist");
        assert_eq!(global_queue.backend, crate::topic::TopicBackendKind::Quiver);
        assert_eq!(global_queue.policies.balanced.queue_capacity, 42);
        assert_eq!(global_queue.policies.broadcast.queue_capacity, 43);
        assert_eq!(
            global_queue.policies.balanced.on_full,
            crate::topic::TopicQueueOnFullPolicy::DropNewest
        );
        assert_eq!(
            global_queue.policies.broadcast.on_lag,
            crate::topic::TopicBroadcastOnLagPolicy::Disconnect
        );

        let group = config.groups.get("g1").expect("group g1 should exist");
        let local_queue = group
            .topics
            .get("local_queue")
            .expect("local_queue topic should exist");
        assert_eq!(local_queue.backend, crate::topic::TopicBackendKind::Quiver);
        assert_eq!(local_queue.policies.balanced.queue_capacity, 7);
        assert_eq!(local_queue.policies.broadcast.queue_capacity, 8);
        assert_eq!(
            local_queue.policies.balanced.on_full,
            crate::topic::TopicQueueOnFullPolicy::DropNewest
        );
        assert_eq!(
            local_queue.policies.broadcast.on_lag,
            crate::topic::TopicBroadcastOnLagPolicy::Disconnect
        );
    }

    #[test]
    fn from_yaml_defaults_engine_topic_impl_selection_to_auto() {
        let yaml = r#"
version: otel_dataflow/v1
groups:
  g1:
    pipelines:
      main:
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
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse");
        assert_eq!(
            config.engine.topics.impl_selection,
            TopicImplSelectionPolicy::Auto
        );
    }

    #[test]
    fn from_yaml_parses_engine_and_topic_impl_selection_policy() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  topics:
    impl_selection: force_mixed
topics:
  global_topic:
    impl_selection: auto
groups:
  g1:
    topics:
      local_topic:
        impl_selection: force_mixed
    pipelines:
      main:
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
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse");
        assert_eq!(
            config.engine.topics.impl_selection,
            TopicImplSelectionPolicy::ForceMixed
        );
        assert_eq!(
            config
                .topics
                .get("global_topic")
                .expect("global topic should exist")
                .impl_selection,
            Some(TopicImplSelectionPolicy::Auto)
        );
        assert_eq!(
            config
                .groups
                .get("g1")
                .expect("group should exist")
                .topics
                .get("local_topic")
                .expect("local topic should exist")
                .impl_selection,
            Some(TopicImplSelectionPolicy::ForceMixed)
        );
    }

    #[test]
    fn resolve_topic_spec_respects_scope_precedence() {
        let yaml = r#"
version: otel_dataflow/v1
topics:
  shared:
    policies:
      balanced:
        queue_capacity: 100
        on_full: block
      broadcast:
        queue_capacity: 101
        on_lag: disconnect
  global_only:
    policies:
      balanced:
        queue_capacity: 102
        on_full: drop_newest
      broadcast:
        queue_capacity: 103
groups:
  g1:
    topics:
      shared:
        policies:
          balanced:
            queue_capacity: 10
            on_full: drop_newest
          broadcast:
            queue_capacity: 11
            on_lag: drop_oldest
      group_only:
        policies:
          balanced:
            queue_capacity: 12
            on_full: drop_newest
          broadcast:
            queue_capacity: 13
            on_lag: disconnect
    pipelines:
      p1:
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
  g2:
    pipelines:
      p2:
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
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse");

        let g1_shared = config
            .resolve_topic_spec(&"g1".into(), &"shared".into())
            .expect("g1 shared topic should resolve");
        assert_eq!(g1_shared.policies.balanced.queue_capacity, 10);
        assert_eq!(g1_shared.policies.broadcast.queue_capacity, 11);
        assert_eq!(
            g1_shared.policies.balanced.on_full,
            crate::topic::TopicQueueOnFullPolicy::DropNewest
        );
        assert_eq!(
            g1_shared.policies.broadcast.on_lag,
            crate::topic::TopicBroadcastOnLagPolicy::DropOldest
        );

        let g2_shared = config
            .resolve_topic_spec(&"g2".into(), &"shared".into())
            .expect("g2 shared topic should resolve from global");
        assert_eq!(g2_shared.policies.balanced.queue_capacity, 100);
        assert_eq!(g2_shared.policies.broadcast.queue_capacity, 101);
        assert_eq!(
            g2_shared.policies.balanced.on_full,
            crate::topic::TopicQueueOnFullPolicy::Block
        );
        assert_eq!(
            g2_shared.policies.broadcast.on_lag,
            crate::topic::TopicBroadcastOnLagPolicy::Disconnect
        );

        let g1_group_only = config
            .resolve_topic_spec(&"g1".into(), &"group_only".into())
            .expect("g1 group_only topic should resolve");
        assert_eq!(g1_group_only.policies.balanced.queue_capacity, 12);
        assert_eq!(g1_group_only.policies.broadcast.queue_capacity, 13);
        assert_eq!(
            g1_group_only.policies.broadcast.on_lag,
            crate::topic::TopicBroadcastOnLagPolicy::Disconnect
        );

        let g2_group_only = config.resolve_topic_spec(&"g2".into(), &"group_only".into());
        assert!(g2_group_only.is_none(), "g2 should not see g1-local topics");
    }

    #[test]
    fn resolve_observability_channel_capacity_policy_overrides_top_level() {
        let yaml = r#"
version: otel_dataflow/v1
policies:
  channel_capacity:
      control:
        node: 200
        pipeline: 201
        completion: 203
      pdata: 202
  health:
    ready_if: [Running]
  telemetry:
    runtime_metrics: none
engine:
  observability:
    pipeline:
      policies:
        channel_capacity:
            control:
              node: 10
              pipeline: 11
              completion: 13
            pdata: 12
        health:
          ready_if: [Failed]
        telemetry:
          runtime_metrics: normal
      nodes:
        itr:
          type: "urn:otel:receiver:internal_telemetry"
          config: {}
        sink:
          type: "urn:otel:exporter:console"
          config: {}
      connections:
        - from: itr
          to: sink
groups:
  default:
    pipelines:
      main:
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
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse");
        let resolved = config.resolve();
        let obs = resolved
            .pipelines
            .iter()
            .find(|p| p.role == ResolvedPipelineRole::ObservabilityInternal)
            .expect("observability pipeline should be resolved");
        assert_eq!(obs.pipeline_group_id.as_ref(), "system");
        assert_eq!(obs.pipeline_id.as_ref(), "observability");
        assert_eq!(obs.policies.channel_capacity.control.node, 10);
        assert_eq!(obs.policies.channel_capacity.control.pipeline, 11);
        assert_eq!(obs.policies.channel_capacity.control.completion, 13);
        assert_eq!(obs.policies.channel_capacity.pdata, 12);
        assert_eq!(
            obs.policies.health.ready_if,
            vec![crate::health::PhaseKind::Failed]
        );
        assert_eq!(
            obs.policies.telemetry.runtime_metrics,
            crate::policy::MetricLevel::Normal
        );
        assert_eq!(
            obs.policies.resources.core_allocation,
            crate::policy::CoreAllocation::all_cores()
        );
        assert_eq!(
            resolved
                .pipelines
                .iter()
                .filter(|p| p.role == ResolvedPipelineRole::ObservabilityInternal)
                .count(),
            1
        );
        let main = resolved
            .pipelines
            .iter()
            .find(|p| p.role == ResolvedPipelineRole::Regular)
            .expect("main pipeline should be resolved");
        assert_eq!(main.pipeline_group_id.as_ref(), "default");
        assert_eq!(main.pipeline_id.as_ref(), "main");
    }

    #[test]
    fn from_yaml_rejects_observability_resources_policy() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  observability:
    pipeline:
      policies:
        resources:
          core_allocation:
            type: core_count
            count: 2
      nodes:
        itr:
          type: "urn:otel:receiver:internal_telemetry"
          config: {}
        sink:
          type: "urn:otel:exporter:console"
          config: {}
      connections:
        - from: itr
          to: sink
groups:
  default:
    pipelines:
      main:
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
"#;

        let err = OtelDataflowSpec::from_yaml(yaml).expect_err("should reject resources");
        match err {
            Error::DeserializationError { details, .. } => {
                assert!(details.contains("unknown field `resources`"));
            }
            other => panic!("expected deserialization error, got: {other:?}"),
        }
    }

    #[test]
    fn from_yaml_rejects_zero_policy_capacities() {
        let yaml = r#"
version: otel_dataflow/v1
policies:
  channel_capacity:
      control:
        node: 0
        pipeline: 0
        completion: 0
      pdata: 0
engine: {}
groups:
  default:
    pipelines:
      main:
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
"#;

        let err = OtelDataflowSpec::from_yaml(yaml).expect_err("zero capacities should fail");
        let rendered = err.to_string();
        assert!(rendered.contains("channel_capacity.control.node"));
        assert!(rendered.contains("channel_capacity.control.pipeline"));
        assert!(rendered.contains("channel_capacity.control.completion"));
        assert!(rendered.contains("channel_capacity.pdata"));
    }

    #[test]
    fn from_yaml_rejects_zero_topic_queue_capacities() {
        let yaml = r#"
version: otel_dataflow/v1
topics:
  global_topic:
    policies:
      balanced:
        queue_capacity: 0
      broadcast:
        queue_capacity: 0
groups:
  g1:
    topics:
      group_topic:
        policies:
          balanced:
            queue_capacity: 0
          broadcast:
            queue_capacity: 0
    pipelines:
      main:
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
"#;

        let err =
            OtelDataflowSpec::from_yaml(yaml).expect_err("zero topic queue capacities should fail");
        let rendered = err.to_string();
        assert!(rendered.contains("topics.global_topic.policies.balanced.queue_capacity"));
        assert!(rendered.contains("topics.global_topic.policies.broadcast.queue_capacity"));
        assert!(rendered.contains("groups.g1.topics.group_topic.policies.balanced.queue_capacity"));
        assert!(
            rendered.contains("groups.g1.topics.group_topic.policies.broadcast.queue_capacity")
        );
    }

    #[test]
    fn from_json_file_nonexistent_file() {
        let result = OtelDataflowSpec::from_json_file("/nonexistent/path/spec.json");

        assert!(result.is_err());
        match result {
            Err(Error::FileReadError { .. }) => {}
            other => panic!("Expected FileReadError, got {other:?}"),
        }
    }

    #[test]
    fn from_yaml_file_nonexistent_file() {
        let result = OtelDataflowSpec::from_yaml_file("/nonexistent/path/spec.yaml");

        assert!(result.is_err());
        match result {
            Err(Error::FileReadError { .. }) => {}
            other => panic!("Expected FileReadError, got {other:?}"),
        }
    }

    #[test]
    fn from_file_yml_extension() {
        let result = OtelDataflowSpec::from_file("/nonexistent/spec.yml");

        assert!(result.is_err());
        // Should be a file read error (nonexistent), not an extension error.
        match result {
            Err(Error::FileReadError { details, .. }) => {
                assert!(!details.contains("Unsupported file extension"));
            }
            other => panic!("Expected FileReadError, got {other:?}"),
        }
    }

    #[test]
    fn from_file_unsupported_extension() {
        let result = OtelDataflowSpec::from_file("/some/path/spec.txt");

        assert!(result.is_err());
        match result {
            Err(Error::FileReadError { details, .. }) => {
                assert!(details.contains("Unsupported file extension"));
                assert!(details.contains("txt"));
                assert!(details.contains(".json, .yaml, .yml"));
            }
            other => panic!("Expected FileReadError with unsupported extension, got {other:?}"),
        }
    }

    #[test]
    fn from_file_no_extension() {
        let result = OtelDataflowSpec::from_file("/some/path/spec");

        assert!(result.is_err());
        match result {
            Err(Error::FileReadError { details, .. }) => {
                assert!(details.contains("Unsupported file extension"));
                assert!(details.contains("<none>"));
                assert!(details.contains(".json, .yaml, .yml"));
            }
            other => panic!("Expected FileReadError with no extension, got {other:?}"),
        }
    }

    #[test]
    fn from_json_file_reads_valid_spec() {
        let yaml = valid_engine_yaml(ENGINE_CONFIG_VERSION_V1);
        let model = OtelDataflowSpec::from_yaml(&yaml).expect("fixture yaml should parse");
        let json = serde_json::to_string(&model).expect("fixture should serialize to json");
        let path = write_temp_file("json", &json);

        let result = OtelDataflowSpec::from_json_file(&path);
        let _ = fs::remove_file(&path);

        assert!(result.is_ok());
        let parsed = result.expect("json file should parse");
        assert_eq!(parsed.version, ENGINE_CONFIG_VERSION_V1);
        assert!(parsed.groups.contains_key("default"));
    }

    #[test]
    fn from_file_json_extension() {
        let yaml = valid_engine_yaml(ENGINE_CONFIG_VERSION_V1);
        let model = OtelDataflowSpec::from_yaml(&yaml).expect("fixture yaml should parse");
        let json = serde_json::to_string(&model).expect("fixture should serialize to json");
        let path = write_temp_file("json", &json);

        let result = OtelDataflowSpec::from_file(&path);
        let _ = fs::remove_file(&path);

        assert!(result.is_ok());
        let parsed = result.expect("json file should parse");
        assert_eq!(parsed.version, ENGINE_CONFIG_VERSION_V1);
        assert!(parsed.groups.contains_key("default"));
    }

    #[test]
    fn resolve_transport_headers_pipeline_overrides_group() {
        let yaml = r#"
version: otel_dataflow/v1
engine: {}
groups:
  default:
    policies:
      transport_headers:
        header_capture:
          headers:
            - match_names: ["x-group-header"]
    pipelines:
      with_override:
        policies:
          transport_headers:
            header_capture:
              headers:
                - match_names: ["x-pipeline-header"]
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
"#;
        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse");
        let resolved = config.resolve();

        let pipeline = resolved
            .pipelines
            .iter()
            .find(|p| p.pipeline_id.as_ref() == "with_override")
            .expect("pipeline should be resolved");

        // Pipeline-level transport_headers should win over group-level.
        let policy = pipeline
            .policies
            .transport_headers
            .as_ref()
            .expect("transport_headers should be resolved");
        assert_eq!(policy.header_capture.headers.len(), 1);
        assert_eq!(
            policy.header_capture.headers[0].match_names,
            vec!["x-pipeline-header"]
        );
    }

    #[test]
    fn resolve_transport_headers_group_overrides_engine() {
        let yaml = r#"
version: otel_dataflow/v1
policies:
  transport_headers:
    header_capture:
      headers:
        - match_names: ["x-engine-header"]
engine: {}
groups:
  default:
    policies:
      transport_headers:
        header_capture:
          headers:
            - match_names: ["x-group-header"]
    pipelines:
      main:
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
"#;
        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse");
        let resolved = config.resolve();

        let pipeline = resolved
            .pipelines
            .iter()
            .find(|p| p.pipeline_id.as_ref() == "main")
            .expect("pipeline should be resolved");

        // Group-level transport_headers should win over engine-level.
        let policy = pipeline
            .policies
            .transport_headers
            .as_ref()
            .expect("transport_headers should be resolved");
        assert_eq!(policy.header_capture.headers.len(), 1);
        assert_eq!(
            policy.header_capture.headers[0].match_names,
            vec!["x-group-header"]
        );
    }

    #[test]
    fn resolve_transport_headers_inherits_from_engine() {
        let yaml = r#"
version: otel_dataflow/v1
policies:
  transport_headers:
    header_capture:
      headers:
        - match_names: ["x-engine-header"]
    header_propagation:
      default:
        selector:
          type: all_captured
engine: {}
groups:
  default:
    pipelines:
      main:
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
"#;
        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse");
        let resolved = config.resolve();

        let pipeline = resolved
            .pipelines
            .iter()
            .find(|p| p.pipeline_id.as_ref() == "main")
            .expect("pipeline should be resolved");

        // Pipeline and group don't define transport_headers, so engine-level
        // should be inherited.
        let policy = pipeline
            .policies
            .transport_headers
            .as_ref()
            .expect("transport_headers should be inherited from engine level");
        assert_eq!(policy.header_capture.headers.len(), 1);
        assert_eq!(
            policy.header_capture.headers[0].match_names,
            vec!["x-engine-header"]
        );
        assert_eq!(
            policy.header_propagation.default.selector.selector_type,
            crate::context::transport_policy::PropagationSelectorType::AllCaptured
        );
    }

    /// Scenario: top-level transport-header and authorized-identity policies
    /// are resolved with the internal observability pipeline.
    /// Guarantees: internal observability excludes user-facing receiver
    /// policies while regular pipelines continue to inherit them.
    #[test]
    fn resolve_observability_pipeline_has_no_user_facing_receiver_policies() {
        let yaml = r#"
version: otel_dataflow/v1
policies:
  transport_headers:
    header_capture:
      headers:
        - match_names: ["x-engine-header"]
  authorized_identity:
    - claim: sub
      store_as: customer_id
engine:
  observability:
    pipeline:
      nodes:
        itr:
          type: "urn:otel:receiver:internal_telemetry"
          config: {}
        sink:
          type: "urn:otel:exporter:console"
          config: {}
      connections:
        - from: itr
          to: sink
groups:
  default:
    pipelines:
      main:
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
"#;
        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse");
        let resolved = config.resolve();

        let obs = resolved
            .pipelines
            .iter()
            .find(|p| p.role == ResolvedPipelineRole::ObservabilityInternal)
            .expect("observability pipeline should be resolved");
        assert!(
            obs.policies.transport_headers.is_none(),
            "observability pipeline should not have transport_headers"
        );
        assert!(
            obs.policies.authorized_identity.is_none(),
            "observability pipeline should not have authorized_identity"
        );

        let main = resolved
            .pipelines
            .iter()
            .find(|p| p.pipeline_id.as_ref() == "main")
            .expect("main pipeline should be resolved");
        assert!(
            main.policies.transport_headers.is_some(),
            "regular pipelines should inherit transport_headers from engine level"
        );
        assert!(
            main.policies.authorized_identity.is_some(),
            "regular pipelines should inherit authorized_identity from engine level"
        );
    }

    /// Scenario: a named rate limiter is configured at both top-level and pipeline scopes.
    /// Guarantees: policy resolution keeps normal override precedence instead of rejecting the config.
    #[test]
    fn resolve_rate_limit_pipeline_overrides_engine() {
        let yaml = r#"
version: otel_dataflow/v1
policies:
  resources:
    memory_limiter:
      mode: enforce
      source: auto
    rate_limiters:
      ingress:
        enforcement: enforce
        aggregation: receiver_instance
        unit: request_bytes
        pressure: soft
        token_bucket:
          allow: 1000
          interval: 1s
          burst: 1000
engine: {}
groups:
  default:
    pipelines:
      main:
        policies:
          resources:
            rate_limiters:
              ingress:
                enforcement: observe_only
                aggregation: receiver_instance
                unit: request_bytes
                pressure: soft
                token_bucket:
                  allow: 2000
                  interval: 1s
                  burst: 2000
        nodes:
          receiver:
            type: "urn:otel:receiver:otlp"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#;
        let config = OtelDataflowSpec::from_yaml(yaml).expect("override should be valid");
        let resolved = config.resolve();
        let pipeline = resolved
            .pipelines
            .iter()
            .find(|p| p.pipeline_id.as_ref() == "main")
            .expect("main pipeline should be resolved");
        let rate_limiter = pipeline
            .policies
            .rate_limiters
            .get("ingress")
            .expect("rate limiter should be resolved");

        assert_eq!(rate_limiter.token_bucket.allow, 2000);
        assert_eq!(rate_limiter.token_bucket.burst, Some(2000));
        assert_eq!(
            pipeline.policies.rate_limiter_scope,
            Some(crate::policy::RateLimiterDeclarationScope::Pipeline(
                PipelineGroupId::from("default"),
                PipelineId::from("main"),
            ))
        );
    }

    /// Scenario: a top-level rate limiter is configured with an internal observability pipeline.
    /// Guarantees: observability does not inherit the user-facing receiver rate limiter policy.
    #[test]
    fn resolve_observability_pipeline_has_no_rate_limit() {
        let yaml = r#"
version: otel_dataflow/v1
policies:
  resources:
    memory_limiter:
      mode: enforce
      source: auto
    rate_limiters:
      ingress:
        enforcement: enforce
        aggregation: receiver_instance
        unit: request_bytes
        pressure: soft
        token_bucket:
          allow: 1000
          interval: 1s
          burst: 1000
engine:
  observability:
    pipeline:
      nodes:
        itr:
          type: "urn:otel:receiver:internal_telemetry"
          config: {}
        sink:
          type: "urn:otel:exporter:console"
          config: {}
      connections:
        - from: itr
          to: sink
groups:
  default:
    pipelines:
      main:
        nodes:
          receiver:
            type: "urn:otel:receiver:otlp"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#;
        let config = OtelDataflowSpec::from_yaml(yaml).expect("should parse");
        let resolved = config.resolve();

        let obs = resolved
            .pipelines
            .iter()
            .find(|p| p.role == ResolvedPipelineRole::ObservabilityInternal)
            .expect("observability pipeline should be resolved");
        assert!(
            obs.policies.rate_limiters.is_empty(),
            "observability pipeline should not have a rate limiter"
        );

        let main = resolved
            .pipelines
            .iter()
            .find(|p| p.pipeline_id.as_ref() == "main")
            .expect("main pipeline should be resolved");
        assert!(
            !main.policies.rate_limiters.is_empty(),
            "regular pipelines should inherit the engine-level rate limiter"
        );
    }

    /// Scenario: engine, group, and pipeline scopes each declare context entries.
    /// Guarantees: resolution merges every visible scope into one map ordered by entry name.
    #[test]
    fn resolves_context_entries_deterministically_across_scopes() {
        let yaml = context_engine_yaml(
            Some(
                "{z_engine: [{type: transport_header, name: z}], a_engine: [{type: transport_header, name: a}]}",
            ),
            Some("{group_entry: [{type: authorized_identity, name: customer_id}]}"),
            Some("{pipeline_entry: [{type: transport_header, name: request_id}]}"),
        );
        let config: OtelDataflowSpec =
            serde_yaml::from_str(&yaml).expect("context declarations deserialize");
        let resolved = config.resolve();
        let main = resolved
            .pipelines
            .iter()
            .find(|pipeline| pipeline.role == ResolvedPipelineRole::Regular)
            .expect("regular pipeline is resolved");
        let names = main
            .policies
            .context
            .entries
            .keys()
            .map(|name| name.as_str())
            .collect::<Vec<_>>();

        assert_eq!(
            names,
            ["a_engine", "group_entry", "pipeline_entry", "z_engine"]
        );

        let observability = resolved
            .pipelines
            .iter()
            .find(|pipeline| pipeline.role == ResolvedPipelineRole::ObservabilityInternal)
            .expect("observability pipeline is resolved");
        assert!(observability.policies.context.entries.is_empty());
    }

    /// Scenario: sibling pipeline groups reuse a context entry name.
    /// Guarantees: declarations that are never jointly visible do not conflict.
    #[test]
    fn accepts_context_entry_name_reuse_in_sibling_groups() {
        let yaml = r#"
version: otel_dataflow/v1
engine: {}
groups:
  first:
    policies:
      context:
        entries:
          tenant: [{type: transport_header, name: first_tenant}]
    pipelines: {}
  second:
    policies:
      context:
        entries:
          tenant: [{type: transport_header, name: second_tenant}]
    pipelines: {}
"#;

        let _config =
            OtelDataflowSpec::from_yaml(yaml).expect("sibling declarations are independent");
    }

    /// Scenario: a group shadows an engine context entry visible to the same pipeline.
    /// Guarantees: validation rejects ambiguous names rather than selecting a nearest scope.
    #[test]
    fn rejects_context_entry_shadowing_across_visible_scopes() {
        let yaml = context_engine_yaml(
            Some("{tenant: [{type: transport_header, name: engine_tenant}]}"),
            Some("{tenant: [{type: transport_header, name: group_tenant}]}"),
            None,
        );
        let error = OtelDataflowSpec::from_yaml(&yaml).expect_err("shadowing must fail");

        assert!(error.to_string().contains("cannot shadow one another"));
        assert!(
            error
                .to_string()
                .contains("policies.context.entries.tenant")
        );
        assert!(
            error
                .to_string()
                .contains("groups.default.policies.context.entries.tenant")
        );
    }

    /// Scenario: a pipeline shadows a context entry visible from its group.
    /// Guarantees: validation reports the exact conflicting pipeline and group paths.
    #[test]
    fn rejects_pipeline_context_entry_shadowing() {
        let yaml = context_engine_yaml(
            None,
            Some("{tenant: [{type: transport_header, name: group_tenant}]}"),
            Some("{tenant: [{type: transport_header, name: pipeline_tenant}]}"),
        );
        let error = OtelDataflowSpec::from_yaml(&yaml).expect_err("shadowing must fail");
        let message = error.to_string();

        assert!(
            message.contains("groups.default.policies.context.entries.tenant"),
            "{message}"
        );
        assert!(
            message.contains("groups.default.pipelines.main.policies.context.entries.tenant"),
            "{message}"
        );
    }

    /// Scenario: a pipeline group without pipelines shadows an engine context entry.
    /// Guarantees: group-scope validation rejects shadowing independently of pipeline count.
    #[test]
    fn rejects_context_entry_shadowing_in_empty_group() {
        let yaml = r#"
version: otel_dataflow/v1
policies:
  context:
    entries:
      tenant: [{type: transport_header, name: engine_tenant}]
engine: {}
groups:
  default:
    policies:
      context:
        entries:
          tenant: [{type: transport_header, name: group_tenant}]
    pipelines: {}
"#;

        let error = OtelDataflowSpec::from_yaml(yaml).expect_err("shadowing must fail");

        assert!(error.to_string().contains("cannot shadow one another"));
        assert!(
            error
                .to_string()
                .contains("groups.default.policies.context.entries.tenant")
        );
    }

    /// Scenario: a context declaration moves from engine to group scope, with its condition
    /// parts written in a different order.
    /// Guarantees: the resolved context policy is identical, so neither the declaring scope nor
    /// part order distinguishes the pipelines.
    #[test]
    fn resolved_context_policy_ignores_declaring_scope_and_part_order() {
        let entries = "{tenant: [{type: transport_header, name: tenant_id}, \
            {type: transport_header_match, name: env, value: prod}, \
            {type: transport_header_match, name: region, value: east}]}";
        let reordered = "{tenant: [{type: transport_header_match, name: region, value: east}, \
            {type: transport_header, name: tenant_id}, \
            {type: transport_header_match, name: env, value: prod}]}";
        let engine = serde_yaml::from_str::<OtelDataflowSpec>(&context_engine_yaml(
            Some(entries),
            None,
            None,
        ))
        .expect("engine declaration deserializes")
        .resolve()
        .pipelines
        .into_iter()
        .find(|pipeline| pipeline.role == ResolvedPipelineRole::Regular)
        .expect("engine-scoped pipeline");
        let group = serde_yaml::from_str::<OtelDataflowSpec>(&context_engine_yaml(
            None,
            Some(reordered),
            None,
        ))
        .expect("group declaration deserializes")
        .resolve()
        .pipelines
        .into_iter()
        .find(|pipeline| pipeline.role == ResolvedPipelineRole::Regular)
        .expect("group-scoped pipeline");

        assert_eq!(engine.policies.context, group.policies.context);
        assert!(engine.runtime_matches(&group));
        assert!(engine.runtime_shape_matches_ignoring_resources(&group));
    }

    /// Scenario: a regular pipeline resolves a declared context entry with no runtime consumer.
    /// Guarantees: declaration-only context policy is retained without invalidating the pipeline.
    #[test]
    fn accepts_unused_context_entries_in_runtime_pipelines() {
        let yaml = context_engine_yaml(
            Some("{tenant: [{type: transport_header, name: tenant_id}]}"),
            None,
            None,
        );
        let config = OtelDataflowSpec::from_yaml(&yaml).expect("unused declarations remain valid");
        let regular = config
            .resolve()
            .pipelines
            .into_iter()
            .find(|pipeline| pipeline.role == ResolvedPipelineRole::Regular)
            .expect("regular pipeline is resolved");

        assert_eq!(regular.policies.context.entries.len(), 1);
        assert!(
            regular
                .policies
                .context
                .entries
                .keys()
                .any(|name| name.as_str() == "tenant")
        );
    }

    /// Scenario: context declarations are configured on the internal observability pipeline.
    /// Guarantees: the restricted observability policy schema rejects the unsupported family.
    #[test]
    fn rejects_context_policy_on_observability_pipeline() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  observability:
    pipeline:
      policies:
        context:
          entries:
            tenant: [{type: transport_header, name: tenant_id}]
groups: {}
"#;

        let error =
            OtelDataflowSpec::from_yaml(yaml).expect_err("observability context is unsupported");

        assert!(error.to_string().contains("context"));
    }

    #[test]
    fn bundled_configs_parse_as_engine_configs() {
        let mut dirs = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../configs")];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(&dir).unwrap_or_else(|e| {
                panic!("failed to read configs directory {}: {e}", dir.display())
            }) {
                let path = entry.expect("failed to read dir entry").path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }

                let is_yaml = matches!(
                    path.extension().and_then(|ext| ext.to_str()),
                    Some("yaml" | "yml")
                );
                if !is_yaml {
                    continue;
                }

                let parsed = OtelDataflowSpec::from_file(&path);
                assert!(
                    parsed.is_ok(),
                    "failed to parse engine config {}: {parsed:?}",
                    path.display()
                );
            }
        }
    }

    /// Kubernetes CRD compatibility tests.
    ///
    /// These tests ensure `OtelDataflowSpec` remains representable as a Kubernetes
    /// CustomResourceDefinition via kube-rs. This catches issues like:
    ///
    /// - Untagged enums (not representable in OpenAPI)
    /// - `HashMap` with non-string keys
    /// - Recursive types without `Box`
    ///
    /// If these tests fail after modifying config structs, see:
    /// - https://github.com/kube-rs/kube/issues/779
    /// - https://kube.rs/controllers/object/#extracting-the-crd
    #[derive(CustomResource, Serialize, Deserialize, Clone, Debug, JsonSchema)]
    #[kube(
        group = "opentelemetry.example.com",
        version = "v1",
        kind = "OtelDataflow",
        namespaced
    )]
    pub struct OtelDataflowCrd {
        pub spec: OtelDataflowSpec,
    }

    #[test]
    fn crd_generation_succeeds_and_has_valid_structure() {
        let crd = OtelDataflow::crd();

        assert_eq!(crd.spec.group, "opentelemetry.example.com");
        assert_eq!(crd.spec.names.kind, "OtelDataflow");

        let version = crd.spec.versions.first().expect("must have a version");
        let schema = version
            .schema
            .as_ref()
            .and_then(|s| s.open_api_v3_schema.as_ref())
            .expect("must have OpenAPI schema");

        // `properties` is a BTreeMap<String, JSONSchemaProps> directly on the struct
        let spec_schema = schema
            .properties
            .as_ref()
            .and_then(|props| props.get("spec"))
            .expect("CRD must have a 'spec' property");

        let has_properties = spec_schema
            .properties
            .as_ref()
            .is_some_and(|p| !p.is_empty());

        assert!(
            has_properties,
            "CRD spec should have properties; empty schema may indicate unrepresentable types"
        );
    }

    #[test]
    fn crd_passes_validation() {
        use k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition;

        let crd = OtelDataflow::crd();

        // Roundtrip through k8s-openapi's CRD type to verify compatibility
        let json = serde_json::to_value(&crd).expect("serialize");
        let _parsed: CustomResourceDefinition =
            serde_json::from_value(json).expect("CRD should be valid according to k8s-openapi");
    }

    /// Scenario: context entry variants use CEL rules for their variant-specific fields.
    /// Guarantees: kube-rs preserves the rules in the generated Kubernetes CRD.
    #[test]
    fn context_entry_part_validation_rules_survive_crd_generation() {
        let rendered =
            serde_json::to_string(&OtelDataflow::crd()).expect("CRD should serialize to JSON");

        assert!(rendered.contains(
            "self.type in ['constant', 'randomness', 'transport_header_match'] ? has(self.value) : !has(self.value)"
        ));
        assert!(rendered.contains(
            "self.type in ['transport_header', 'authorized_identity'] || !has(self.store_as)"
        ));
        assert!(rendered.contains("self.name.matches('^[!-9;-~]+$')"));
        assert!(rendered.contains("!has(self.store_as) || self.store_as.matches('^[!-9;-~]+$')"));
        assert!(
            rendered.contains(
                "self.type != 'randomness' || (has(self.value) && self.value == 'uuid7')"
            )
        );
    }

    /// Scenario: the generated CRD includes named context entry selectors.
    /// Guarantees: Kubernetes admission accepts the string references consumed by serde.
    #[test]
    fn context_entry_references_are_strings_in_crd() {
        fn contains_named_string_items(value: &Value) -> bool {
            match value {
                Value::Object(object) => {
                    object
                        .get("named")
                        .and_then(|named| named.get("items"))
                        .and_then(|items| items.get("type"))
                        .is_some_and(|schema_type| schema_type == "string")
                        || object.values().any(contains_named_string_items)
                }
                Value::Array(values) => values.iter().any(contains_named_string_items),
                _ => false,
            }
        }

        let crd = serde_json::to_value(OtelDataflow::crd()).expect("CRD should serialize to JSON");

        assert!(
            contains_named_string_items(&crd),
            "named context entry references should be string items"
        );
    }

    #[test]
    fn spec_roundtrips_through_crd_serialization() {
        let yaml = valid_engine_yaml(ENGINE_CONFIG_VERSION_V1);
        let original = OtelDataflowSpec::from_yaml(&yaml).expect("fixture should parse");

        let crd_instance = OtelDataflowCrd {
            spec: original.clone(),
        };

        // JSON roundtrip
        let json = serde_json::to_value(&crd_instance).expect("serialize to JSON");
        let from_json: OtelDataflowCrd =
            serde_json::from_value(json).expect("deserialize from JSON");
        assert_eq!(from_json.spec.version, original.version);

        // YAML roundtrip (how CRDs are typically applied)
        let yaml_str = serde_yaml::to_string(&crd_instance).expect("serialize to YAML");
        let from_yaml: OtelDataflowCrd =
            serde_yaml::from_str(&yaml_str).expect("deserialize from YAML");
        assert_eq!(from_yaml.spec.version, original.version);
    }

    #[test]
    fn configs_with_different_values_are_not_equal() {
        let yaml = valid_engine_yaml(ENGINE_CONFIG_VERSION_V1);
        let mut config1 = OtelDataflowSpec::from_yaml(&yaml).expect("should parse");
        let config2 = OtelDataflowSpec::from_yaml(&yaml).expect("should parse");

        config1.version = "v999".to_string();
        assert_ne!(config1, config2);
    }

    #[test]
    fn nested_config_changes_are_not_equal() {
        let yaml = valid_engine_yaml(ENGINE_CONFIG_VERSION_V1);
        let config1 = OtelDataflowSpec::from_yaml(&yaml).expect("should parse");
        let mut config2 = OtelDataflowSpec::from_yaml(&yaml).expect("should parse");

        // Mutate something buried a few levels deep
        _ = config2
            .groups
            .values_mut()
            .next()
            .unwrap()
            .topics
            .insert("fake_topic".into(), TopicSpec::default());

        assert_ne!(config1, config2);
    }

    #[test]
    fn yaml_field_ordering_does_not_affect_equality() {
        // Same logical config, different YAML key ordering
        let yaml1 = format!(
            r#"
            version: "{ENGINE_CONFIG_VERSION_V1}"
            engine: {{}}
            groups: {{}}
        "#
        );
        let yaml2 = format!(
            r#"
            groups: {{}}
            version: "{ENGINE_CONFIG_VERSION_V1}"
            engine: {{}}
        "#
        );

        let config1 = OtelDataflowSpec::from_yaml(&yaml1).expect("should parse");
        let config2 = OtelDataflowSpec::from_yaml(&yaml2).expect("should parse");
        assert_eq!(config1, config2);
    }

    /// Scenario: an engine spec declares engine-scoped and group-scoped extensions and nodes bind them.
    /// Guarantees: validation accepts bindings to visible engine, group, and pipeline extensions,
    /// and sibling groups may independently reuse the same extension ID.
    #[test]
    fn scoped_extensions_validate_visible_bindings_and_allow_sibling_groups() {
        let yaml = r#"
version: otel_dataflow/v1
extensions:
  engine_ext:
    type: "urn:test:extension:shared"
engine: {}
groups:
  g1:
    extensions:
      group_ext:
        type: "urn:test:extension:shared"
    pipelines:
      p1:
        extensions:
          pipe_ext:
            type: "urn:test:extension:local"
        nodes:
          recv:
            type: "urn:test:receiver:example"
          proc:
            type: "urn:test:processor:example"
            capabilities:
              cap_engine: engine_ext
              cap_group: group_ext
              cap_pipe: pipe_ext
          exp:
            type: "urn:test:exporter:example"
        connections:
          - from: recv
            to: proc
          - from: proc
            to: exp
  g2:
    extensions:
      group_ext:
        type: "urn:test:extension:shared"
    pipelines:
      p2:
        nodes:
          recv:
            type: "urn:test:receiver:example"
          exp:
            type: "urn:test:exporter:example"
            capabilities:
              cap_engine: engine_ext
              cap_group: group_ext
        connections:
          - from: recv
            to: exp
"#;
        let config = OtelDataflowSpec::from_yaml(yaml).expect("valid scoped extensions config");
        assert!(config.has_scoped_extensions());
        assert!(config.extensions.contains_key("engine_ext"));
        assert!(config.groups["g1"].extensions.contains_key("group_ext"));
        assert!(config.groups["g2"].extensions.contains_key("group_ext"));
    }

    /// Scenario: a pipeline attempts to bind an extension declared in a sibling group or under
    /// `engine.controller.extensions`.
    /// Guarantees: cross-group bindings and bindings to bootstrap-only controller extensions fail
    /// config validation.
    #[test]
    fn scoped_extensions_reject_cross_group_and_controller_extension_bindings() {
        let cross_group = r#"
version: otel_dataflow/v1
engine: {}
groups:
  g1:
    extensions:
      only_in_g1:
        type: "urn:test:extension:shared"
    pipelines: {}
  g2:
    pipelines:
      p2:
        nodes:
          recv:
            type: "urn:test:receiver:example"
          exp:
            type: "urn:test:exporter:example"
            capabilities:
              cap: only_in_g1
        connections:
          - from: recv
            to: exp
"#;
        let err = OtelDataflowSpec::from_yaml(cross_group).expect_err("cross-group must fail");
        assert!(err.to_string().contains("only_in_g1"), "{err}");

        let controller_only = r#"
version: otel_dataflow/v1
engine:
  controller:
    extensions:
      bootstrap_ext:
        type: "urn:test:extension:controller"
groups:
  g1:
    pipelines:
      p1:
        nodes:
          recv:
            type: "urn:test:receiver:example"
          exp:
            type: "urn:test:exporter:example"
            capabilities:
              cap: bootstrap_ext
        connections:
          - from: recv
            to: exp
"#;
        let err = OtelDataflowSpec::from_yaml(controller_only)
            .expect_err("binding to controller.extensions must fail");
        assert!(err.to_string().contains("bootstrap_ext"), "{err}");
    }

    /// Scenario: inner scopes (group or pipeline) redeclare an extension ID visible from an
    /// enclosing engine or group scope.
    /// Guarantees: strict no-shadowing validation rejects all three combinations and names both
    /// conflicting config paths, even when the shadowing group has no pipelines.
    #[test]
    fn scoped_extensions_reject_shadowing_across_visible_scopes() {
        let group_shadows_engine = r#"
version: otel_dataflow/v1
extensions:
  shared_id:
    type: "urn:test:extension:shared"
engine: {}
groups:
  g1:
    extensions:
      shared_id:
        type: "urn:test:extension:shared"
    pipelines: {}
"#;
        let err = OtelDataflowSpec::from_yaml(group_shadows_engine)
            .expect_err("group shadowing engine must fail")
            .to_string();
        assert!(err.contains("cannot shadow one another"), "{err}");
        assert!(err.contains("extensions.shared_id"), "{err}");
        assert!(err.contains("groups.g1.extensions.shared_id"), "{err}");

        let pipeline_shadows_group = r#"
version: otel_dataflow/v1
engine: {}
groups:
  g1:
    extensions:
      shared_id:
        type: "urn:test:extension:shared"
    pipelines:
      p1:
        extensions:
          shared_id:
            type: "urn:test:extension:shared"
        nodes:
          recv:
            type: "urn:test:receiver:example"
          exp:
            type: "urn:test:exporter:example"
        connections:
          - from: recv
            to: exp
"#;
        let err = OtelDataflowSpec::from_yaml(pipeline_shadows_group)
            .expect_err("pipeline shadowing group must fail")
            .to_string();
        assert!(err.contains("groups.g1.extensions.shared_id"), "{err}");
        assert!(
            err.contains("groups.g1.pipelines.p1.extensions.shared_id"),
            "{err}"
        );

        let pipeline_shadows_engine = r#"
version: otel_dataflow/v1
extensions:
  shared_id:
    type: "urn:test:extension:shared"
engine: {}
groups:
  g1:
    pipelines:
      p1:
        extensions:
          shared_id:
            type: "urn:test:extension:shared"
        nodes:
          recv:
            type: "urn:test:receiver:example"
          exp:
            type: "urn:test:exporter:example"
        connections:
          - from: recv
            to: exp
"#;
        let err = OtelDataflowSpec::from_yaml(pipeline_shadows_engine)
            .expect_err("pipeline shadowing engine must fail")
            .to_string();
        assert!(err.contains("extensions.shared_id"), "{err}");
        assert!(
            err.contains("groups.g1.pipelines.p1.extensions.shared_id"),
            "{err}"
        );
    }

    /// Scenario: engine-scoped and group-scoped extensions contain credential headers in `config`.
    /// Guarantees: `OtelDataflowSpec::redacted_for_snapshot()` masks both while keeping the original
    /// spec intact.
    #[test]
    fn redacted_for_snapshot_masks_engine_and_group_extension_headers() {
        let yaml = r#"
version: otel_dataflow/v1
extensions:
  engine_auth:
    type: "urn:test:extension:auth"
    config:
      headers:
        authorization: "Bearer engine-ext-secret"
engine: {}
groups:
  g1:
    extensions:
      group_auth:
        type: "urn:test:extension:auth"
        config:
          headers:
            authorization: "Bearer group-ext-secret"
    pipelines: {}
"#;
        let spec = OtelDataflowSpec::from_yaml(yaml).expect("valid spec");
        let redacted = spec.redacted_for_snapshot();
        let redacted_json = serde_json::to_string(&redacted).expect("redacted serializes");
        assert!(
            !redacted_json.contains("engine-ext-secret"),
            "engine extension secret leaked: {redacted_json}"
        );
        assert!(
            !redacted_json.contains("group-ext-secret"),
            "group extension secret leaked: {redacted_json}"
        );
        assert!(redacted_json.contains(crate::node::REDACTED_HEADER_VALUE));

        let original_json = serde_json::to_string(&spec).expect("original serializes");
        assert!(original_json.contains("engine-ext-secret"));
        assert!(original_json.contains("group-ext-secret"));
    }

    /// Scenario: engine-scoped or group-scoped `extensions` repeats the same extension key.
    /// Guarantees: YAML deserialization rejects duplicate keys instead of silently overwriting.
    #[test]
    fn scoped_extensions_reject_duplicate_keys() {
        let dup_engine = r#"
version: otel_dataflow/v1
extensions:
  dup:
    type: "urn:test:extension:a"
  dup:
    type: "urn:test:extension:b"
engine: {}
groups: {}
"#;
        let err = OtelDataflowSpec::from_yaml(dup_engine).expect_err("duplicate key must fail");
        assert!(err.to_string().contains("duplicate extension key"), "{err}");

        let dup_group = r#"
version: otel_dataflow/v1
engine: {}
groups:
  g1:
    extensions:
      dup:
        type: "urn:test:extension:a"
      dup:
        type: "urn:test:extension:b"
    pipelines: {}
"#;
        let err = OtelDataflowSpec::from_yaml(dup_group).expect_err("duplicate key must fail");
        assert!(err.to_string().contains("duplicate extension key"), "{err}");
    }
}
