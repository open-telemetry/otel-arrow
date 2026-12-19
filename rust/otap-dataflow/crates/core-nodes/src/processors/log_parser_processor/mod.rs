// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Declarative parsing and normalization of already-framed log records.

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = LOG_PARSER_PROCESSOR_URN,
    target = "otel.processor.log_parser",
);

use std::{num::NonZeroUsize, sync::Arc};

use async_trait::async_trait;
use linkme::distributed_slice;
use otel_arrow_dfe_config::{SignalType, error::Error as ConfigError, node::NodeUserConfig};
use otel_arrow_dfe_engine::{
    ConsumerEffectHandlerExtension, FlowMetricAccumulation, Interests,
    MessageSourceLocalEffectHandlerExtension, ProcessorFactory, ProducerEffectHandlerExtension,
    config::ProcessorConfig,
    context::PipelineContext,
    control::{AckMsg, NackCause, NackMsg, NodeControlMsg},
    error::Error as EngineError,
    local::processor::{EffectHandler, Processor},
    message::Message,
    node::NodeId,
    processor::{FlowMetricHook, ProcessorWrapper},
};
use otel_arrow_dfe_otap::{
    OTAP_PROCESSOR_FACTORIES,
    accessory::{
        context::split_contexts::{Contexts, OutboundError},
        slots::Key,
    },
    pdata::{OtapPdata, PdataDelivery, PdataEffectHandlerExtension},
};
use otel_arrow_dfe_pdata::{
    OtapArrowRecords, OtapPayloadHelpers,
    otap::transform::sanitize::sanitize_otap_batch_cooperative,
};
use serde_json::Value;
use slotmap::Key as _;

use metrics::{ParserErrorType, ParserMetrics};

#[cfg(feature = "bench")]
mod bench;
mod metrics;
mod parse_logs;
#[cfg(test)]
mod tests;
#[cfg(feature = "bench")]
pub use bench::BenchLogParser;

/// Component identifier for declarative log parsing.
pub const LOG_PARSER_PROCESSOR_URN: &str = "urn:otel:processor:log_parser";

/// Bounded completion-slot limits used only when an oversized (> 65,536-row) log batch
/// must be split to stay within OTAP's u16 log ID space.
const SPLIT_INBOUND_LIMIT: usize = 64;
const SPLIT_OUTBOUND_LIMIT: usize = 1024;

/// Parses framed logs while preserving their original delivery context.
pub struct LogParserProcessor {
    log_parser: parse_logs::Parser,
    metrics: ParserMetrics,
    sanitize_results: bool,
    split_contexts: Option<Contexts>,
}

fn parse_config(config: &Value) -> Result<(parse_logs::Parser, bool), ConfigError> {
    let mut config = config.clone();
    let fields = config
        .as_object_mut()
        .ok_or_else(|| ConfigError::InvalidUserConfig {
            error: "log parser configuration must be an object".into(),
        })?;
    let skip_sanitize_result = fields
        .remove("skip_sanitize_result")
        .map(serde_json::from_value::<bool>)
        .transpose()
        .map_err(|error| ConfigError::InvalidUserConfig {
            error: error.to_string(),
        })?
        .unwrap_or(false);
    let config =
        serde_json::from_value(config).map_err(|error| ConfigError::InvalidUserConfig {
            error: error.to_string(),
        })?;
    let parser = parse_logs::Parser::new(config)
        .map_err(|error| ConfigError::InvalidUserConfig { error })?;
    Ok((parser, !skip_sanitize_result))
}

impl LogParserProcessor {
    fn from_config(pipeline_ctx: &PipelineContext, config: &Value) -> Result<Self, ConfigError> {
        let (log_parser, sanitize_results) = parse_config(config)?;
        Ok(Self {
            log_parser,
            metrics: ParserMetrics::register(pipeline_ctx),
            sanitize_results,
            split_contexts: None,
        })
    }

    async fn complete_split_inbound(
        contexts: &mut Contexts,
        outbound_key: Key,
        effect_handler: &mut EffectHandler<OtapPdata>,
    ) -> Result<(), EngineError> {
        let Some(inbound) = contexts.clear_outbound(outbound_key) else {
            return Ok(());
        };
        let pdata = inbound.delivery.into_pdata();
        if let Some(error) = inbound.error {
            let nack = if inbound.outbound_all_transient_errors {
                NackMsg::new_with_cause(error.reason, pdata, error.cause)
            } else {
                NackMsg::new_permanent_with_cause(error.reason, pdata, error.cause)
            };
            effect_handler.notify_nack(nack).await
        } else {
            effect_handler.notify_ack(AckMsg::new(pdata)).await
        }
    }

    async fn process_logs(
        &mut self,
        delivery: PdataDelivery,
        mut batch: OtapArrowRecords,
        flow_compute: Option<u64>,
        effect_handler: &mut EffectHandler<OtapPdata>,
    ) -> Result<bool, (ParserErrorType, EngineError)> {
        batch
            .decode_transport_optimized_ids()
            .map_err(|error| (ParserErrorType::IdDecode, error.into()))?;
        let (mut batches, counts) = self
            .log_parser
            .apply(batch)
            .await
            .map_err(|error| (ParserErrorType::Internal, error.into()))?;
        if self.sanitize_results {
            for batch in &mut batches {
                sanitize_otap_batch_cooperative(batch)
                    .await
                    .map_err(|error| (ParserErrorType::Sanitization, error.into()))?;
            }
        }
        if batches.len() <= 1 {
            self.metrics
                .record_parsing(self.log_parser.format(), counts);
            let batch = batches
                .pop()
                .unwrap_or_else(|| OtapArrowRecords::Logs(Default::default()));
            let has_data = !batch.is_empty();
            let mut pdata = delivery.with_payload(batch.into());
            if has_data {
                effect_handler
                    .send_message_with_source_node(pdata)
                    .await
                    .map_err(|error| (ParserErrorType::OutputSend, error.into()))?;
            } else {
                pdata.complete_processor_without_output(effect_handler);
                effect_handler
                    .notify_ack(AckMsg::new(pdata))
                    .await
                    .map_err(|error| (ParserErrorType::OutputSend, error))?;
            }
            return Ok(true);
        }

        // Oversized (> 65,536-row) batches that needed u16 log IDs split into ordered chunks;
        // retain inbound delivery ownership until every chunk settles downstream.
        let outbound_context = delivery.context().clone_detached();
        let contexts = self.split_contexts.get_or_insert_with(|| {
            Contexts::new(
                NonZeroUsize::new(SPLIT_INBOUND_LIMIT).expect("nonzero split inbound limit"),
                NonZeroUsize::new(SPLIT_OUTBOUND_LIMIT).expect("nonzero split outbound limit"),
            )
        });
        let keys = match contexts.reserve_outputs(delivery, batches.len()) {
            Ok(keys) => keys,
            Err(delivery) => {
                self.metrics.record_failure(ParserErrorType::Internal);
                effect_handler
                    .notify_nack(NackMsg::new_with_cause(
                        "log parser split completion capacity exhausted",
                        delivery.into_pdata(),
                        NackCause::RouteFull,
                    ))
                    .await
                    .map_err(|error| (ParserErrorType::OutputSend, error))?;
                return Ok(false);
            }
        };
        self.metrics
            .record_parsing(self.log_parser.format(), counts);
        let count = batches.len();
        let mut keys = keys.into_iter();
        for (index, batch) in batches.into_iter().enumerate() {
            let outbound_key = keys.next().expect("reserved key per split batch");
            let mut pdata = OtapPdata::new(outbound_context.clone(), batch.into());
            if let Some(ns) = flow_compute {
                pdata.start_flow_metric();
                pdata.add_flow_compute(
                    ns / count as u64 + u64::from((index as u64) < ns % count as u64),
                );
            }
            if !outbound_key.is_null() {
                effect_handler.subscribe_to(
                    Interests::NACKS | Interests::ACKS,
                    outbound_key.into(),
                    &mut pdata,
                );
            }
            if let Err(error) = effect_handler.send_message_with_source_node(pdata).await {
                if !outbound_key.is_null()
                    && let Some(contexts) = self.split_contexts.as_mut()
                {
                    contexts.set_failed_outbound(
                        outbound_key,
                        OutboundError {
                            reason: error.to_string(),
                            cause: NackCause::Unspecified,
                        },
                    );
                    if index > 0 {
                        // Earlier chunks were already sent downstream, so retrying the full
                        // inbound batch upstream would duplicate them.
                        contexts.set_outbound_all_transient_errors(outbound_key, false);
                    }
                    let mut completed = contexts.clear_outbound(outbound_key);
                    for remaining in keys {
                        completed = completed.or_else(|| contexts.clear_outbound(remaining));
                    }
                    if let Some(inbound) = completed {
                        let pdata = inbound.delivery.into_pdata();
                        let nack = if inbound.outbound_all_transient_errors {
                            NackMsg::new_with_cause(
                                error.to_string(),
                                pdata,
                                NackCause::Unspecified,
                            )
                        } else {
                            NackMsg::new_permanent_with_cause(
                                error.to_string(),
                                pdata,
                                NackCause::Unspecified,
                            )
                        };
                        let _ = effect_handler.notify_nack(nack).await;
                    }
                }
                return Err((ParserErrorType::OutputSend, error.into()));
            }
        }
        Ok(true)
    }
}

fn create_log_parser_processor(
    pipeline_ctx: PipelineContext,
    node_id: NodeId,
    user_config: Arc<NodeUserConfig>,
    processor_config: &ProcessorConfig,
    _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
) -> Result<ProcessorWrapper<OtapPdata>, ConfigError> {
    let processor = LogParserProcessor::from_config(&pipeline_ctx, &user_config.config)?;
    Ok(ProcessorWrapper::local(
        processor,
        node_id,
        user_config,
        processor_config,
    ))
}

fn validate_log_parser_config(config: &Value) -> Result<(), ConfigError> {
    parse_config(config).map(|_| ())
}

/// Factory for the declarative log parser processor.
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Processor)]
#[distributed_slice(OTAP_PROCESSOR_FACTORIES)]
pub static LOG_PARSER_PROCESSOR_FACTORY: ProcessorFactory<OtapPdata> = ProcessorFactory {
    name: LOG_PARSER_PROCESSOR_URN,
    create: create_log_parser_processor,
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: otel_arrow_dfe_engine::wiring_contract::WiringContract::UNRESTRICTED,
    validate_config: validate_log_parser_config,
};

#[async_trait(?Send)]
impl Processor<OtapPdata> for LogParserProcessor {
    async fn process(
        &mut self,
        message: Message<OtapPdata>,
        effect_handler: &mut EffectHandler<OtapPdata>,
    ) -> Result<(), EngineError> {
        match message {
            Message::Control(NodeControlMsg::CollectTelemetry {
                mut metrics_reporter,
            }) => {
                self.metrics
                    .report(&mut metrics_reporter)
                    .map_err(|error| EngineError::InternalError {
                        message: error.to_string(),
                    })?;
            }
            Message::Control(NodeControlMsg::Ack(ack_message)) => {
                if let Some(contexts) = self.split_contexts.as_mut() {
                    let outbound_key: Key = ack_message.unwind.route.calldata.try_into()?;
                    contexts.set_outbound_all_transient_errors(outbound_key, false);
                    Self::complete_split_inbound(contexts, outbound_key, effect_handler).await?;
                }
            }
            Message::Control(NodeControlMsg::Nack(nack_message)) => {
                if let Some(contexts) = self.split_contexts.as_mut() {
                    let outbound_key: Key = nack_message.unwind.route.calldata.try_into()?;
                    contexts.set_failed_outbound(
                        outbound_key,
                        OutboundError {
                            reason: nack_message.reason,
                            cause: nack_message.cause,
                        },
                    );
                    if nack_message.permanent {
                        contexts.set_outbound_all_transient_errors(outbound_key, false);
                    }
                    Self::complete_split_inbound(contexts, outbound_key, effect_handler).await?;
                }
            }
            Message::PData(mut pdata) => {
                if pdata.signal_type() != SignalType::Logs {
                    effect_handler.send_message_with_source_node(pdata).await?;
                    return Ok(());
                }
                let flow_compute = pdata.take_flow_compute();
                if let Some(ns) = flow_compute {
                    pdata.start_flow_metric();
                    pdata.add_flow_compute(ns);
                }
                let (delivery, batch) = match effect_handler.prepare_otap_work(pdata).await {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        self.metrics
                            .record_failure(ParserErrorType::PayloadConversion);
                        let (error, pdata) = error.into_parts();
                        effect_handler
                            .notify_nack(NackMsg::new_permanent(error.to_string(), pdata))
                            .await?;
                        return Ok(());
                    }
                };
                match self
                    .process_logs(delivery, batch, flow_compute, effect_handler)
                    .await
                {
                    Ok(true) => self.metrics.record_success(),
                    Ok(false) => {}
                    Err((kind, error)) => {
                        self.metrics.record_failure(kind);
                        return Err(error);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}
