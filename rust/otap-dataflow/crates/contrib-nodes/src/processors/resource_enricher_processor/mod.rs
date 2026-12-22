// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Resource enricher processor.
//!
//! Adds resource attributes taken from an external metadata source, such as
//! Kubernetes. For each resource, the processor picks the first association
//! rule whose source attributes are all present, looks up a record through
//! the bound `metadata_lookup` capability, and writes the configured record
//! fields onto the resource.
//!
//! The processor does not know about any specific provider. A provider
//! extension owns discovery and caching and is bound under
//! `capabilities: { metadata_lookup: <extension id> }`.
//!
//! See `docs/resource-enricher-processor.md` for the design.

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = RESOURCE_ENRICHER_PROCESSOR_URN,
    target = "otel.processor.resource_enricher",
);

mod config;
mod enrich;
mod metrics;

pub use config::{
    Association, AttributeEntry, Config, ConflictPolicy, MAX_SOURCES_PER_RULE, Rename, Source,
};
pub use metrics::{EnrichStats, ResourceEnricherMetrics};

use async_trait::async_trait;
use config::Plan;
use linkme::distributed_slice;
use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_engine::ConsumerEffectHandlerExtension;
use otel_arrow_dfe_engine::capability::metadata::metadata_lookup::{
    MetadataLookup as MetadataLookupCap, RegistrantId,
};
use otel_arrow_dfe_engine::capability::registry::Capabilities;
use otel_arrow_dfe_engine::config::ProcessorConfig;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_engine::control::{NackMsg, NodeControlMsg};
use otel_arrow_dfe_engine::error::Error;
use otel_arrow_dfe_engine::local::processor as local;
use otel_arrow_dfe_engine::message::Message;
use otel_arrow_dfe_engine::node::NodeId;
use otel_arrow_dfe_engine::processor::ProcessorWrapper;
use otel_arrow_dfe_engine::shared::capability::metadata::metadata_lookup::MetadataLookup;
use otel_arrow_dfe_otap::OTAP_PROCESSOR_FACTORIES;
use otel_arrow_dfe_otap::pdata::{OtapPdata, OtapPdataUpdateCause, PdataEffectHandlerExtension};
use serde_json::Value;
use std::convert::Infallible;
use std::sync::Arc;

/// URN of the resource enricher processor.
pub const RESOURCE_ENRICHER_PROCESSOR_URN: &str = "urn:otel:processor:resource_enricher";

/// Adds resource attributes from a `metadata_lookup` provider.
pub struct ResourceEnricherProcessor {
    lookup: Box<dyn MetadataLookup>,
    registrant: RegistrantId,
    plan: Plan,
    metrics: ResourceEnricherMetrics,
}

impl ResourceEnricherProcessor {
    /// Builds the processor: parses the config, binds the provider, checks
    /// the index spec against the provider's catalog, and registers it.
    pub fn from_config(
        pipeline_ctx: PipelineContext,
        config: &Value,
        capabilities: &Capabilities,
    ) -> Result<Self, ConfigError> {
        let plan = Config::parse(config)?.compile();
        let lookup = capabilities
            .require_shared::<MetadataLookupCap>()
            .map_err(|error| ConfigError::InvalidUserConfig {
                error: format!(
                    "resource_enricher requires a `metadata_lookup` capability binding to a \
                     shared metadata provider extension: {error}"
                ),
            })?;
        lookup
            .validate_index_spec(&plan.index_spec)
            .map_err(|error| ConfigError::InvalidUserConfig {
                error: format!("resource_enricher: {error}"),
            })?;
        let registrant = RegistrantId::from_context(&pipeline_ctx);
        lookup.set_index_spec(registrant.clone(), &plan.index_spec);

        Ok(Self {
            lookup,
            registrant,
            plan,
            metrics: ResourceEnricherMetrics::new(&pipeline_ctx),
        })
    }

    /// Applies a new config. On error, the current plan and spec stay.
    fn reconfigure(&mut self, config: &Value) -> Result<(), ConfigError> {
        let plan = Config::parse(config)?.compile();
        self.lookup
            .validate_index_spec(&plan.index_spec)
            .map_err(|error| ConfigError::InvalidUserConfig {
                error: format!("resource_enricher: {error}"),
            })?;
        self.lookup
            .set_index_spec(self.registrant.clone(), &plan.index_spec);
        self.plan = plan;
        Ok(())
    }
}

/// Factory function for the resource enricher processor.
pub fn create_resource_enricher_processor(
    pipeline_ctx: PipelineContext,
    node: NodeId,
    node_config: Arc<NodeUserConfig>,
    processor_config: &ProcessorConfig,
    capabilities: &Capabilities,
) -> Result<ProcessorWrapper<OtapPdata>, ConfigError> {
    let processor =
        ResourceEnricherProcessor::from_config(pipeline_ctx, &node_config.config, capabilities)?;
    Ok(ProcessorWrapper::local(
        processor,
        node,
        node_config,
        processor_config,
    ))
}

/// Registers the resource enricher as an OTAP processor factory.
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Processor)]
#[distributed_slice(OTAP_PROCESSOR_FACTORIES)]
pub static RESOURCE_ENRICHER_PROCESSOR_FACTORY: otel_arrow_dfe_engine::ProcessorFactory<OtapPdata> =
    otel_arrow_dfe_engine::ProcessorFactory {
        name: RESOURCE_ENRICHER_PROCESSOR_URN,
        create: |pipeline_ctx: PipelineContext,
                 node: NodeId,
                 node_config: Arc<NodeUserConfig>,
                 proc_cfg: &ProcessorConfig,
                 capabilities: &Capabilities| {
            create_resource_enricher_processor(
                pipeline_ctx,
                node,
                node_config,
                proc_cfg,
                capabilities,
            )
        },
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: otel_arrow_dfe_engine::wiring_contract::WiringContract::UNRESTRICTED,
        validate_config: |config| Config::parse(config).map(|_| ()),
    };

#[async_trait(?Send)]
impl local::Processor<OtapPdata> for ResourceEnricherProcessor {
    async fn process(
        &mut self,
        msg: Message<OtapPdata>,
        effect_handler: &mut local::EffectHandler<OtapPdata>,
    ) -> Result<(), Error> {
        match msg {
            Message::Control(NodeControlMsg::Config { config }) => {
                // Config messages have no reply channel, and an error here
                // would stop the node, so a bad reload is only reported.
                match self.reconfigure(&config) {
                    Ok(()) => otel_info!("resource_enricher_processor.reconfigured"),
                    Err(e) => otel_warn!(
                        "resource_enricher_processor.reconfigure_error",
                        message = %e
                    ),
                }
                Ok(())
            }
            Message::Control(NodeControlMsg::CollectTelemetry {
                mut metrics_reporter,
            }) => {
                let _ = self.metrics.report(&mut metrics_reporter);
                Ok(())
            }
            Message::Control(_) => Ok(()),
            Message::PData(pdata) => {
                let lookup = self.lookup.as_ref();
                let plan = &self.plan;
                // `enrich` changes the batch only on success, so an error
                // forwards the batch unchanged instead of dropping it.
                let result = effect_handler
                    .update_otap(pdata, |records| {
                        Ok::<_, Infallible>(enrich::enrich(records, plan, lookup))
                    })
                    .await;
                match result {
                    Ok((pdata, Ok(stats))) => {
                        self.metrics.record(&stats);
                        effect_handler.send_message(pdata.into_pdata()).await?;
                        Ok(())
                    }
                    Ok((pdata, Err(error))) => {
                        otel_warn!(
                            "resource_enricher_processor.enrich_error",
                            message = %error
                        );
                        effect_handler.send_message(pdata.into_pdata()).await?;
                        Ok(())
                    }
                    Err(error) => {
                        let (cause, pdata) = error.into_parts();
                        let message = match cause {
                            OtapPdataUpdateCause::Decode(error) => error.to_string(),
                            OtapPdataUpdateCause::Update(never) => match never {},
                        };
                        effect_handler
                            .notify_nack(NackMsg::new_permanent(message, pdata))
                            .await
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
