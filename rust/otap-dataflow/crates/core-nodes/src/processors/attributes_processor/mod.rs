// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Attributes processor for OTAP pipelines.
//!
//! This processor provides attribute transformations for telemetry data. It operates
//! on OTAP Arrow payloads (OtapArrowRecords and OtapArrowBytes) and can convert OTLP
//! bytes to OTAP for processing.
//!
//! Supported actions (current subset):
//! - `rename`: Renames an attribute key (non-standard deviation from the Go collector).
//! - `delete`: Removes an attribute by key.
//! - `insert`: Inserts a new attribute (only if the key doesn't already exist).
//! - `upsert`: Inserts a new attribute, or updates the value if the key already exists.
//! - `update`: Updates an existing attribute only if the key already exists.
//! - `hash`: Replaces existing scalar attribute values with lowercase hex SHA-256 hashes.
//!
//! Unsupported actions are ignored if present in the config:
//! `extract`, `convert`.
//! We may add support for them later.
//!
//! Example configuration (YAML):
//! You can optionally scope the transformation using `apply_to`. Valid values: signal, resource, scope.
//! If omitted, defaults to `signal`.
//! ```yaml
//! actions:
//!   - action: "rename"
//!     source_key: "http.method"
//!     destination_key: "rpc.method"       # Renames http.method to rpc.method
//!   - key: "db.statement"
//!     action: "delete"       # Removes db.statement attribute
//! # apply_to: ["signal", "resource"]  # Optional; defaults to ["signal"]
//! ```
//!
//! Implementation uses otel_arrow_dfe_pdata::otap::transform::transform_attributes for
//! efficient batch processing of Arrow record batches.

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = ATTRIBUTES_PROCESSOR_URN,
    target = "otel.processor.attribute",
);

use async_trait::async_trait;
use linkme::distributed_slice;
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_engine::config::ProcessorConfig;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_engine::context_declaration::{
    ConfigNodeContextDeclaration, ContextConsumerSelector, ContextDeclaration,
    ContextDeclarationProvider, NodeContextDeclarations,
};
use otel_arrow_dfe_engine::control::NackMsg;
use otel_arrow_dfe_engine::error::Error as EngineError;
use otel_arrow_dfe_engine::local::processor as local;
use otel_arrow_dfe_engine::message::Message;
use otel_arrow_dfe_engine::node::NodeId;
use otel_arrow_dfe_engine::process_duration::ComputeDuration;
use otel_arrow_dfe_engine::processor::ProcessorWrapper;
use otel_arrow_dfe_engine::{
    ConsumerEffectHandlerExtension, MessageSourceLocalEffectHandlerExtension,
};
use otel_arrow_dfe_otap::{
    OTAP_PROCESSOR_FACTORIES,
    opaque_string::OpaqueString,
    pdata::{Context, OtapPdata, PdataEffectHandlerExtension},
};
#[cfg(test)]
use otel_arrow_dfe_pdata::TryIntoWithOptions;
use otel_arrow_dfe_pdata::otap::transform::apply_attribute_transform;
use otel_arrow_dfe_pdata::otap::{
    OtapArrowRecords,
    transform::{
        AttributesTransform, DeleteTransform, HashSpec, HashTransform, InsertTransform,
        LiteralValue, RenameTransform, UpdateTransform, UpsertTransform,
    },
};
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use smallvec::SmallVec;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

mod enrichment;
#[cfg(test)]
mod enrichment_tests;
mod metrics;
mod plan;

pub use enrichment::ConfiguredValue;
pub use plan::{ActionSignal, ScopedAction};
use plan::{CompiledTransform, signal_index};

/// URN for the AttributesProcessor
pub const ATTRIBUTES_PROCESSOR_URN: &str = "urn:otel:processor:attribute";

#[derive(Debug, Clone, Serialize, Deserialize)]
/// Actions that can be performed on attributes.
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
pub enum Action {
    /// Rename an existing attribute key (non-standard; deviates from Go config).
    Rename {
        /// The source key to rename from.
        source_key: String,
        /// The destination key to rename to.
        destination_key: String,
    },

    /// Delete an attribute by key.
    Delete {
        /// The attribute key to delete.
        key: String,
    },

    /// Insert a new attribute (only if key doesn't already exist).
    Insert {
        /// The attribute key to insert.
        key: String,
        /// Existing literal value or nested dynamic source configuration.
        value: ConfiguredValue,
    },

    /// Upsert an attribute: insert if key doesn't exist, or update value if it does.
    Upsert {
        /// The attribute key to upsert.
        key: String,
        /// Existing literal value or nested dynamic source configuration.
        value: ConfiguredValue,
    },

    /// Update an existing attribute without inserting missing keys.
    Update {
        /// The attribute key to update.
        key: String,
        /// Existing literal value or nested dynamic source configuration.
        value: ConfiguredValue,
    },

    /// Hash an existing scalar attribute value using SHA-256.
    ///
    /// The replacement value is a lowercase hex string. The hash input is `salt || value`, where
    /// scalar values are encoded as UTF-8 for strings, raw bytes for byte arrays, a single `0` or
    /// `1` byte for booleans, and little-endian bytes for `i64` and `f64` values.
    Hash {
        /// The attribute key to hash.
        key: String,
        /// The hashing algorithm to use. Defaults to `sha256`.
        #[serde(default = "default_hash_algorithm")]
        algorithm: HashAlgorithm,
        /// Salt prepended to the attribute bytes before hashing.
        ///
        /// Stored as an [`OpaqueString`] so that derived `Debug` output does not leak the salt
        /// into logs, panics, or diagnostic dumps. The salt is still round-trippable via
        /// `Serialize`/`Deserialize`, so configuration reload and persistence are unaffected.
        #[serde(default)]
        salt: OpaqueString,
    },

    /// Other actions are accepted for forward-compatibility but ignored.
    /// These variants allow deserialization of Go-style configs without effect.
    #[serde(other)]
    Unsupported,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
/// Supported hash algorithms for the `hash` action.
pub enum HashAlgorithm {
    /// SHA-256.
    Sha256,
}

const fn default_hash_algorithm() -> HashAlgorithm {
    HashAlgorithm::Sha256
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
/// Configuration for the AttributesProcessor.
///
/// Accepts configuration in the same format as the OpenTelemetry Collector's attributes processor.
/// Supported actions: rename (deviation), delete, insert, upsert, update, hash.
/// Others are ignored.
///
/// You can control which attribute domains are transformed via `apply_to`.
/// Valid values: "signal" (default), "resource", "scope".
///
/// For metrics, the "signal" domain targets data point attributes only (gauge, sum, histogram,
/// exponential histogram, and summary) and intentionally excludes `Metric.metadata` and
/// `Exemplar.filtered_attributes`.
#[serde(deny_unknown_fields)]
pub struct Config {
    /// List of actions to apply in order.
    #[serde(default)]
    pub actions: Vec<ScopedAction>,

    /// Attribute domains to apply transforms to. Defaults to ["signal"].
    #[serde(default)]
    pub apply_to: Option<Vec<String>>,
}

impl ConfigNodeContextDeclaration for Config {
    fn context_declarations(&self) -> NodeContextDeclarations {
        let entries = [SignalType::Logs, SignalType::Metrics, SignalType::Traces]
            .into_iter()
            .flat_map(|signal| plan::effective_value_actions(&self.actions, signal))
            .filter_map(|(_, _, value)| match value {
                ConfiguredValue::Dynamic { source } => Some(source),
                _ => None,
            })
            .flat_map(enrichment::context_entries)
            .collect::<BTreeSet<_>>();
        if entries.is_empty() {
            return NodeContextDeclarations::default();
        }
        [ContextDeclaration::Consumes {
            selector: ContextConsumerSelector::Entries {
                entries: entries.into_iter().collect(),
            },
        }]
        .into_iter()
        .collect()
    }
}

/// Processor that applies attribute transformations to OTAP attribute batches.
///
/// Implements the OpenTelemetry Collector's attributes processor functionality using
/// efficient Arrow operations across all attribute types (resource, scope, and
/// signal-specific attributes) for logs, metrics, and traces telemetry.
pub struct AttributesProcessor {
    // Pre-computed transform to avoid rebuilding per message
    plans: [CompiledTransform; 3],
    // Pre-computed flags for domain lookup
    has_resource_domain: bool,
    has_scope_domain: bool,
    has_signal_domain: bool,
    // Metrics handle
    metrics: metrics::AttributesProcessorMetrics,
    // Opt-in compute-duration timing
    compute_duration: ComputeDuration,
    pipeline_ctx: PipelineContext,
}

impl AttributesProcessor {
    /// Creates a new AttributesProcessor from configuration.
    ///
    /// Transforms the Go collector-style configuration into the operations
    /// supported by the underlying Arrow attribute transform API.
    #[must_use = "AttributesProcessor creation may fail and return a ConfigError"]
    pub fn from_config(
        pipeline_ctx: PipelineContext,
        config: &Value,
    ) -> Result<Self, otel_arrow_dfe_config::error::Error> {
        let cfg: Config =
            serde_json::from_value(config.clone()).map_err(|e| ConfigError::InvalidUserConfig {
                error: format!("Failed to parse AttributesProcessor configuration: {e}"),
            })?;
        Self::new(pipeline_ctx, cfg)
    }

    /// Creates a new AttributesProcessor with the given parsed configuration.
    fn new(
        pipeline_ctx: PipelineContext,
        config: Config,
    ) -> Result<Self, otel_arrow_dfe_config::error::Error> {
        let plans = compile_config(&config)?;
        if !config.context_declarations().is_empty() {
            config.validate_context_declarations(&pipeline_ctx)?;
        }

        let domains = parse_apply_to(config.apply_to.as_ref());

        // Pre-compute domain checks
        let has_resource_domain = domains.contains(&ApplyDomain::Resource);
        let has_scope_domain = domains.contains(&ApplyDomain::Scope);
        let has_signal_domain = domains.contains(&ApplyDomain::Signal);

        Ok(Self {
            plans,
            has_resource_domain,
            has_scope_domain,
            has_signal_domain,
            metrics: metrics::AttributesProcessorMetrics::new(&pipeline_ctx),
            compute_duration: ComputeDuration::new(&pipeline_ctx),
            pipeline_ctx,
        })
    }

    #[allow(clippy::result_large_err)]
    fn apply_transform_with_stats(
        &self,
        records: &mut OtapArrowRecords,
        signal: SignalType,
        dynamic: &AttributesTransform,
    ) -> Result<SmallVec<[(metrics::TargetDomain, u64, u64, u64, u64, u64, u64); 3]>, EngineError>
    {
        let mut per_domain = SmallVec::new();

        // Helper closure to aggregate stats across a slice of payload types.
        let mut apply_domain =
            |payloads: &[ArrowPayloadType]| -> Result<(u64, u64, u64, u64, u64, u64), EngineError> {
                let mut deleted = 0u64;
                let mut renamed = 0u64;
                let mut inserted = 0u64;
                let mut upserted = 0u64;
                let mut updated = 0u64;
                let mut hashed = 0u64;
                for &payload_ty in payloads {
                    // Config validation guarantees disjoint keys, including rename endpoints.
                    for transform in [&self.plans[signal_index(signal)].transform, dynamic] {
                        if plan::is_noop(transform) {
                            continue;
                        }
                        let stats =
                            apply_attribute_transform(records, payload_ty, transform, true)?
                                .unwrap_or_default();
                        deleted += stats.deleted_entries;
                        renamed += stats.renamed_entries;
                        inserted += stats.inserted_entries;
                        upserted += stats.upserted_entries;
                        updated += stats.updated_entries;
                        hashed += stats.hashed_entries;
                    }
                }

                Ok((deleted, renamed, inserted, upserted, updated, hashed))
            };

        if self.has_signal_domain {
            let payloads = match signal {
                SignalType::Logs => payload_sets::LOGS_SIGNAL,
                SignalType::Metrics => payload_sets::METRICS_SIGNAL,
                SignalType::Traces => payload_sets::TRACES_SIGNAL,
            };
            let (d, r, i, u, upd, h) = apply_domain(payloads)?;
            per_domain.push((metrics::TargetDomain::Signal, d, r, i, u, upd, h));
        }

        if self.has_resource_domain {
            let (d, r, i, u, upd, h) = apply_domain(payload_sets::RESOURCE_ONLY)?;
            per_domain.push((metrics::TargetDomain::Resource, d, r, i, u, upd, h));
        }

        if self.has_scope_domain {
            let (d, r, i, u, upd, h) = apply_domain(payload_sets::SCOPE_ONLY)?;
            per_domain.push((metrics::TargetDomain::Scope, d, r, i, u, upd, h));
        }

        Ok(per_domain)
    }
}

fn compile_config(config: &Config) -> Result<[CompiledTransform; 3], ConfigError> {
    for action in &config.actions {
        action.validate()?;
    }
    Ok([
        CompiledTransform::new(&config.actions, SignalType::Logs)?,
        CompiledTransform::new(&config.actions, SignalType::Metrics)?,
        CompiledTransform::new(&config.actions, SignalType::Traces)?,
    ])
}

fn validate_config(value: &Value) -> Result<(), ConfigError> {
    let config: Config =
        serde_json::from_value(value.clone()).map_err(|error| ConfigError::InvalidUserConfig {
            error: error.to_string(),
        })?;
    compile_config(&config).map(|_| ())
}

#[async_trait(?Send)]
impl local::Processor<OtapPdata> for AttributesProcessor {
    async fn process(
        &mut self,
        msg: Message<OtapPdata>,
        effect_handler: &mut local::EffectHandler<OtapPdata>,
    ) -> Result<(), EngineError> {
        match msg {
            Message::Control(control_msg) => match control_msg {
                otel_arrow_dfe_engine::control::NodeControlMsg::Config { config } => {
                    let replacement = serde_json::from_value::<Config>(config)
                        .map_err(|error| ConfigError::InvalidUserConfig {
                            error: error.to_string(),
                        })
                        .and_then(|config| {
                            let plans = compile_config(&config)?;
                            if !config.context_declarations().is_empty() {
                                config.validate_context_declarations(&self.pipeline_ctx)?;
                            }
                            Ok((config, plans))
                        });
                    match replacement {
                        Ok((config, plans)) => {
                            self.plans = plans;
                            let domains = parse_apply_to(config.apply_to.as_ref());
                            self.has_resource_domain = domains.contains(&ApplyDomain::Resource);
                            self.has_scope_domain = domains.contains(&ApplyDomain::Scope);
                            self.has_signal_domain = domains.contains(&ApplyDomain::Signal);
                        }
                        Err(error) => {
                            otel_arrow_dfe_telemetry::otel_warn!(
                                "attributes_processor.reconfigure_error", message = %error
                            );
                        }
                    }
                    Ok(())
                }
                otel_arrow_dfe_engine::control::NodeControlMsg::CollectTelemetry {
                    mut metrics_reporter,
                } => {
                    let _ = self.metrics.report(&mut metrics_reporter);
                    self.compute_duration.report(&mut metrics_reporter);
                    Ok(())
                }
                _ => Ok(()),
            },
            Message::PData(mut pdata) => {
                let signal = pdata.signal_type();
                if self.plans[signal_index(signal)].is_noop() {
                    return effect_handler
                        .send_message_with_source_node(pdata)
                        .await
                        .map_err(Into::into);
                }
                let interests = effect_handler.node_interests();
                let started = interests
                    .contains(otel_arrow_dfe_engine::Interests::NODE_LOCAL_DURATION)
                    .then(std::time::Instant::now);
                let resolved = self.plans[signal_index(signal)].resolve(pdata.context_mut());
                let resolution_elapsed = started.map(|start| start.elapsed());
                let dynamic = match resolved {
                    Ok(dynamic) => dynamic,
                    Err(error) => {
                        if let Some(elapsed) = resolution_elapsed {
                            self.compute_duration.record_elapsed(
                                interests,
                                elapsed,
                                otel_arrow_dfe_telemetry::common_attributes::Outcome::Failure,
                            );
                        }
                        self.metrics.record_transform_outcome(
                            otel_arrow_dfe_telemetry::common_attributes::Outcome::Failure,
                        );
                        return effect_handler
                            .notify_nack(NackMsg::new_permanent(error.to_string(), pdata))
                            .await;
                    }
                };
                if plan::is_noop(&self.plans[signal_index(signal)].transform)
                    && plan::is_noop(&dynamic)
                {
                    let res = effect_handler
                        .send_message_with_source_node(pdata)
                        .await
                        .map_err(|e| e.into());
                    return res;
                }

                let (delivery, mut records) = match effect_handler.prepare_otap_work(pdata).await {
                    Ok(work) => work,
                    Err(error) => {
                        if let Some(elapsed) = resolution_elapsed {
                            self.compute_duration.record_elapsed(
                                interests,
                                elapsed,
                                otel_arrow_dfe_telemetry::common_attributes::Outcome::Failure,
                            );
                        }
                        let (error, pdata) = error.into_parts();
                        effect_handler
                            .notify_nack(NackMsg::new_permanent(error.to_string(), pdata))
                            .await?;
                        return Ok(());
                    }
                };
                // Apply transform across selected domains and record per-(action, domain) stats.
                let started = resolution_elapsed.map(|_| std::time::Instant::now());
                let result = self.apply_transform_with_stats(&mut records, signal, &dynamic);
                if let (Some(elapsed), Some(start)) = (resolution_elapsed, started) {
                    self.compute_duration.record_elapsed(
                        interests,
                        elapsed + start.elapsed(),
                        if result.is_ok() {
                            otel_arrow_dfe_telemetry::common_attributes::Outcome::Success
                        } else {
                            otel_arrow_dfe_telemetry::common_attributes::Outcome::Failure
                        },
                    );
                }
                match result {
                    Ok(domain_stats) => {
                        for (domain, deleted, renamed, inserted, upserted, updated, hashed) in
                            domain_stats
                        {
                            if deleted > 0 {
                                self.metrics
                                    .modified_for(metrics::ActionType::Deleted, domain)
                                    .entries
                                    .add(deleted);
                            }
                            if renamed > 0 {
                                self.metrics
                                    .modified_for(metrics::ActionType::Renamed, domain)
                                    .entries
                                    .add(renamed);
                            }
                            if inserted > 0 {
                                self.metrics
                                    .modified_for(metrics::ActionType::Inserted, domain)
                                    .entries
                                    .add(inserted);
                            }
                            if upserted > 0 {
                                self.metrics
                                    .modified_for(metrics::ActionType::Upserted, domain)
                                    .entries
                                    .add(upserted);
                            }
                            if updated > 0 {
                                self.metrics
                                    .modified_for(metrics::ActionType::Updated, domain)
                                    .entries
                                    .add(updated);
                            }
                            if hashed > 0 {
                                self.metrics
                                    .modified_for(metrics::ActionType::Hashed, domain)
                                    .entries
                                    .add(hashed);
                            }
                        }
                        self.metrics.record_transform_outcome(
                            otel_arrow_dfe_telemetry::common_attributes::Outcome::Success,
                        );
                    }
                    Err(e) => {
                        self.metrics.record_transform_outcome(
                            otel_arrow_dfe_telemetry::common_attributes::Outcome::Failure,
                        );
                        return effect_handler
                            .notify_nack(NackMsg::new_permanent(
                                e.to_string(),
                                delivery.into_pdata(),
                            ))
                            .await;
                    }
                }

                effect_handler
                    .send_message_with_source_node(delivery.with_payload(records.into()))
                    .await
                    .map_err(|e| e.into())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ApplyDomain {
    Signal,
    Resource,
    Scope,
}

fn parse_apply_to(apply_to: Option<&Vec<String>>) -> HashSet<ApplyDomain> {
    let mut set = HashSet::new();
    match apply_to {
        None => {
            let _ = set.insert(ApplyDomain::Signal);
        }
        Some(list) => {
            for item in list {
                match item.as_str() {
                    "signal" => {
                        let _ = set.insert(ApplyDomain::Signal);
                    }
                    "resource" => {
                        let _ = set.insert(ApplyDomain::Resource);
                    }
                    "scope" => {
                        let _ = set.insert(ApplyDomain::Scope);
                    }
                    _ => {
                        // Unknown entry: ignore for now; could return config error in future
                    }
                }
            }
            if set.is_empty() {
                let _ = set.insert(ApplyDomain::Signal);
            }
        }
    }
    set
}

/// Factory function to create an AttributesProcessor.
///
/// Accepts configuration in OpenTelemetry Collector attributes processor format.
/// See the module documentation for configuration examples and supported operations.
pub fn create_attributes_processor(
    pipeline_ctx: PipelineContext,
    node: NodeId,
    node_config: Arc<NodeUserConfig>,
    processor_config: &ProcessorConfig,
) -> Result<ProcessorWrapper<OtapPdata>, ConfigError> {
    let proc = AttributesProcessor::from_config(pipeline_ctx, &node_config.config)?;
    Ok(ProcessorWrapper::local(
        proc,
        node,
        node_config,
        processor_config,
    ))
}

/// Register AttributesProcessor as an OTAP processor factory
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Processor)]
#[distributed_slice(OTAP_PROCESSOR_FACTORIES)]
pub static ATTRIBUTES_PROCESSOR_FACTORY: otel_arrow_dfe_engine::ProcessorFactory<OtapPdata> =
    otel_arrow_dfe_engine::ProcessorFactory {
        name: ATTRIBUTES_PROCESSOR_URN,
        create:
            |pipeline_ctx: PipelineContext,
             node: NodeId,
             node_config: Arc<NodeUserConfig>,
             proc_cfg: &ProcessorConfig,
             _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities| {
                create_attributes_processor(pipeline_ctx, node, node_config, proc_cfg)
            },
        work_coordinators: None,
        context_declarations: Some(ContextDeclarationProvider::from_typed_config::<Config>()),
        wiring_contract: otel_arrow_dfe_engine::wiring_contract::WiringContract::UNRESTRICTED,
        validate_config,
    };

// Per-domain payload slices used by apply_transform_with_stats.
mod payload_sets {
    use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType as A;

    // Signal payloads per signal type.
    // NOTE: For metrics, the signal domain targets data point attributes only.
    // `A::MetricAttrs` maps to OTLP `Metric.metadata` (metric-family metadata) and
    // `*_DpExemplarAttrs` maps to OTLP `Exemplar.filtered_attributes`, so both are
    // intentionally excluded from `METRICS_SIGNAL`.
    pub(super) const LOGS_SIGNAL: &[A] = &[A::LogAttrs];
    pub(super) const METRICS_SIGNAL: &[A] = &[
        A::NumberDpAttrs,
        A::HistogramDpAttrs,
        A::ExpHistogramDpAttrs,
        A::SummaryDpAttrs,
    ];
    pub(super) const TRACES_SIGNAL: &[A] = &[A::SpanAttrs, A::SpanEventAttrs, A::SpanLinkAttrs];

    // Resource domain
    pub(super) const RESOURCE_ONLY: &[A] = &[A::ResourceAttrs];

    // Scope domain
    pub(super) const SCOPE_ONLY: &[A] = &[A::ScopeAttrs];
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;
    use otel_arrow_dfe_engine::context::ControllerContext;
    use otel_arrow_dfe_engine::message::Message;
    use otel_arrow_dfe_engine::testing::{node::test_node, processor::TestRuntime};
    use otel_arrow_dfe_otap::pdata::OtapPdata;
    use otel_arrow_dfe_pdata::OtlpProtoBytes;
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::exemplar::Value as ExemplarValue;
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::exponential_histogram_data_point::Buckets;
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::metric::Data;
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
        Exemplar, ExponentialHistogram, ExponentialHistogramDataPoint, Gauge, Histogram,
        HistogramDataPoint, Metric, MetricsData, NumberDataPoint, ResourceMetrics, ScopeMetrics,
        Sum, Summary, SummaryDataPoint,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::{
        collector::logs::v1::ExportLogsServiceRequest,
        common::v1::{AnyValue, InstrumentationScope, KeyValue},
        logs::v1::{LogRecord, ResourceLogs, ScopeLogs, SeverityNumber},
        resource::v1::Resource,
    };
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use prost::Message as _;
    use serde_json::json;

    fn build_logs_with_attrs(
        res_attrs: Vec<KeyValue>,
        scope_attrs: Vec<KeyValue>,
        log_attrs: Vec<KeyValue>,
    ) -> ExportLogsServiceRequest {
        ExportLogsServiceRequest::new(vec![ResourceLogs::new(
            Resource {
                attributes: res_attrs,
                ..Default::default()
            },
            vec![ScopeLogs::new(
                InstrumentationScope {
                    attributes: scope_attrs,
                    ..Default::default()
                },
                vec![
                    LogRecord::build()
                        .time_unix_nano(1u64)
                        .severity_number(SeverityNumber::Info)
                        .event_name("")
                        .attributes(log_attrs)
                        .finish(),
                ],
            )],
        )])
    }

    /// Scenario: Processor configuration misspells an actions or apply_to field.
    /// Guarantees: Factory validation rejects unknown fields instead of using defaults.
    #[test]
    fn test_config_rejects_unknown_fields() {
        for cfg in [
            json!({"actons": [{"action": "delete", "key": "secret"}]}),
            json!({"actions": [], "apply_too": ["resource"]}),
        ] {
            let error = (ATTRIBUTES_PROCESSOR_FACTORY.validate_config)(&cfg).unwrap_err();
            assert!(error.to_string().contains("unknown field"), "{error}");
        }
    }

    /// Scenario: A supported action contains an unknown field or a misplaced apply_to.
    /// Guarantees: Valid actions still parse, but unknown action fields fail factory validation.
    #[test]
    fn test_config_rejects_unknown_action_fields() {
        for action in [
            json!({"action": "rename", "source_key": "old", "destination_key": "new"}),
            json!({"action": "delete", "key": "x"}),
            json!({"action": "insert", "key": "x", "value": "new"}),
            json!({"action": "upsert", "key": "x", "value": "new"}),
            json!({"action": "update", "key": "x", "value": "new"}),
            json!({"action": "hash", "key": "x"}),
        ] {
            (ATTRIBUTES_PROCESSOR_FACTORY.validate_config)(&json!({"actions": [action.clone()]}))
                .unwrap();
            for field in ["extra", "apply_to"] {
                let mut invalid = action.clone();
                invalid[field] = json!(["signal"]);
                let error =
                    (ATTRIBUTES_PROCESSOR_FACTORY.validate_config)(&json!({"actions": [invalid]}))
                        .unwrap_err();
                assert!(error.to_string().contains("unknown field"), "{error}");
            }
        }
    }

    /// Scenario: Unsupported actions contain their operation-specific configuration fields.
    /// Guarantees: Strict supported-action validation preserves acceptance of ignored actions.
    #[test]
    fn test_config_preserves_unsupported_actions() {
        let cfg = json!({"actions": [
            {"action": "extract", "key": "x", "pattern": "(.*)"},
            {"action": "convert", "key": "y", "converted_type": "string"}
        ]});
        (ATTRIBUTES_PROCESSOR_FACTORY.validate_config)(&cfg).unwrap();
        let parsed: Config = serde_json::from_value(cfg).unwrap();
        assert!(
            parsed
                .actions
                .iter()
                .all(|action| matches!(action, Action::Unsupported))
        );
    }

    #[test]
    fn test_config_from_json_parses_actions_and_apply_to_default() {
        let cfg = json!({
            "actions": [
                {"action": "rename", "source_key": "a", "destination_key": "b"},
                {"action": "delete", "key": "x"},
                {"action": "update", "key": "secret", "value": "[REDACTED]"},
                {"action": "hash", "key": "account.id", "algorithm": "sha256", "salt": "pepper"}
            ]
        });
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let parsed = AttributesProcessor::from_config(pipeline_ctx, &cfg).expect("config parse");
        assert!(parsed.plans[0].transform.rename.is_some());
        assert!(parsed.plans[0].transform.delete.is_some());
        assert!(parsed.plans[0].transform.update.is_some());
        assert!(parsed.plans[0].transform.hash.is_some());
        // default apply_to should include Signal
        assert!(parsed.has_signal_domain);
        // and not necessarily Resource/Scope unless specified
        assert!(!parsed.has_resource_domain);
        assert!(!parsed.has_scope_domain);
    }

    #[test]
    fn test_update_updates_existing_signal_attribute_only() {
        let input = build_logs_with_attrs(
            vec![KeyValue::new("secret", AnyValue::new_string("rv"))],
            vec![KeyValue::new("secret", AnyValue::new_string("sv"))],
            vec![
                KeyValue::new("secret", AnyValue::new_string("lv")),
                KeyValue::new("keep", AnyValue::new_string("unchanged")),
            ],
        );

        let cfg = json!({
            "actions": [
                {"action": "update", "key": "secret", "value": "[MASKED]"},
                {"action": "update", "key": "missing", "value": "must_not_insert"}
            ]
        });

        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-update-test");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                let res_attrs = &decoded.resource_logs[0]
                    .resource
                    .as_ref()
                    .unwrap()
                    .attributes;
                assert_eq!(
                    res_attrs
                        .iter()
                        .find(|kv| kv.key == "secret")
                        .and_then(|kv| kv.value.as_ref()),
                    Some(&AnyValue::new_string("rv"))
                );

                let scope_attrs = &decoded.resource_logs[0].scope_logs[0]
                    .scope
                    .as_ref()
                    .unwrap()
                    .attributes;
                assert_eq!(
                    scope_attrs
                        .iter()
                        .find(|kv| kv.key == "secret")
                        .and_then(|kv| kv.value.as_ref()),
                    Some(&AnyValue::new_string("sv"))
                );

                let log_attrs = &decoded.resource_logs[0].scope_logs[0].log_records[0].attributes;
                assert_eq!(
                    log_attrs
                        .iter()
                        .find(|kv| kv.key == "secret")
                        .and_then(|kv| kv.value.as_ref()),
                    Some(&AnyValue::new_string("[MASKED]"))
                );
                assert!(!log_attrs.iter().any(|kv| kv.key == "must_not_insert"));
                assert!(
                    log_attrs.iter().any(|kv| kv.key == "keep"
                        && kv.value == Some(AnyValue::new_string("unchanged")))
                );
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_config_rejects_unsupported_hash_algorithm() {
        let cfg = json!({
            "actions": [
                {"action": "hash", "key": "secret", "algorithm": "sha512"}
            ]
        });
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        assert!(AttributesProcessor::from_config(pipeline_ctx, &cfg).is_err());
    }

    #[test]
    fn test_hash_action_debug_redacts_salt() {
        let action: Action = serde_json::from_value(json!({
            "action": "hash",
            "key": "secret",
            "algorithm": "sha256",
            "salt": "pepper"
        }))
        .expect("parse action");

        let debug = format!("{action:?}");
        assert!(!debug.contains("pepper"));
        assert!(debug.contains("***"));
    }

    #[test]
    fn test_hash_updates_existing_scalar_signal_attributes_only() {
        let input = build_logs_with_attrs(
            vec![KeyValue::new(
                "str_attr",
                AnyValue::new_string("resource-value"),
            )],
            vec![],
            vec![
                KeyValue::new("str_attr", AnyValue::new_string("alice@example.com")),
                KeyValue::new("bytes_attr", AnyValue::new_bytes(b"abc")),
                KeyValue::new("int_attr", AnyValue::new_int(514)),
                KeyValue::new("double_attr", AnyValue::new_double(3.5)),
                KeyValue::new("bool_attr", AnyValue::new_bool(true)),
                KeyValue::new(
                    "map_attr",
                    AnyValue::new_kvlist(vec![KeyValue::new("nested", AnyValue::new_bool(true))]),
                ),
                KeyValue::new(
                    "array_attr",
                    AnyValue::new_array(vec![AnyValue::new_string("one")]),
                ),
                KeyValue::new("keep", AnyValue::new_string("unchanged")),
            ],
        );

        let cfg = json!({
            "actions": [
                {"action": "hash", "key": "str_attr", "algorithm": "sha256", "salt": "pepper"},
                {"action": "hash", "key": "bytes_attr", "algorithm": "sha256", "salt": "pepper"},
                {"action": "hash", "key": "int_attr", "algorithm": "sha256", "salt": "pepper"},
                {"action": "hash", "key": "double_attr", "algorithm": "sha256", "salt": "pepper"},
                {"action": "hash", "key": "bool_attr", "algorithm": "sha256", "salt": "pepper"},
                {"action": "hash", "key": "map_attr", "algorithm": "sha256", "salt": "pepper"},
                {"action": "hash", "key": "array_attr", "algorithm": "sha256", "salt": "pepper"},
                {"action": "hash", "key": "missing", "algorithm": "sha256", "salt": "pepper"}
            ]
        });

        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-hash-test");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                let res_attrs = &decoded.resource_logs[0]
                    .resource
                    .as_ref()
                    .unwrap()
                    .attributes;
                assert_eq!(
                    res_attrs
                        .iter()
                        .find(|kv| kv.key == "str_attr")
                        .and_then(|kv| kv.value.as_ref()),
                    Some(&AnyValue::new_string("resource-value"))
                );

                let log_attrs = &decoded.resource_logs[0].scope_logs[0].log_records[0].attributes;
                for (key, expected) in [
                    (
                        "str_attr",
                        "8b8d9adc4875c0dca816e3e17b7ac87b45e40945b731fa02e3b42bf101589e21",
                    ),
                    (
                        "bytes_attr",
                        "fadf7b97406e1eaa259a82e26e6839e564c37c256876e060e17838c86b7275ef",
                    ),
                    (
                        "int_attr",
                        "13ddda943275484b13d00c410ab1ee38dafb4b468904979f561aa7a5c8d11699",
                    ),
                    (
                        "double_attr",
                        "3b25069b0582c48a0c401bb1f4fb6250de982cad1335473df46ca790ce41535e",
                    ),
                    (
                        "bool_attr",
                        "1c57981a8c749477991aa9772cd04531bb532f5c4965a69c498f044453a2d57a",
                    ),
                ] {
                    assert_eq!(
                        log_attrs
                            .iter()
                            .find(|kv| kv.key == key)
                            .and_then(|kv| kv.value.as_ref()),
                        Some(&AnyValue::new_string(expected))
                    );
                }
                assert!(!log_attrs.iter().any(|kv| kv.key == "missing"));
                assert!(
                    log_attrs.iter().any(|kv| kv.key == "keep"
                        && kv.value == Some(AnyValue::new_string("unchanged")))
                );
                assert!(log_attrs.iter().any(|kv| kv.key == "map_attr"
                    && kv.value
                        == Some(AnyValue::new_kvlist(vec![KeyValue::new(
                            "nested",
                            AnyValue::new_bool(true)
                        )]))));
                assert!(log_attrs.iter().any(|kv| kv.key == "array_attr"
                    && kv.value == Some(AnyValue::new_array(vec![AnyValue::new_string("one")]))));
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_rename_applies_to_signal_only_by_default() {
        // Prepare input with same key present in resource, scope, and log attrs
        let input = build_logs_with_attrs(
            vec![KeyValue::new("a", AnyValue::new_string("rv"))],
            vec![KeyValue::new("a", AnyValue::new_string("sv"))],
            vec![
                KeyValue::new("a", AnyValue::new_string("lv")),
                KeyValue::new("b", AnyValue::new_string("keep")),
            ],
        );

        let cfg = json!({
            "actions": [
                {"action": "rename", "source_key": "a", "destination_key": "b"}
            ]
        });

        // Create a proper pipeline context for the test
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        // Set up processor test runtime and run one message
        let node = test_node("attributes-processor-test");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                // capture output
                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                // Convert output to OTLP bytes for easy assertions
                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                // Resource should still have key "a"
                let res_attrs = &decoded.resource_logs[0]
                    .resource
                    .as_ref()
                    .unwrap()
                    .attributes;
                assert!(res_attrs.iter().any(|kv| kv.key == "a"));
                assert!(!res_attrs.iter().any(|kv| kv.key == "b"));

                // Scope should still have key "a"
                let scope_attrs = &decoded.resource_logs[0].scope_logs[0]
                    .scope
                    .as_ref()
                    .unwrap()
                    .attributes;
                assert!(scope_attrs.iter().any(|kv| kv.key == "a"));
                assert!(!scope_attrs.iter().any(|kv| kv.key == "b"));

                // Log attrs should have renamed to "b"
                let log_attrs = &decoded.resource_logs[0].scope_logs[0].log_records[0].attributes;
                assert!(log_attrs.iter().any(|kv| kv.key == "b"));
                assert!(!log_attrs.iter().any(|kv| kv.key == "a"));
            })
            .validate(|_| async move {});
    }
    #[test]
    fn test_rename_removes_duplicate_keys() {
        // Prepare input with key "a" and "b"
        let input = build_logs_with_attrs(
            vec![],
            vec![],
            vec![
                KeyValue::new("a", AnyValue::new_string("value_a")),
                KeyValue::new("b", AnyValue::new_string("value_b")),
            ],
        );

        let cfg = json!({
            "actions": [
                {"action": "rename", "source_key": "a", "destination_key": "b"}
            ]
        });

        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-test-dup");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                let log_attrs = &decoded.resource_logs[0].scope_logs[0].log_records[0].attributes;

                // Expect no "a" and exactly one "b"
                assert!(!log_attrs.iter().any(|kv| kv.key == "a"));
                let b_count = log_attrs.iter().filter(|kv| kv.key == "b").count();
                assert_eq!(
                    b_count, 1,
                    "There should be exactly one key 'b' (no duplicates)"
                );
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_delete_applies_to_signal_only_by_default() {
        // Prepare input with same key present in resource, scope, and log attrs
        let input = build_logs_with_attrs(
            vec![KeyValue::new("a", AnyValue::new_string("rv"))],
            vec![KeyValue::new("a", AnyValue::new_string("sv"))],
            vec![
                KeyValue::new("a", AnyValue::new_string("lv")),
                KeyValue::new("b", AnyValue::new_string("keep")),
            ],
        );

        let cfg = json!({
            "actions": [
                {"action": "delete", "key": "a"}
            ]
        });

        // Create a proper pipeline context for the test
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-delete-test");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes = first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                // Resource should still have key "a"
                let res_attrs = &decoded.resource_logs[0]
                    .resource
                    .as_ref()
                    .unwrap()
                    .attributes;
                assert!(res_attrs.iter().any(|kv| kv.key == "a"));

                // Scope should still have key "a"
                let scope_attrs = &decoded.resource_logs[0].scope_logs[0]
                    .scope
                    .as_ref()
                    .unwrap()
                    .attributes;
                assert!(scope_attrs.iter().any(|kv| kv.key == "a"));
                // Log attrs should have deleted "a" but still contain other keys
                let log_attrs = &decoded.resource_logs[0].scope_logs[0].log_records[0].attributes;
                assert!(!log_attrs.iter().any(|kv| kv.key == "a"));
                assert!(log_attrs.iter().any(|kv| {
                    if kv.key != "b" { return false; }
                    match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
                        Some(otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::any_value::Value::StringValue(s)) => s == "keep",
                        _ => false,
                    }
                }));
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_insert_scoped_to_resource_only_logs() {
        // Resource has 'a', scope has 'a', log has 'a' and another key to keep batch non-empty
        let input = build_logs_with_attrs(
            vec![
                KeyValue::new("a", AnyValue::new_string("rv")),
                KeyValue::new("r", AnyValue::new_string("keep")),
            ],
            vec![KeyValue::new("a", AnyValue::new_string("sv"))],
            vec![
                KeyValue::new("a", AnyValue::new_string("lv")),
                KeyValue::new("b", AnyValue::new_string("keep")),
            ],
        );

        let cfg = json!({
            "actions": [
                {"action": "insert", "key": "c", "value": "val"},
            ],
            "apply_to": ["resource"]
        });

        // Create a proper pipeline context for the test
        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-insert-resource");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                let res_attrs = &decoded.resource_logs[0]
                    .resource
                    .as_ref()
                    .unwrap()
                    .attributes;

                assert!(
                    res_attrs
                        .iter()
                        .any(|kv| kv.key == "c" && kv.value == Some(AnyValue::new_string("val")))
                );
                assert!(res_attrs.iter().any(|kv| kv.key == "r"));

                // Scope 'c' should not be inserted; 'a' should remain
                let scope_attrs = &decoded.resource_logs[0].scope_logs[0]
                    .scope
                    .as_ref()
                    .unwrap()
                    .attributes;
                assert!(!scope_attrs.iter().any(|kv| kv.key == "c"));
                assert!(scope_attrs.iter().any(|kv| kv.key == "a"));

                // Log 'c' should not be inserted; 'b' should remain
                let log_attrs = &decoded.resource_logs[0].scope_logs[0].log_records[0].attributes;
                assert!(!log_attrs.iter().any(|kv| kv.key == "c"));
                assert!(log_attrs.iter().any(|kv| kv.key == "b"));
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_insert_where_needs_nulls_filled_in_id_column() {
        // in this case, the second log record will have a null in the ID column because
        // there's no attributes associated with it. So we'll need to fill in this null
        // so when we add the new attribute, the parent_id column in the attributes table
        // will have something to point at
        let input = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![
                        LogRecord::build()
                            .attributes(vec![KeyValue::new("a", AnyValue::new_string("b"))])
                            .finish(),
                        LogRecord::build().finish(),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let cfg = json!({
            "actions": [
                {"action": "insert", "key": "b", "value": "val"},
            ],
            "apply_to": ["signal"]
        });

        // Create a proper pipeline context for the test
        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-insert-resource");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);
        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                let log_0 = &decoded.resource_logs[0].scope_logs[0].log_records[0];
                assert_eq!(
                    log_0.attributes,
                    vec![
                        KeyValue::new("a", AnyValue::new_string("b")),
                        KeyValue::new("b", AnyValue::new_string("val"))
                    ]
                );

                let log_1 = &decoded.resource_logs[0].scope_logs[0].log_records[1];
                assert_eq!(
                    log_1.attributes,
                    vec![KeyValue::new("b", AnyValue::new_string("val"))]
                );
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_insert_where_no_existing_attrs() {
        let input = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![
                        LogRecord::build().finish(),
                        LogRecord::build().finish(),
                        LogRecord::build().finish(),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let cfg = json!({
            "actions": [
                {"action": "insert", "key": "b", "value": "val"},
            ],
            "apply_to": ["signal"]
        });

        // Create a proper pipeline context for the test
        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-insert-resource");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);
        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                let log_0 = &decoded.resource_logs[0].scope_logs[0].log_records[0];
                assert_eq!(
                    log_0.attributes,
                    vec![KeyValue::new("b", AnyValue::new_string("val"))]
                );

                let log_1 = &decoded.resource_logs[0].scope_logs[0].log_records[1];
                assert_eq!(
                    log_1.attributes,
                    vec![KeyValue::new("b", AnyValue::new_string("val"))]
                );

                let log_2 = &decoded.resource_logs[0].scope_logs[0].log_records[2];
                assert_eq!(
                    log_2.attributes,
                    vec![KeyValue::new("b", AnyValue::new_string("val"))]
                );
            })
            .validate(|_| async move {});
    }

    /// Scenario: Signal-domain insert runs on Sum data points with u32 parent IDs where one point lacks attributes.
    /// Guarantees: Both data points receive the inserted attribute while Metric.metadata remains empty.
    #[test]
    fn test_insert_attrs_with_u32_parent_ids() {
        let input = MetricsData {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![
                        Metric::build()
                            .data_sum(Sum::new(
                                0,
                                true,
                                vec![
                                    // The relationship between number datapoints and their
                                    // attributes involves a u32 ID for id/parent_id columns
                                    NumberDataPoint::build()
                                        .value_int(1)
                                        .attributes(vec![KeyValue::new(
                                            "existing",
                                            AnyValue::new_int(514),
                                        )])
                                        .finish(),
                                    NumberDataPoint::build().value_int(2).finish(),
                                ],
                            ))
                            .finish(),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let cfg = json!({
            "actions": [
                {"action": "insert", "key": "b", "value": "val"},
            ],
            "apply_to": ["signal"]
        });

        // Create a proper pipeline context for the test
        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-insert-resource");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);
        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportMetricsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();
                assert!(
                    first
                        .otap_ref()
                        .expect("expected native OTAP output")
                        .get(ArrowPayloadType::MetricAttrs)
                        .is_none(),
                    "signal domain must not materialize a MetricAttrs batch"
                );

                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportMetricsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = MetricsData::decode(bytes.as_ref()).expect("decode");

                let metric_0 = &decoded.resource_metrics[0].scope_metrics[0].metrics[0];
                assert!(
                    metric_0.metadata.is_empty(),
                    "signal domain must not insert attributes into Metric.metadata"
                );
                let Data::Sum(sum) = metric_0.data.as_ref().unwrap() else {
                    panic!("invalid data {:?}", metric_0.data)
                };
                assert_eq!(
                    sum.data_points,
                    vec![
                        NumberDataPoint::build()
                            .value_int(1)
                            .attributes(vec![
                                KeyValue::new("existing", AnyValue::new_int(514)),
                                KeyValue::new("b", AnyValue::new_string("val"))
                            ])
                            .finish(),
                        NumberDataPoint::build()
                            .value_int(2)
                            .attributes(vec![KeyValue::new("b", AnyValue::new_string("val"))])
                            .finish(),
                    ]
                );
            })
            .validate(|_| async move {});
    }

    /// Scenario: Signal-domain upsert runs on metrics carrying Metric.metadata, data points, and exemplars.
    /// Guarantees: Metric.metadata and Exemplar.filtered_attributes stay untouched while data point attributes are transformed across all metric types.
    #[test]
    fn test_metrics_signal_domain_excludes_metric_metadata_and_includes_exp_histogram() {
        let sum_exemplar_attrs = vec![
            KeyValue::new("trace_tag", AnyValue::new_string("keep")),
            KeyValue::new("prometheus.type", AnyValue::new_string("exemplar_orig")),
        ];
        let hist_exemplar_attrs = vec![KeyValue::new("bucket_tag", AnyValue::new_string("keep"))];
        let exp_hist_exemplar_attrs = vec![
            KeyValue::new("exemplar_key", AnyValue::new_string("orig")),
            KeyValue::new("prometheus.type", AnyValue::new_string("exp_exemplar")),
        ];

        let input = MetricsData {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![
                        Metric {
                            name: "http_requests_total".into(),
                            metadata: vec![KeyValue::new(
                                "prometheus.type",
                                AnyValue::new_string("counter"),
                            )],
                            data: Some(Data::Sum(Sum::new(
                                2,
                                true,
                                vec![NumberDataPoint {
                                    value: Some(
                                        otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::number_data_point::Value::AsInt(10),
                                    ),
                                    exemplars: vec![Exemplar {
                                        filtered_attributes: sum_exemplar_attrs.clone(),
                                        value: Some(ExemplarValue::AsInt(1)),
                                        ..Default::default()
                                    }],
                                    ..Default::default()
                                }],
                            ))),
                            ..Default::default()
                        },
                        Metric {
                            name: "cpu_usage_ratio".into(),
                            metadata: vec![KeyValue::new(
                                "prometheus.type",
                                AnyValue::new_string("gauge"),
                            )],
                            data: Some(Data::Gauge(Gauge {
                                data_points: vec![NumberDataPoint {
                                    value: Some(
                                        otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::number_data_point::Value::AsDouble(0.5),
                                    ),
                                    exemplars: vec![Exemplar {
                                        value: Some(ExemplarValue::AsDouble(0.5)),
                                        ..Default::default()
                                    }],
                                    ..Default::default()
                                }],
                            })),
                            ..Default::default()
                        },
                        Metric {
                            name: "request_size_bytes".into(),
                            metadata: vec![KeyValue::new(
                                "prometheus.type",
                                AnyValue::new_string("histogram"),
                            )],
                            data: Some(Data::Histogram(Histogram {
                                aggregation_temporality: 2,
                                data_points: vec![HistogramDataPoint {
                                    count: 2,
                                    attributes: vec![KeyValue::new(
                                        "route",
                                        AnyValue::new_string("/api"),
                                    )],
                                    exemplars: vec![Exemplar {
                                        filtered_attributes: hist_exemplar_attrs.clone(),
                                        value: Some(ExemplarValue::AsDouble(128.0)),
                                        ..Default::default()
                                    }],
                                    ..Default::default()
                                }],
                            })),
                            ..Default::default()
                        },
                        Metric {
                            name: "http_request_duration_seconds".into(),
                            metadata: vec![KeyValue::new(
                                "prometheus.type",
                                AnyValue::new_string("histogram"),
                            )],
                            data: Some(Data::ExponentialHistogram(ExponentialHistogram {
                                aggregation_temporality: 2,
                                data_points: vec![
                                    ExponentialHistogramDataPoint {
                                        count: 1,
                                        scale: 3,
                                        positive: Some(Buckets {
                                            offset: -25,
                                            bucket_counts: vec![1],
                                        }),
                                        attributes: vec![
                                            KeyValue::new(
                                                "keep",
                                                AnyValue::new_string("existing"),
                                            ),
                                            KeyValue::new(
                                                "prometheus.type",
                                                AnyValue::new_string("old_dp"),
                                            ),
                                        ],
                                        exemplars: vec![Exemplar {
                                            filtered_attributes: exp_hist_exemplar_attrs.clone(),
                                            value: Some(ExemplarValue::AsDouble(0.12)),
                                            ..Default::default()
                                        }],
                                        ..Default::default()
                                    },
                                    ExponentialHistogramDataPoint {
                                        count: 4,
                                        scale: 3,
                                        positive: Some(Buckets {
                                            offset: -17,
                                            bucket_counts: vec![4],
                                        }),
                                        exemplars: vec![Exemplar {
                                            value: Some(ExemplarValue::AsDouble(0.25)),
                                            ..Default::default()
                                        }],
                                        ..Default::default()
                                    },
                                ],
                            })),
                            ..Default::default()
                        },
                        Metric {
                            name: "rpc_latency_summary".into(),
                            metadata: vec![KeyValue::new(
                                "prometheus.type",
                                AnyValue::new_string("summary"),
                            )],
                            data: Some(Data::Summary(Summary {
                                data_points: vec![SummaryDataPoint {
                                    count: 3,
                                    ..Default::default()
                                }],
                            })),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let cfg = json!({
            "actions": [
                {"action": "upsert", "key": "env", "value": "prod"},
                {"action": "upsert", "key": "prometheus.type", "value": "overwritten"},
            ],
            "apply_to": ["signal"]
        });

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-metrics-signal-domain");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);
        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportMetricsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportMetricsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = MetricsData::decode(bytes.as_ref()).expect("decode");
                let metrics = &decoded.resource_metrics[0].scope_metrics[0].metrics;
                assert_eq!(metrics.len(), 5);

                let sort_kvs = |mut kvs: Vec<KeyValue>| {
                    kvs.sort_by(|a, b| a.key.cmp(&b.key));
                    kvs
                };

                // Metric.metadata must remain untouched across all metric types.
                let expected_meta = ["counter", "gauge", "histogram", "histogram", "summary"];
                for (metric, expected_type) in metrics.iter().zip(expected_meta) {
                    assert_eq!(
                        metric.metadata,
                        vec![KeyValue::new(
                            "prometheus.type",
                            AnyValue::new_string(expected_type)
                        )]
                    );
                }

                let expected_upserted = vec![
                    KeyValue::new("env", AnyValue::new_string("prod")),
                    KeyValue::new("prometheus.type", AnyValue::new_string("overwritten")),
                ];

                // Sum: data point receives attributes, exemplar filtered_attributes stay untouched.
                let Data::Sum(sum) = metrics[0].data.as_ref().unwrap() else {
                    panic!("expected Sum data, got {:?}", metrics[0].data);
                };
                assert_eq!(
                    sort_kvs(sum.data_points[0].attributes.clone()),
                    expected_upserted
                );
                assert_eq!(
                    sort_kvs(sum.data_points[0].exemplars[0].filtered_attributes.clone()),
                    sort_kvs(sum_exemplar_attrs)
                );

                // Gauge: data point receives attributes, empty exemplar stays empty.
                let Data::Gauge(gauge) = metrics[1].data.as_ref().unwrap() else {
                    panic!("expected Gauge data, got {:?}", metrics[1].data);
                };
                assert_eq!(
                    sort_kvs(gauge.data_points[0].attributes.clone()),
                    expected_upserted
                );
                assert!(
                    gauge.data_points[0].exemplars[0]
                        .filtered_attributes
                        .is_empty()
                );

                // Histogram: existing data point attr preserved alongside upserts, exemplar untouched.
                let Data::Histogram(hist) = metrics[2].data.as_ref().unwrap() else {
                    panic!("expected Histogram data, got {:?}", metrics[2].data);
                };
                assert_eq!(
                    sort_kvs(hist.data_points[0].attributes.clone()),
                    vec![
                        KeyValue::new("env", AnyValue::new_string("prod")),
                        KeyValue::new("prometheus.type", AnyValue::new_string("overwritten")),
                        KeyValue::new("route", AnyValue::new_string("/api")),
                    ]
                );
                assert_eq!(
                    hist.data_points[0].exemplars[0].filtered_attributes,
                    hist_exemplar_attrs
                );

                // ExponentialHistogram: both existing-attrs dp 0 and empty-attrs dp 1 transform
                // with aligned u32 parent IDs, and both exemplars remain untouched.
                let Data::ExponentialHistogram(exp_hist) = metrics[3].data.as_ref().unwrap() else {
                    panic!(
                        "expected ExponentialHistogram data, got {:?}",
                        metrics[3].data
                    );
                };
                assert_eq!(exp_hist.data_points.len(), 2);
                assert_eq!(
                    sort_kvs(exp_hist.data_points[0].attributes.clone()),
                    vec![
                        KeyValue::new("env", AnyValue::new_string("prod")),
                        KeyValue::new("keep", AnyValue::new_string("existing")),
                        KeyValue::new("prometheus.type", AnyValue::new_string("overwritten")),
                    ]
                );
                assert_eq!(
                    sort_kvs(
                        exp_hist.data_points[0].exemplars[0]
                            .filtered_attributes
                            .clone()
                    ),
                    sort_kvs(exp_hist_exemplar_attrs)
                );
                assert_eq!(
                    sort_kvs(exp_hist.data_points[1].attributes.clone()),
                    expected_upserted
                );
                assert!(
                    exp_hist.data_points[1].exemplars[0]
                        .filtered_attributes
                        .is_empty()
                );

                // Summary: data point receives signal attributes.
                let Data::Summary(summary) = metrics[4].data.as_ref().unwrap() else {
                    panic!("expected Summary data, got {:?}", metrics[4].data);
                };
                assert_eq!(
                    sort_kvs(summary.data_points[0].attributes.clone()),
                    expected_upserted
                );
            })
            .validate(|_| async move {});
    }

    /// Scenario: Signal-domain delete, rename, update, and hash run on Sum and ExponentialHistogram metrics sharing keys across Metric.metadata, data points, and exemplars.
    /// Guarantees: Non-creating actions transform data point attributes while preserving Metric.metadata and Exemplar.filtered_attributes verbatim.
    #[test]
    fn test_metrics_signal_domain_non_creating_actions_preserve_metadata_and_exemplars() {
        let shared_attrs = vec![
            KeyValue::new("drop_me", AnyValue::new_string("remove")),
            KeyValue::new("old_key", AnyValue::new_string("moved")),
            KeyValue::new("upd_key", AnyValue::new_string("before")),
            KeyValue::new("hash_key", AnyValue::new_string("alice@example.com")),
        ];

        let input = MetricsData {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![
                        Metric {
                            name: "http_requests_total".into(),
                            metadata: shared_attrs.clone(),
                            data: Some(Data::Sum(Sum::new(
                                2,
                                true,
                                vec![NumberDataPoint {
                                    attributes: shared_attrs.clone(),
                                    value: Some(
                                        otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::number_data_point::Value::AsInt(5),
                                    ),
                                    exemplars: vec![Exemplar {
                                        filtered_attributes: shared_attrs.clone(),
                                        value: Some(ExemplarValue::AsInt(5)),
                                        ..Default::default()
                                    }],
                                    ..Default::default()
                                }],
                            ))),
                            ..Default::default()
                        },
                        Metric {
                            name: "http_request_duration_seconds".into(),
                            metadata: shared_attrs.clone(),
                            data: Some(Data::ExponentialHistogram(ExponentialHistogram {
                                aggregation_temporality: 2,
                                data_points: vec![ExponentialHistogramDataPoint {
                                    count: 1,
                                    scale: 3,
                                    positive: Some(Buckets {
                                        offset: -19,
                                        bucket_counts: vec![1],
                                    }),
                                    attributes: shared_attrs.clone(),
                                    exemplars: vec![Exemplar {
                                        filtered_attributes: shared_attrs.clone(),
                                        value: Some(ExemplarValue::AsDouble(0.2)),
                                        ..Default::default()
                                    }],
                                    ..Default::default()
                                }],
                            })),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let cfg = json!({
            "actions": [
                {"action": "delete", "key": "drop_me"},
                {"action": "rename", "source_key": "old_key", "destination_key": "new_key"},
                {"action": "update", "key": "upd_key", "value": "after"},
                {"action": "hash", "key": "hash_key", "algorithm": "sha256", "salt": "pepper"},
            ],
            "apply_to": ["signal"]
        });

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-metrics-non-creating-actions");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);
        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportMetricsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportMetricsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = MetricsData::decode(bytes.as_ref()).expect("decode");
                let metrics = &decoded.resource_metrics[0].scope_metrics[0].metrics;
                assert_eq!(metrics.len(), 2);

                let sort_kvs = |mut kvs: Vec<KeyValue>| {
                    kvs.sort_by(|a, b| a.key.cmp(&b.key));
                    kvs
                };
                let expected_preserved = sort_kvs(shared_attrs);
                let expected_transformed = vec![
                    KeyValue::new(
                        "hash_key",
                        AnyValue::new_string(
                            "8b8d9adc4875c0dca816e3e17b7ac87b45e40945b731fa02e3b42bf101589e21",
                        ),
                    ),
                    KeyValue::new("new_key", AnyValue::new_string("moved")),
                    KeyValue::new("upd_key", AnyValue::new_string("after")),
                ];

                for metric in metrics {
                    assert_eq!(sort_kvs(metric.metadata.clone()), expected_preserved);
                }

                let Data::Sum(sum) = metrics[0].data.as_ref().unwrap() else {
                    panic!("expected Sum data, got {:?}", metrics[0].data);
                };
                assert_eq!(
                    sort_kvs(sum.data_points[0].attributes.clone()),
                    expected_transformed
                );
                assert_eq!(
                    sort_kvs(sum.data_points[0].exemplars[0].filtered_attributes.clone()),
                    expected_preserved
                );

                let Data::ExponentialHistogram(exp_hist) = metrics[1].data.as_ref().unwrap() else {
                    panic!(
                        "expected ExponentialHistogram data, got {:?}",
                        metrics[1].data
                    );
                };
                assert_eq!(
                    sort_kvs(exp_hist.data_points[0].attributes.clone()),
                    expected_transformed
                );
                assert_eq!(
                    sort_kvs(
                        exp_hist.data_points[0].exemplars[0]
                            .filtered_attributes
                            .clone()
                    ),
                    expected_preserved
                );
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_insert_attrs_with_u32_parent_ids_no_existing_attrs() {
        let input = MetricsData {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![
                        Metric::build()
                            .data_sum(Sum::new(
                                0,
                                true,
                                vec![
                                    NumberDataPoint::build().value_int(1).finish(),
                                    NumberDataPoint::build().value_int(2).finish(),
                                ],
                            ))
                            .finish(),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let cfg = json!({
            "actions": [
                {"action": "insert", "key": "b", "value": "val"},
            ],
            "apply_to": ["signal"]
        });

        // Create a proper pipeline context for the test
        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-insert-resource");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);
        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportMetricsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportMetricsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = MetricsData::decode(bytes.as_ref()).expect("decode");

                let metric_0 = &decoded.resource_metrics[0].scope_metrics[0].metrics[0];
                let Data::Sum(sum) = metric_0.data.as_ref().unwrap() else {
                    panic!("invalid data {:?}", metric_0.data)
                };
                assert_eq!(
                    sum.data_points,
                    vec![
                        NumberDataPoint::build()
                            .value_int(1)
                            .attributes(vec![KeyValue::new("b", AnyValue::new_string("val"))])
                            .finish(),
                        NumberDataPoint::build()
                            .value_int(2)
                            .attributes(vec![KeyValue::new("b", AnyValue::new_string("val"))])
                            .finish(),
                    ]
                );
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_insert_int_value_via_config() {
        // Test inserting an integer value via JSON configuration
        let input = build_logs_with_attrs(
            vec![],
            vec![],
            vec![KeyValue::new("existing", AnyValue::new_string("val"))],
        );

        let cfg = json!({
            "actions": [
                {"action": "insert", "key": "count", "value": 42},
            ],
            "apply_to": ["signal"]
        });

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-insert-int");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                let log_attrs = &decoded.resource_logs[0].scope_logs[0].log_records[0].attributes;

                // Verify the int value was inserted correctly
                assert!(log_attrs.iter().any(|kv| kv.key == "count"));
                let count_kv = log_attrs.iter().find(|kv| kv.key == "count").unwrap();
                let inner_val = count_kv.value.as_ref().unwrap().value.as_ref().unwrap();
                match inner_val {
                    otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::any_value::Value::IntValue(
                        i,
                    ) => {
                        assert_eq!(*i, 42);
                    }
                    _ => panic!("expected IntValue, got {:?}", inner_val),
                }
                assert!(log_attrs.iter().any(|kv| kv.key == "existing"));
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_insert_double_value_via_config() {
        // Test inserting a double value via JSON configuration
        let input = build_logs_with_attrs(
            vec![],
            vec![],
            vec![KeyValue::new("existing", AnyValue::new_string("val"))],
        );

        let cfg = json!({
            "actions": [
                {"action": "insert", "key": "ratio", "value": 1.2345},
            ],
            "apply_to": ["signal"]
        });

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-insert-double");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes = first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                let log_attrs = &decoded.resource_logs[0].scope_logs[0].log_records[0].attributes;

                // Verify the double value was inserted correctly
                assert!(log_attrs.iter().any(|kv| kv.key == "ratio"));
                let ratio_kv = log_attrs.iter().find(|kv| kv.key == "ratio").unwrap();
                let inner_val = ratio_kv.value.as_ref().unwrap().value.as_ref().unwrap();
                match inner_val {
                    otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::any_value::Value::DoubleValue(d) => {
                        assert!((d - 1.2345).abs() < f64::EPSILON);
                    }
                    _ => panic!("expected DoubleValue, got {:?}", inner_val),
                }
                assert!(log_attrs.iter().any(|kv| kv.key == "existing"));
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_insert_bool_value_via_config() {
        // Test inserting a boolean value via JSON configuration
        let input = build_logs_with_attrs(
            vec![],
            vec![],
            vec![KeyValue::new("existing", AnyValue::new_string("val"))],
        );

        let cfg = json!({
            "actions": [
                {"action": "insert", "key": "enabled", "value": true},
            ],
            "apply_to": ["signal"]
        });

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-insert-bool");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes = first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                let log_attrs = &decoded.resource_logs[0].scope_logs[0].log_records[0].attributes;

                // Verify the bool value was inserted correctly
                assert!(log_attrs.iter().any(|kv| kv.key == "enabled"));
                let enabled_kv = log_attrs.iter().find(|kv| kv.key == "enabled").unwrap();
                let inner_val = enabled_kv.value.as_ref().unwrap().value.as_ref().unwrap();
                match inner_val {
                    otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::any_value::Value::BoolValue(b) => {
                        assert!(*b);
                    }
                    _ => panic!("expected BoolValue, got {:?}", inner_val),
                }
                assert!(log_attrs.iter().any(|kv| kv.key == "existing"));
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_insert_does_not_overwrite_existing() {
        // Verify that insert action does NOT overwrite existing key (per OTel spec)
        let input = build_logs_with_attrs(
            vec![],
            vec![],
            vec![KeyValue::new(
                "target_key",
                AnyValue::new_string("original_value"),
            )],
        );

        let cfg = json!({
            "actions": [
                {"action": "insert", "key": "target_key", "value": "new_value"},
            ],
            "apply_to": ["signal"]
        });

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-insert-no-overwrite");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                let log_attrs = &decoded.resource_logs[0].scope_logs[0].log_records[0].attributes;

                // Should have exactly one target_key with original value
                let matching_attrs: Vec<_> = log_attrs
                    .iter()
                    .filter(|kv| kv.key == "target_key")
                    .collect();
                assert_eq!(matching_attrs.len(), 1);

                // Value should be original, not overwritten
                let value = matching_attrs[0]
                    .value
                    .as_ref()
                    .expect("value")
                    .value
                    .as_ref()
                    .expect("inner value");
                match value {
                    otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::any_value::Value::StringValue(
                        s,
                    ) => {
                        assert_eq!(s, "original_value");
                    }
                    _ => panic!("expected string value"),
                }
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_insert_multiple_keys_mixed_existing() {
        // Test inserting multiple keys where some exist and some don't
        let input = build_logs_with_attrs(
            vec![],
            vec![],
            vec![
                KeyValue::new("existing_a", AnyValue::new_string("val_a")),
                KeyValue::new("existing_b", AnyValue::new_string("val_b")),
            ],
        );

        let cfg = json!({
            "actions": [
                {"action": "insert", "key": "existing_a", "value": "should_not_replace"},
                {"action": "insert", "key": "new_key", "value": "new_value"},
            ],
            "apply_to": ["signal"]
        });

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-insert-mixed");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                let log_attrs = &decoded.resource_logs[0].scope_logs[0].log_records[0].attributes;

                // Should have 3 keys: existing_a (unchanged), existing_b, new_key
                assert_eq!(log_attrs.len(), 3);
                assert!(log_attrs.iter().any(|kv| kv.key == "existing_a"));
                assert!(log_attrs.iter().any(|kv| kv.key == "existing_b"));
                assert!(
                    log_attrs.iter().any(|kv| kv.key == "new_key"
                        && kv.value == Some(AnyValue::new_string("new_value")))
                );
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_delete_scoped_to_resource_only_logs() {
        // Resource has 'a', scope has 'a', log has 'a' and another key to keep batch non-empty
        let input = build_logs_with_attrs(
            vec![
                KeyValue::new("a", AnyValue::new_string("rv")),
                KeyValue::new("r", AnyValue::new_string("keep")),
            ],
            vec![KeyValue::new("a", AnyValue::new_string("sv"))],
            vec![
                KeyValue::new("a", AnyValue::new_string("lv")),
                KeyValue::new("b", AnyValue::new_string("keep")),
            ],
        );

        let cfg = json!({
            "actions": [ {"action": "delete", "key": "a"} ],
            "apply_to": ["resource"]
        });

        // Create a proper pipeline context for the test
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-delete-resource");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();
                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                // Resource 'a' should be deleted
                let res_attrs = &decoded.resource_logs[0]
                    .resource
                    .as_ref()
                    .unwrap()
                    .attributes;
                assert!(!res_attrs.iter().any(|kv| kv.key == "a"));
                // Scope 'a' should remain
                let scope_attrs = &decoded.resource_logs[0].scope_logs[0]
                    .scope
                    .as_ref()
                    .unwrap()
                    .attributes;
                assert!(scope_attrs.iter().any(|kv| kv.key == "a"));
                // Log 'a' should remain
                let log_attrs = &decoded.resource_logs[0].scope_logs[0].log_records[0].attributes;
                assert!(log_attrs.iter().any(|kv| kv.key == "a"));
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_delete_scoped_to_scope_only_logs() {
        // Resource has 'a', scope has 'a' plus another key, log has 'a' and another key to keep batches non-empty
        let input = build_logs_with_attrs(
            vec![KeyValue::new("a", AnyValue::new_string("rv"))],
            vec![
                KeyValue::new("a", AnyValue::new_string("sv")),
                KeyValue::new("s", AnyValue::new_string("keep")),
            ],
            vec![
                KeyValue::new("a", AnyValue::new_string("lv")),
                KeyValue::new("b", AnyValue::new_string("keep")),
            ],
        );

        let cfg = json!({
            "actions": [ {"action": "delete", "key": "a"} ],
            "apply_to": ["scope"]
        });

        // Create a proper pipeline context for the test
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-delete-scope");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();
                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                // Resource 'a' should remain
                let res_attrs = &decoded.resource_logs[0]
                    .resource
                    .as_ref()
                    .unwrap()
                    .attributes;
                assert!(res_attrs.iter().any(|kv| kv.key == "a"));
                // Scope 'a' should be deleted
                let scope_attrs = &decoded.resource_logs[0].scope_logs[0]
                    .scope
                    .as_ref()
                    .unwrap()
                    .attributes;
                assert!(!scope_attrs.iter().any(|kv| kv.key == "a"));
                // Log 'a' should remain
                let log_attrs = &decoded.resource_logs[0].scope_logs[0].log_records[0].attributes;
                assert!(log_attrs.iter().any(|kv| kv.key == "a"));
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_delete_scoped_to_signal_and_resource() {
        // Resource has 'a' and 'r', scope has 'a' and 's', log has 'a' and 'b'
        // Deleting 'a' for [signal, resource] should remove it from resource and logs, keep in scope.
        let input = build_logs_with_attrs(
            vec![
                KeyValue::new("a", AnyValue::new_string("rv")),
                KeyValue::new("r", AnyValue::new_string("keep")),
            ],
            vec![
                KeyValue::new("a", AnyValue::new_string("sv")),
                KeyValue::new("s", AnyValue::new_string("keep")),
            ],
            vec![
                KeyValue::new("a", AnyValue::new_string("lv")),
                KeyValue::new("b", AnyValue::new_string("keep")),
            ],
        );

        let cfg = json!({
            "actions": [ {"action": "delete", "key": "a"} ],
            "apply_to": ["signal", "resource"]
        });

        // Create a proper pipeline context for the test
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-delete-signal-and-resource");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();
                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                // Resource 'a' should be deleted; 'r' should remain
                let res_attrs = &decoded.resource_logs[0]
                    .resource
                    .as_ref()
                    .unwrap()
                    .attributes;
                assert!(!res_attrs.iter().any(|kv| kv.key == "a"));
                assert!(res_attrs.iter().any(|kv| kv.key == "r"));

                // Scope 'a' should remain
                let scope_attrs = &decoded.resource_logs[0].scope_logs[0]
                    .scope
                    .as_ref()
                    .unwrap()
                    .attributes;
                assert!(scope_attrs.iter().any(|kv| kv.key == "a"));
                assert!(scope_attrs.iter().any(|kv| kv.key == "s"));

                // Log 'a' should be deleted; 'b' should remain
                let log_attrs = &decoded.resource_logs[0].scope_logs[0].log_records[0].attributes;
                assert!(!log_attrs.iter().any(|kv| kv.key == "a"));
                assert!(log_attrs.iter().any(|kv| kv.key == "b"));
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_delete_all_attributes() {
        let input = build_logs_with_attrs(
            vec![],
            vec![],
            vec![
                KeyValue::new("a", AnyValue::new_string("1")),
                KeyValue::new("b", AnyValue::new_string("1")),
            ],
        );

        let cfg = json!({
            "actions": [
                {"action": "delete", "key": "a"},
                {"action": "delete", "key": "b"},
            ]
        });

        // Create a proper pipeline context for the test
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-delete-resource");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otap_batch = first.otap_ref().expect("expected native OTAP output");

                assert!(
                    otap_batch.get(ArrowPayloadType::LogAttrs).is_none(),
                    "expected LogAttrs payload type to have been removed"
                );
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_upsert_new_key_via_config() {
        // Upsert should insert a new key if it doesn't exist
        let input = build_logs_with_attrs(
            vec![],
            vec![],
            vec![KeyValue::new("existing", AnyValue::new_string("val"))],
        );

        let cfg = json!({
            "actions": [
                {"action": "upsert", "key": "new_key", "value": "new_val"},
            ],
            "apply_to": ["signal"]
        });

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-upsert-new");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                let log_attrs = &decoded.resource_logs[0].scope_logs[0].log_records[0].attributes;

                // Should have both existing and new key
                assert_eq!(log_attrs.len(), 2);
                assert!(log_attrs.iter().any(|kv| kv.key == "existing"));
                assert!(
                    log_attrs.iter().any(|kv| kv.key == "new_key"
                        && kv.value == Some(AnyValue::new_string("new_val")))
                );
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_upsert_overwrites_existing_key() {
        // Upsert should overwrite an existing key's value (unlike insert which skips)
        let input = build_logs_with_attrs(
            vec![],
            vec![],
            vec![KeyValue::new(
                "target_key",
                AnyValue::new_string("original_value"),
            )],
        );

        let cfg = json!({
            "actions": [
                {"action": "upsert", "key": "target_key", "value": "updated_value"},
            ],
            "apply_to": ["signal"]
        });

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-upsert-overwrite");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                let log_attrs = &decoded.resource_logs[0].scope_logs[0].log_records[0].attributes;

                // Should have exactly one target_key with UPDATED value
                let matching_attrs: Vec<_> = log_attrs
                    .iter()
                    .filter(|kv| kv.key == "target_key")
                    .collect();
                assert_eq!(matching_attrs.len(), 1);

                // Value should be updated, NOT original
                let value = matching_attrs[0]
                    .value
                    .as_ref()
                    .expect("value")
                    .value
                    .as_ref()
                    .expect("inner value");
                match value {
                    otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::any_value::Value::StringValue(
                        s,
                    ) => {
                        assert_eq!(s, "updated_value");
                    }
                    _ => panic!("expected string value"),
                }
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_upsert_scoped_to_resource_only() {
        // Upsert scoped to resource should not affect scope or signal attributes
        let input = build_logs_with_attrs(
            vec![
                KeyValue::new("a", AnyValue::new_string("rv")),
                KeyValue::new("r", AnyValue::new_string("keep")),
            ],
            vec![KeyValue::new("a", AnyValue::new_string("sv"))],
            vec![
                KeyValue::new("a", AnyValue::new_string("lv")),
                KeyValue::new("b", AnyValue::new_string("keep")),
            ],
        );

        let cfg = json!({
            "actions": [
                {"action": "upsert", "key": "a", "value": "updated"},
            ],
            "apply_to": ["resource"]
        });

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let node = test_node("attributes-processor-upsert-resource-scoped");
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc =
            create_attributes_processor(pipeline_ctx, node, Arc::new(node_config), rt.config())
                .expect("create processor");
        let phase = rt.set_processor(proc);

        phase
            .run_test(|mut ctx| async move {
                let mut bytes = BytesMut::new();
                input.encode(&mut bytes).expect("encode");
                let bytes = bytes.freeze();
                let pdata_in =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes).into());
                ctx.process(Message::PData(pdata_in))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let first = out.into_iter().next().expect("one output").payload();

                let otlp_bytes: OtlpProtoBytes =
                    first.try_into_with_default().expect("convert to otlp");
                let bytes = match otlp_bytes {
                    OtlpProtoBytes::ExportLogsRequest(b) => b,
                    _ => panic!("unexpected otlp variant"),
                };
                let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");

                // Resource "a" should be updated to "updated"
                let res_attrs = &decoded.resource_logs[0]
                    .resource
                    .as_ref()
                    .unwrap()
                    .attributes;
                assert!(
                    res_attrs.iter().any(
                        |kv| kv.key == "a" && kv.value == Some(AnyValue::new_string("updated"))
                    )
                );

                // Scope "a" should still be "sv" (unchanged)
                let scope_attrs = &decoded.resource_logs[0].scope_logs[0]
                    .scope
                    .as_ref()
                    .unwrap()
                    .attributes;
                assert!(
                    scope_attrs
                        .iter()
                        .any(|kv| kv.key == "a" && kv.value == Some(AnyValue::new_string("sv")))
                );

                // Log "a" should still be "lv" (unchanged)
                let log_attrs = &decoded.resource_logs[0].scope_logs[0].log_records[0].attributes;
                assert!(
                    log_attrs
                        .iter()
                        .any(|kv| kv.key == "a" && kv.value == Some(AnyValue::new_string("lv")))
                );
            })
            .validate(|_| async move {});
    }
}

#[cfg(test)]
mod telemetry_tests {
    use super::*;
    use bytes::BytesMut;
    use otel_arrow_dfe_engine::config::ProcessorConfig;
    use otel_arrow_dfe_engine::context::ControllerContext;
    use otel_arrow_dfe_engine::control::NodeControlMsg;
    use otel_arrow_dfe_engine::message::Message;
    use otel_arrow_dfe_engine::testing::{node::test_node, processor::TestRuntime};
    use otel_arrow_dfe_otap::pdata::OtapPdata;
    use otel_arrow_dfe_pdata::OtlpProtoBytes;
    use prost::Message as _;
    use serde_json::json;

    /// Scenario: A processor with rename, delete, and upsert actions processes logs and collects telemetry.
    /// Guarantees: The component records correct entries per action and domain in processor.attributes.modified, and transform success in processor.attributes.
    #[test]
    fn test_metrics_collect_telemetry_reports_counters() {
        use std::sync::Arc;

        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let telemetry_registry = rt.metrics_registry();
        let metrics_reporter = rt.metrics_reporter();

        // 2) Pipeline context sharing the same registry handle
        let controller = ControllerContext::new(rt.metrics_registry().clone());
        let pipeline_ctx = controller.pipeline_context_with("grp".into(), "pipe".into(), 0, 1, 0);

        // 3) Build processor with rename+delete+upsert (applies to signal domain by default)
        let cfg = json!({
            "actions": [
                {"action": "rename", "source_key": "a", "destination_key": "b"},
                {"action": "delete", "key": "x"},
                {"action": "upsert", "key": "u", "value": "upserted"}
            ]
        });
        let mut node_cfg = NodeUserConfig::new_processor_config(ATTRIBUTES_PROCESSOR_URN);
        node_cfg.config = cfg;
        let proc_cfg = ProcessorConfig::new("attr_proc");
        let node = test_node(proc_cfg.name.clone());
        let proc = create_attributes_processor(pipeline_ctx, node, Arc::new(node_cfg), &proc_cfg)
            .expect("create processor");

        // 4) Build a minimal OTLP logs request that has a signal-level attribute 'a'
        let input_bytes = {
            use otel_arrow_dfe_pdata::proto::opentelemetry::{
                collector::logs::v1::ExportLogsServiceRequest,
                common::v1::{
                    AnyValue, InstrumentationScope, KeyValue, any_value::Value as AnyVal,
                },
                logs::v1::{LogRecord, ResourceLogs, ScopeLogs, SeverityNumber},
                resource::v1::Resource,
            };

            let req = ExportLogsServiceRequest {
                resource_logs: vec![ResourceLogs {
                    resource: Some(Resource {
                        attributes: vec![],
                        ..Default::default()
                    }),
                    scope_logs: vec![ScopeLogs {
                        scope: Some(InstrumentationScope {
                            attributes: vec![],
                            ..Default::default()
                        }),
                        log_records: vec![LogRecord {
                            time_unix_nano: 1,
                            attributes: vec![
                                KeyValue {
                                    key: "a".to_string(),
                                    value: Some(AnyValue {
                                        value: Some(AnyVal::StringValue("v".into())),
                                    }),
                                },
                                KeyValue {
                                    key: "x".to_string(), // ensure at least one deletion occurs
                                    value: Some(AnyValue {
                                        value: Some(AnyVal::StringValue("to_delete".into())),
                                    }),
                                },
                            ],
                            severity_number: SeverityNumber::Info as i32,
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            };
            let mut bytes = BytesMut::new();
            req.encode(&mut bytes).expect("encode");
            bytes.freeze()
        };

        // 5) Drive processor with TestRuntime; start collector inside and then request a telemetry snapshot
        let phase = rt.set_processor(proc);
        phase
            .run_test(|mut ctx| async move {
                // Process one message
                let pdata =
                    OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(input_bytes).into());
                ctx.process(Message::PData(pdata)).await.expect("pdata");

                // Trigger telemetry snapshot
                ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                    metrics_reporter,
                }))
                .await
                .expect("collect");
            })
            .validate(move |_| async move {
                // Allow the collector to pull from the channel
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;

                // Inspect current metrics; fields with non-zero values should be present
                let mut found_renamed_entries = false;
                let mut found_deleted_entries = false;
                let mut found_upserted_entries = false;
                let mut found_domain_signal = false;
                let mut found_transform_success = false;

                telemetry_registry.visit_current_metrics_with_item_attrs(
                    |desc, _attrs, dp_attrs, iter| {
                        let items: Vec<_> = iter.collect();
                        if desc.name == "processor.attributes.modified" {
                            let action = dp_attrs
                                .iter()
                                .find(|(k, _)| *k == "action")
                                .map(|(_, v)| &**v);
                            let domain = dp_attrs
                                .iter()
                                .find(|(k, _)| *k == "domain")
                                .map(|(_, v)| &**v);
                            for (field, value) in &items {
                                if field.name == "entries" && value.to_u64_lossy() >= 1 {
                                    match action {
                                        Some("renamed") => found_renamed_entries = true,
                                        Some("deleted") => found_deleted_entries = true,
                                        Some("upserted") => found_upserted_entries = true,
                                        _ => {}
                                    }
                                    if domain == Some("signal") {
                                        found_domain_signal = true;
                                    }
                                }
                            }
                        }
                        if desc.name == "processor.attributes" {
                            let is_success = dp_attrs
                                .iter()
                                .any(|(k, v)| *k == "outcome" && &**v == "success");
                            if is_success {
                                for (field, value) in &items {
                                    if field.name == "transforms" && value.to_u64_lossy() >= 1 {
                                        found_transform_success = true;
                                    }
                                }
                            }
                        }
                    },
                    false,
                );

                assert!(found_renamed_entries, "renamed entries should be >= 1");
                assert!(found_deleted_entries, "deleted entries should be >= 1");
                assert!(found_upserted_entries, "upserted entries should be >= 1");
                assert!(found_domain_signal, "domain signal entries should be >= 1");
                assert!(found_transform_success, "transform success should be >= 1");
            });
    }
}
