// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Partition Processor for OTAP pipelines.
//!
//! This processor will partition incoming OTAP batches by the evaluated result of some expression
//! and set the partition value in the outgoing batches metadata.

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = PARTITION_PROCESSOR_URN,
    target = "otel.processor.partition",
);

use std::sync::Arc;

use async_trait::async_trait;
use linkme::distributed_slice;
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_config::context::transport_headers::ValueKind;
use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_engine::config::ProcessorConfig;
use otel_arrow_dfe_engine::control::{AckMsg, NackCause, NackMsg, NodeControlMsg};
use otel_arrow_dfe_engine::error::ProcessorErrorKind;
use otel_arrow_dfe_engine::local::processor::{EffectHandler, Processor};
use otel_arrow_dfe_engine::message::Message;
use otel_arrow_dfe_engine::node::NodeId;
use otel_arrow_dfe_engine::pdata_context::{
    ConfigNodeContextDeclaration, ContextAction, ContextDeclaration, ContextDeclarationProvider,
    EditBinding, EditEntry, EditSession, EditValue, Metadata, NodeBindings,
    NodeContextDeclarations,
};
use otel_arrow_dfe_engine::processor::{FlowMetricHook, ProcessorWrapper};
use otel_arrow_dfe_engine::wiring_contract::WiringContract;
use otel_arrow_dfe_engine::{
    ConsumerEffectHandlerExtension, FlowMetricAccumulation, Interests,
    MessageSourceLocalEffectHandlerExtension, ProcessorFactory, ProducerEffectHandlerExtension,
    context::PipelineContext,
};
use otel_arrow_dfe_otap::OTAP_PROCESSOR_FACTORIES;
use otel_arrow_dfe_otap::accessory::context::split_contexts::{Contexts, OutboundError};
use otel_arrow_dfe_otap::accessory::slots::Key;
use otel_arrow_dfe_otap::pdata::{OtapPdata, PdataEffectHandlerExtension};
#[cfg(test)]
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata_codec::OtapPayload;
use otel_arrow_dfe_query_engine::parser::default_parser_options;
use otel_arrow_dfe_query_engine::pipeline::partition::{PartitionValue, Partitioner};
use otel_arrow_dfe_query_engine::pipeline::{MetricTypeContext, SignalContext, SignalKind};
use otel_arrow_dfe_query_engine_languages::opl::parser::OplParser;
use otel_arrow_dfe_telemetry::common_attributes::{Outcome, OutcomeAttributes};
use otel_arrow_dfe_telemetry::metrics::MeasurementMetricSet;
use serde_json::Value;
use slotmap::Key as _;

use self::config::{Config, PartitionByConfig, PartitionValueSerializeStrategy};
use self::metrics::Metrics;

mod config;
mod metrics;

/// URN for the partition processor
pub const PARTITION_PROCESSOR_URN: &str = "urn:otel:processor:partition";

fn create_partition_processor(
    pipeline_ctx: PipelineContext,
    node_id: NodeId,
    user_config: Arc<NodeUserConfig>,
    processor_config: &ProcessorConfig,
    _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
) -> Result<ProcessorWrapper<OtapPdata>, otel_arrow_dfe_config::error::Error> {
    let processor = PartitionProcessor::from_config(&pipeline_ctx, &user_config.config)?;
    Ok(ProcessorWrapper::local(
        processor,
        node_id,
        user_config,
        processor_config,
    ))
}

/// Register partition processor
#[otel_arrow_dfe_engine::component_inventory(category = Processor)]
#[distributed_slice(OTAP_PROCESSOR_FACTORIES)]
pub static PARTITION_PROCESSOR_FACTORY: ProcessorFactory<OtapPdata> = ProcessorFactory {
    name: PARTITION_PROCESSOR_URN,
    create: create_partition_processor,
    work_coordinators: None,
    context_declarations: Some(ContextDeclarationProvider::from_typed_config::<Config>()),
    wiring_contract: WiringContract::UNRESTRICTED,
    validate_config: |value| {
        let config: Config = serde_json::from_value(value.clone()).map_err(|e| {
            otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: e.to_string(),
            }
        })?;

        // try to parse and plan the OPL expression - this will provide early feedback
        // about invalid expressions in user's config
        match config.partition_by {
            PartitionByConfig::OplExpression(opl_expression) => {
                // use default node bindings for validation. We don't have access to the configured
                // pipeline context here, so we can't use the compiled node bindings. Using default
                // is fine because the purpose of the validation is currently just to eagerly check
                // that syntax field references & function names are are valid.
                let node_bindings = NodeBindings::default();

                let _ = try_create_partitioner(
                    &opl_expression,
                    config.signal_type.as_ref(),
                    &node_bindings,
                )?;
            }
        };
        Ok(())
    },
};

fn try_create_partitioner(
    opl_expression: &str,
    signal_type: Option<&SignalType>,
    node_bindings: &NodeBindings,
) -> Result<Partitioner, ConfigError> {
    let (expr, function_defs) =
        OplParser::parse_expr_with_options(opl_expression, default_parser_options()).map_err(
            |e| otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: format!("Could not parse OPL Expression: {e:?}"),
            },
        )?;

    let signal_context = match signal_type {
        None => SignalContext::All,
        Some(SignalType::Logs) => SignalContext::Single(SignalKind::Logs),
        Some(SignalType::Metrics) => {
            SignalContext::Single(SignalKind::Metrics(MetricTypeContext::All))
        }
        Some(SignalType::Traces) => SignalContext::Single(SignalKind::Traces),
    };

    Partitioner::try_new(expr, function_defs, signal_context, node_bindings).map_err(|e| {
        ConfigError::InvalidUserConfig {
            error: format!("Could not plan partitioner from OPL expression: {e:?}"),
        }
    })
}

/// partition processor.
pub struct PartitionProcessor {
    contexts: Contexts,
    partitioner: Partitioner,
    partition_header: PartitionHeader,
    metrics: MeasurementMetricSet<Metrics>,

    /// batches containing this type of signal will be partitioned by this instance, other batches
    /// will be passed through unmodified. Set to None to partition all signal batches.
    signal_type: Option<SignalType>,
}

impl PartitionProcessor {
    fn from_config(
        pipeline_ctx: &PipelineContext,
        config: &Value,
    ) -> Result<Self, otel_arrow_dfe_config::error::Error> {
        let config: Config = serde_json::from_value(config.clone()).map_err(|e| {
            otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: format!("Failed to parse PartitionProcessor config: {e}"),
            }
        })?;
        config.validate_context_declarations(pipeline_ctx)?;
        let node_bindings =
            pipeline_ctx
                .node_bindings()
                .ok_or_else(|| ConfigError::InvalidUserConfig {
                    error: "partition processor has no context bindings".into(),
                })?;
        let context_edit =
            node_bindings
                .edit()
                .cloned()
                .ok_or_else(|| ConfigError::InvalidUserConfig {
                    error: "partition processor has no context edit binding".into(),
                })?;
        let entry = context_edit.entry(&config.partition_header_name)?;

        let partitioner = match config.partition_by {
            PartitionByConfig::OplExpression(opl_expression) => try_create_partitioner(
                &opl_expression,
                config.signal_type.as_ref(),
                &node_bindings,
            )?,
        };

        Ok(Self {
            partitioner,
            contexts: Contexts::new(config.inbound_request_limit, config.outbound_request_limit),
            partition_header: PartitionHeader {
                context_edit,
                entry,
                serialization_strategy: config.header_serialization_strategy,
            },
            metrics: Metrics::register(pipeline_ctx),
            signal_type: config.signal_type,
        })
    }

    /// Clears the outbound context for the given key, and sends an Ack/Nack for the associated
    /// inbound once there are no outstanding outbounds.
    async fn handle_ack_nack(
        &mut self,
        outbound_key: Key,
        effect_handler: &mut EffectHandler<OtapPdata>,
    ) -> Result<(), otel_arrow_dfe_engine::error::Error> {
        // clear the outbound context
        if let Some(inbound) = self.contexts.clear_outbound(outbound_key) {
            // if we're in this location, we've cleared the final outbound context for some inbound
            // batch, which means we can now Ack or Nack the inbound context
            let pdata = inbound.delivery.into_pdata();
            if let Some(error) = inbound.error {
                let nack_msg = if inbound.outbound_all_transient_errors {
                    NackMsg::new_with_cause(error.reason, pdata, error.cause)
                } else {
                    NackMsg::new_permanent_with_cause(error.reason, pdata, error.cause)
                };
                effect_handler.notify_nack(nack_msg).await
            } else {
                effect_handler.notify_ack(AckMsg::new(pdata)).await
            }
        } else {
            Ok(())
        }
    }
}

/// Adds the partition value to output context as a transport header.
struct PartitionHeader {
    /// Binding that forms each output context from the input context.
    context_edit: EditBinding,
    /// Handle for the configured partition header entry.
    entry: EditEntry,
    serialization_strategy: PartitionValueSerializeStrategy,
}

impl PartitionHeader {
    /// Returns an output of `session`'s input with the partition value set as
    /// a transport header, or the Nack reason when the edit fails.
    fn form(
        &self,
        session: &mut EditSession<'_>,
        partition_value: PartitionValue,
    ) -> Result<Metadata, String> {
        let (kind, bytes) =
            serialize_partition_value(&self.serialization_strategy, partition_value);
        session
            .form([EditValue {
                entry: &self.entry,
                kind,
                bytes: bytes.into_boxed_slice(),
            }])
            .map_err(|error| format!("context edit failed: {error}"))
    }
}

#[async_trait(?Send)]
impl Processor<OtapPdata> for PartitionProcessor {
    async fn process(
        &mut self,
        message: Message<OtapPdata>,
        effect_handler: &mut EffectHandler<OtapPdata>,
    ) -> Result<(), otel_arrow_dfe_engine::error::Error> {
        match message {
            Message::Control(control_message) => match control_message {
                NodeControlMsg::CollectTelemetry {
                    mut metrics_reporter,
                } => {
                    if let Err(e) = metrics_reporter.report_measurement(&mut self.metrics) {
                        return Err(otel_arrow_dfe_engine::error::Error::InternalError {
                            message: e.to_string(),
                        });
                    }
                }

                NodeControlMsg::Ack(ack_msg) => {
                    let outbound_key: Key = ack_msg.unwind.route.calldata.try_into()?;
                    self.contexts
                        .set_outbound_all_transient_errors(outbound_key, false);
                    self.handle_ack_nack(outbound_key, effect_handler).await?
                }

                NodeControlMsg::Nack(nack_msg) => {
                    let outbound_key: Key = nack_msg.unwind.route.calldata.try_into()?;
                    self.contexts.set_failed_outbound(
                        outbound_key,
                        OutboundError {
                            reason: nack_msg.reason,
                            cause: nack_msg.cause,
                        },
                    );
                    if nack_msg.permanent {
                        self.contexts
                            .set_outbound_all_transient_errors(outbound_key, false);
                    }
                    self.handle_ack_nack(outbound_key, effect_handler).await?;
                }

                NodeControlMsg::Config { .. }
                | NodeControlMsg::TimerTick { .. }
                | NodeControlMsg::Wakeup { .. }
                | NodeControlMsg::ResumeData { .. }
                | NodeControlMsg::MemoryPressureChanged { .. }
                | NodeControlMsg::DrainIngress { .. }
                | NodeControlMsg::Shutdown { .. } => {
                    // Not handled - nothing to do
                }
            },
            Message::PData(mut pdata) => {
                // check if this batch should be pass-through based on configured signal type
                if let Some(expected_signal_type) = &self.signal_type
                    && pdata.signal_type() != *expected_signal_type
                {
                    effect_handler.send_message_with_source_node(pdata).await?;
                    return Ok(());
                }

                // get/preserve the original flow_metric ns counter
                let flow_metrics_counter = pdata.take_flow_compute();
                if let Some(flow) = flow_metrics_counter {
                    pdata.start_flow_metric();
                    pdata.add_flow_compute(flow);
                }

                let (delivery, mut otap_batch) = match effect_handler.prepare_otap_work(pdata).await
                {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        let (error, pdata) = error.into_parts();
                        effect_handler
                            .notify_nack(NackMsg::new_permanent(error.to_string(), pdata))
                            .await?;
                        return Ok(());
                    }
                };
                let signal_type = delivery.signal_type();
                otap_batch.decode_transport_optimized_ids()?;
                let inbound_batch_num_items = otap_batch.num_items();

                let mut partitions = match self.partitioner.partition(otap_batch) {
                    Ok(partitions) => {
                        self.metrics
                            .with(OutcomeAttributes {
                                outcome: Outcome::Success,
                            })
                            .operations
                            .inc();
                        partitions
                    }
                    Err(e) => {
                        self.metrics
                            .with(OutcomeAttributes {
                                outcome: Outcome::Failure,
                            })
                            .operations
                            .inc();
                        return Err(otel_arrow_dfe_engine::error::Error::ProcessorError {
                            processor: effect_handler.processor_id(),
                            kind: ProcessorErrorKind::Other,
                            error: format!("Error partitioning batch: {e}"),
                            source_detail: e.to_string(),
                        });
                    }
                };

                // Consume the first partition in the list, otherwise handle
                // the no-partitions case.
                let Some(first) = partitions.next() else {
                    // no partitions, just Ack the inbound
                    let mut pdata = delivery.with_payload(OtapPayload::empty(signal_type));

                    pdata.complete_processor_without_output(effect_handler);
                    effect_handler.notify_ack(AckMsg::new(pdata)).await?;
                    return Ok(());
                };

                // Form the first output context before allocating any slots, so a failed
                // edit here rejects the whole input with nothing emitted. One edit session
                // forms every output of this input, so they share generated values.
                let partition_header = &self.partition_header;
                let mut session = partition_header
                    .context_edit
                    .begin(delivery.context().metadata().clone());
                let first_metadata = match partition_header.form(&mut session, first.value) {
                    Ok(metadata) => metadata,
                    Err(reason) => {
                        effect_handler
                            .notify_nack(NackMsg::new_permanent(reason, delivery.into_pdata()))
                            .await?;
                        return Ok(());
                    }
                };

                // Consider the number of _remaining_  partitions.
                match partitions.len() {
                    0 => {
                        // single partition is a special case because we don't need to create
                        // new outbound contexts. We can reuse the original delivery context.
                        let pdata = delivery
                            .with_payload(first.batch.into())
                            .with_metadata(first_metadata);
                        effect_handler.send_message_with_source_node(pdata).await?;
                    }
                    _ => {
                        // there are multiple partitions - need to emit while shuffling contexts..

                        // the remaining output contexts are formed lazily, as each partition
                        // is emitted
                        let outputs = std::iter::once((Ok(first_metadata), first.batch)).chain(
                            partitions.map(move |partition| {
                                (
                                    partition_header.form(&mut session, partition.value),
                                    partition.batch,
                                )
                            }),
                        );

                        // create context key for inbound batch
                        let inbound_ctx_key = self
                            .contexts
                            .insert_inbound(delivery, None)
                            .ok_or_else(|| otel_arrow_dfe_engine::error::Error::ProcessorError {
                                processor: effect_handler.processor_id(),
                                kind: ProcessorErrorKind::Other,
                                error: "inbound slots not available".into(),
                                source_detail: "".into(),
                            })?;

                        let mut outbound_emitted_subscribed = 0;

                        // send each partition with an outbound context and the partition value
                        // populated on the transport headers
                        for (metadata, batch) in outputs {
                            let metadata = match metadata {
                                Ok(metadata) => metadata,
                                Err(reason) => {
                                    // at least the first partition was emitted; its Ack/Nack
                                    // completes the inbound, which is then Nack'd with this
                                    // reason. Untracked inbounds have no one to Nack.
                                    if inbound_ctx_key.is_null() {
                                        otel_error!(
                                            "partition.context_edit.fail",
                                            reason = reason.as_str()
                                        );
                                    }
                                    self.contexts.set_failed_inbound(
                                        inbound_ctx_key,
                                        OutboundError {
                                            reason,
                                            cause: NackCause::Unspecified,
                                        },
                                    );
                                    break;
                                }
                            };

                            let outbound_ctx_key = self
                                .contexts
                                .insert_outbound(inbound_ctx_key)
                                .ok_or_else(|| {
                                if outbound_emitted_subscribed == 0 {
                                    // clear the inbound slot we allocated above as we haven't
                                    // emitted anything that would eventually get Ack/Nack'd to
                                    // clear it later
                                    self.contexts.clear_inbound(inbound_ctx_key);
                                } else {
                                    // set inbound failed - when we receive the Ack/Nack for
                                    // the outbound already routed, then we'll emit Nack
                                    // indicating that some partition was not emitted.
                                    self.contexts.set_failed_inbound(
                                        inbound_ctx_key,
                                        OutboundError {
                                            reason: "insufficient outbound slots for partitions"
                                                .into(),
                                            cause: NackCause::RouteFull,
                                        },
                                    );
                                }

                                otel_arrow_dfe_engine::error::Error::ProcessorError {
                                    processor: effect_handler.processor_id(),
                                    kind: ProcessorErrorKind::Other,
                                    error: "outbound slots not available".into(),
                                    source_detail: "".into(),
                                }
                            })?;

                            let outbound_batch_num_items = batch.num_items();
                            let mut pdata = OtapPdata::new(metadata.into(), batch.into());
                            if let Some(flow_metrics_counter) = flow_metrics_counter {
                                pdata.start_flow_metric();

                                // preserve the inbound flow metrics counter, but partition
                                // its value across the various outbound batches relative to the
                                // proportion of inbound rows present in the outbound batch.
                                //
                                // The assumption here is that, since the flow count is the time
                                // accrued processing the batch upstream, that each row took
                                // roughly the same amount of time to process. This might not be
                                // exactly true, but doing the split like this anyway at least
                                // gives a good approximation of how much time was spent upstream
                                // processing the data in the outbound batch.
                                //
                                // Assuming each batch eventually reaches the end of the flow
                                // metrics sequence, the total compute duration sum will be
                                // accurate. If some, however, some outbound batches are dropped
                                // or routed elsewhere, we still get a good approximation of the
                                // the total compute duration for the outbound batches whose flow
                                // counters are accumulated eventually for the total compute
                                // duration sum metric
                                let partition_flow_count_ns = (flow_metrics_counter
                                    * outbound_batch_num_items as u64)
                                    / inbound_batch_num_items as u64;
                                pdata.add_flow_compute(partition_flow_count_ns);
                            }

                            if !outbound_ctx_key.is_null() {
                                effect_handler.subscribe_to(
                                    Interests::ACKS_OR_NACKS,
                                    outbound_ctx_key.into(),
                                    &mut pdata,
                                );
                            }
                            effect_handler.send_message_with_source_node(pdata).await?;

                            if !outbound_ctx_key.is_null() {
                                outbound_emitted_subscribed += 1;
                            }
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

fn serialize_partition_value(
    strategy: &PartitionValueSerializeStrategy,
    partition_value: PartitionValue,
) -> (ValueKind, Vec<u8>) {
    let (value_kind, value_bytes) = match strategy {
        PartitionValueSerializeStrategy::ToBytesLossy {
            text_as_binary_header,
        } => {
            let value_kind = if matches!(partition_value, PartitionValue::String(_))
                && !*text_as_binary_header
            {
                ValueKind::Text
            } else {
                ValueKind::Binary
            };

            let header_bytes = match partition_value {
                PartitionValue::String(s) => s.into_bytes(),
                PartitionValue::Binary(b) => b,
                PartitionValue::Float(f) => f.to_le_bytes().to_vec(),
                PartitionValue::Int(i) => i.to_le_bytes().to_vec(),
                PartitionValue::UInt(i) => i.to_le_bytes().to_vec(),
                PartitionValue::Boolean(b) => vec![if b { 1 } else { 0 }],
                PartitionValue::Null => Vec::new(),
            };

            (value_kind, header_bytes)
        }
        PartitionValueSerializeStrategy::Json => {
            let header_bytes = match partition_value {
                PartitionValue::String(str) => {
                    serde_json::to_vec(&str).expect("can json serialize string")
                }
                PartitionValue::Binary(bin) => {
                    serde_json::to_vec(&bin).expect("can json serialize byte arr")
                }
                PartitionValue::Boolean(bool) => {
                    serde_json::to_vec(&bool).expect("can json serialize bool")
                }
                PartitionValue::Float(float) => {
                    if float.is_nan() {
                        "NaN".as_bytes().to_vec()
                    } else if float.is_infinite() {
                        if float.is_sign_negative() {
                            "-Inf".as_bytes().to_vec()
                        } else {
                            "Inf".as_bytes().to_vec()
                        }
                    } else {
                        serde_json::to_vec(&float).expect("can json serialize float")
                    }
                }
                PartitionValue::Int(i) => serde_json::to_vec(&i).expect("can json serialize int"),
                PartitionValue::UInt(i) => serde_json::to_vec(&i).expect("can json serialize int"),
                PartitionValue::Null => {
                    serde_json::to_vec(&Value::Null).expect("can serialize null")
                }
            };

            (ValueKind::Text, header_bytes)
        }
    };
    (value_kind, value_bytes)
}

impl ConfigNodeContextDeclaration for Config {
    fn context_declarations(&self) -> Result<NodeContextDeclarations, ConfigError> {
        Ok(std::iter::once(ContextDeclaration::Edits {
            actions: Box::new([ContextAction::Add {
                entry: self.partition_header_name.clone(),
            }]),
        })
        .collect())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use otel_arrow_dfe_config::context::ContextEntryName;
    use otel_arrow_dfe_config::context::transport_headers::{TransportHeader, TransportHeaders};
    use otel_arrow_dfe_engine::error::Error as EngineError;
    use otel_arrow_dfe_engine::pdata_context::ContextDeclaration;
    use otel_arrow_dfe_engine::{
        capability::registry::Capabilities,
        context::ControllerContext,
        control::{
            PipelineCompletionMsg, pipeline_completion_msg_channel, runtime_ctrl_msg_channel,
        },
        testing::{
            context::{
                ContextFixture, captured_headers, headers_metadata, materialized_member, peer,
            },
            processor::{TestContext, TestRuntime},
            single_node_test_context, test_node,
        },
    };
    use otel_arrow_dfe_otap::{
        OTAP_PIPELINE_FACTORY,
        pdata::Context,
        testing::{TestCallData, next_ack, next_nack},
    };
    use otel_arrow_dfe_pdata::{
        OtlpProtoBytes,
        otap::Logs,
        proto::{
            OtlpProtoMessage,
            opentelemetry::{
                common::v1::{AnyValue, InstrumentationScope, KeyValue},
                logs::v1::{LogRecord, LogsData, ResourceLogs, ScopeLogs},
                metrics::v1::{Metric, MetricsData, ResourceMetrics, ScopeMetrics},
                resource::v1::Resource,
            },
        },
        testing::round_trip::otlp_to_otap,
    };
    use otel_arrow_dfe_pdata_codec::OtapPayload;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use prost::Message as _;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    fn partition_value_to_transport_header(
        name: &ContextEntryName,
        strategy: &PartitionValueSerializeStrategy,
        partition_value: PartitionValue,
    ) -> TransportHeader {
        let (kind, bytes) = serialize_partition_value(strategy, partition_value);
        TransportHeader::new(name.clone(), kind, bytes)
    }

    fn context_name(raw: &str) -> ContextEntryName {
        ContextEntryName::try_from(raw).expect("valid test context entry name")
    }

    fn transport_header(
        name: impl AsRef<str>,
        value_kind: ValueKind,
        value: impl Into<Box<[u8]>>,
    ) -> TransportHeader {
        TransportHeader::new(context_name(name.as_ref()), value_kind, value)
    }

    fn into_otlp(payload: OtapPayload) -> OtlpProtoBytes {
        otel_arrow_dfe_pdata::TryIntoWithOptions::try_into_with_default(payload)
            .expect("OTLP conversion")
    }

    fn create_processor_with_config(
        config: Value,
        runtime: &TestRuntime<OtapPdata>,
    ) -> Result<ProcessorWrapper<OtapPdata>, EngineError> {
        let mut node_config = NodeUserConfig::new_processor_config(PARTITION_PROCESSOR_URN);
        node_config.config = config;

        let telemetry_registry_handle = runtime.metrics_registry();
        let controller_context = ControllerContext::new(telemetry_registry_handle);
        let pipeline_context = controller_context.pipeline_context_with(
            "group_id".into(),
            "pipeline_id".into(),
            0,
            1,
            0,
        );
        let node_id = test_node("partition_processor");
        let pipeline_context = single_node_test_context(
            pipeline_context,
            &OTAP_PIPELINE_FACTORY,
            "partition_processor",
            &node_config,
        )?;
        let processor = create_partition_processor(
            pipeline_context,
            node_id,
            Arc::new(node_config),
            runtime.config(),
            &Capabilities::empty(),
        )
        .map_err(|config_err| EngineError::ConfigError(Box::new(config_err)))?;

        Ok(processor)
    }

    fn partition_operation_counts(
        telemetry_registry: &TelemetryRegistryHandle,
    ) -> Vec<(String, u64)> {
        let mut reported_operations = Vec::new();
        telemetry_registry.visit_current_metrics_with_item_attrs(
            |descriptor, _attributes, item_attributes, metrics| {
                if descriptor.name == "processor.partition" {
                    let outcome = item_attributes
                        .iter()
                        .find(|(key, _)| *key == "outcome")
                        .map(|(_, value)| *value)
                        .expect("partition operation outcome");
                    for (field, value) in metrics {
                        if field.name == "operations" {
                            reported_operations.push((outcome.to_string(), value.to_u64_lossy()));
                        }
                    }
                }
            },
            false,
        );
        reported_operations
    }

    /// Helper to send an Ack for a given context
    async fn send_ack(
        ctx: &mut TestContext<OtapPdata>,
        context: Context,
        signal_type: SignalType,
    ) -> Result<(), otel_arrow_dfe_engine::error::Error> {
        let ack = next_ack(AckMsg::new(OtapPdata::new(
            context,
            OtapPayload::empty(signal_type),
        )));
        let (_, ack) = ack.unwrap();
        ctx.process(Message::Control(NodeControlMsg::Ack(ack)))
            .await
    }

    /// Helper to send a non-permanent Nack for a given context
    async fn send_nack(
        ctx: &mut TestContext<OtapPdata>,
        context: Context,
        signal_type: SignalType,
        reason: &str,
        cause: NackCause,
    ) -> Result<(), otel_arrow_dfe_engine::error::Error> {
        let nack = next_nack(NackMsg::new_with_cause(
            reason,
            OtapPdata::new(context, OtapPayload::empty(signal_type)),
            cause,
        ));
        let (_, nack) = nack.unwrap();
        ctx.process(Message::Control(NodeControlMsg::Nack(nack)))
            .await
    }

    /// Helper to send a permanent Nack for a given context
    async fn send_permanent_nack(
        ctx: &mut TestContext<OtapPdata>,
        context: Context,
        signal_type: SignalType,
        reason: &str,
        cause: NackCause,
    ) -> Result<(), otel_arrow_dfe_engine::error::Error> {
        let nack = next_nack(NackMsg::new_permanent_with_cause(
            reason,
            OtapPdata::new(context, OtapPayload::empty(signal_type)),
            cause,
        ));
        let (_, nack) = nack.unwrap();
        ctx.process(Message::Control(NodeControlMsg::Nack(nack)))
            .await
    }

    /// Helper to create pdata with subscribers for testing Ack/Nack
    fn create_pdata_with_subscriber(
        otap_batch: OtapArrowRecords,
        interests: Interests,
        call_data_id: u64,
        node_id: usize,
    ) -> OtapPdata {
        OtapPdata::new_default(otap_batch.into()).test_subscribe_to(
            interests,
            TestCallData::new_with(call_data_id, 0).into(),
            node_id,
        )
    }

    /// Scenario: a subscribed log batch whose records carry three distinct
    /// partition values is partitioned, and every outbound partition is
    /// Acked.
    /// Guarantees: each output carries its partition value as a captured
    /// header and only its records, and the inbound batch is Acked once all
    /// outbound partitions are Acked.
    #[test]
    fn test_simple_partitioning() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let expression = "attributes[\"x\"]";
        let header_name = "partition-header";
        let processor = create_processor_with_config(
            serde_json::json!({
                "partition_by": { "opl_expression": expression },
                "partition_header_name": header_name,
            }),
            &runtime,
        )
        .unwrap();

        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let upstream_node_id = 999;

                let log_records = vec![
                    LogRecord::build()
                        .event_name("event0")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("0"))])
                        .finish(),
                    LogRecord::build()
                        .event_name("event1")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("1"))])
                        .finish(),
                    LogRecord::build()
                        .event_name("event2")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("0"))])
                        .finish(),
                    LogRecord::build()
                        .event_name("event3")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("2"))])
                        .finish(),
                ];

                let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(
                            InstrumentationScope::default(),
                            log_records.clone(),
                        )],
                    )],
                }));

                let pdata = create_pdata_with_subscriber(
                    otap_batch,
                    Interests::ACKS_OR_NACKS,
                    1,
                    upstream_node_id,
                );
                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                let mut out = ctx.drain_pdata().await.into_iter().collect::<VecDeque<_>>();
                assert_eq!(out.len(), 3);

                let expected = vec![
                    ("0", vec![log_records[0].clone(), log_records[2].clone()]),
                    ("1", vec![log_records[1].clone()]),
                    ("2", vec![log_records[3].clone()]),
                ];

                let mut outbound_contexts = Vec::with_capacity(3);

                for (partition_value, expected_log_records) in expected {
                    let emitted_batch = out.pop_front().unwrap();
                    let (context, payload) = emitted_batch.into_parts();
                    let headers = captured_headers(context.metadata()).unwrap();
                    let header = headers.find_by_name(header_name).next().unwrap();
                    assert_eq!(
                        header,
                        &transport_header(header_name, ValueKind::Text, partition_value.as_bytes())
                    );
                    outbound_contexts.push(context);

                    let proto_bytes = into_otlp(payload);
                    assert_eq!(
                        LogsData::decode(proto_bytes.as_bytes()).unwrap(),
                        LogsData {
                            resource_logs: vec![ResourceLogs::new(
                                Resource::default(),
                                vec![ScopeLogs::new(
                                    InstrumentationScope::default(),
                                    expected_log_records
                                )]
                            )]
                        }
                    )
                }

                // send the Acks and ensure we eventually get an Ack for the inbound context
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, mut pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                // first outbound partition Ack'd
                send_ack(&mut ctx, outbound_contexts.pop().unwrap(), SignalType::Logs)
                    .await
                    .unwrap();
                // no ack b/c not all outbound are ack'd
                assert!(pipeline_completion_rx.is_empty());

                // second outbound partition Ack'd
                send_ack(&mut ctx, outbound_contexts.pop().unwrap(), SignalType::Logs)
                    .await
                    .unwrap();
                // no ack b/c not all outbound are ack'd
                assert!(pipeline_completion_rx.is_empty());

                // final outbound partition ack'd
                send_ack(&mut ctx, outbound_contexts.pop().unwrap(), SignalType::Logs)
                    .await
                    .unwrap();

                // assert we finally receive an Ack for the inbound pdata
                let ack_msg = pipeline_completion_rx.recv().await.unwrap();
                match ack_msg {
                    PipelineCompletionMsg::DeliverAck { ack } => {
                        let (node_id, _ack) = next_ack(ack).expect("expected ack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                    }
                    other => {
                        panic!("got unexpected pipeline ctrl message {other:?}")
                    }
                };
            })
            .validate(|_ctx| async move {});
    }

    /// Scenario: A valid log batch is partitioned into a single output batch.
    /// Guarantees: The output is preserved and one successful partition operation is exported.
    #[test]
    fn test_single_partition() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let telemetry_registry = runtime.metrics_registry();
        let metrics_reporter = runtime.metrics_reporter();
        let expression = "attributes[\"x\"]";
        let header_name = "partition-header";
        let processor = create_processor_with_config(
            serde_json::json!({
                "partition_by": { "opl_expression": expression },
                "partition_header_name": header_name,
            }),
            &runtime,
        )
        .unwrap();

        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let log_records = vec![
                    LogRecord::build()
                        .event_name("event0")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("0"))])
                        .finish(),
                    LogRecord::build()
                        .event_name("event1")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("0"))])
                        .finish(),
                    LogRecord::build()
                        .event_name("event2")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("0"))])
                        .finish(),
                    LogRecord::build()
                        .event_name("event3")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("0"))])
                        .finish(),
                ];

                let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(
                            InstrumentationScope::default(),
                            log_records.clone(),
                        )],
                    )],
                }));

                let pdata = OtapPdata::new_default(otap_batch.into());
                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                let mut out = ctx.drain_pdata().await.into_iter().collect::<VecDeque<_>>();
                assert_eq!(out.len(), 1);

                let emitted_batch = out.pop_front().unwrap();
                let (context, payload) = emitted_batch.into_parts();
                let headers = captured_headers(context.metadata()).unwrap();
                let header = headers.find_by_name(header_name).next().unwrap();
                assert_eq!(
                    header,
                    &transport_header(header_name, ValueKind::Text, "0".as_bytes())
                );

                let proto_bytes = into_otlp(payload);
                assert_eq!(
                    LogsData::decode(proto_bytes.as_bytes()).unwrap(),
                    LogsData {
                        resource_logs: vec![ResourceLogs::new(
                            Resource::default(),
                            vec![ScopeLogs::new(
                                InstrumentationScope::default(),
                                log_records.clone()
                            )]
                        )]
                    }
                );

                ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                    metrics_reporter,
                }))
                .await
                .expect("collect partition metrics");
            })
            .validate(move |_ctx| async move {
                telemetry_registry
                    .flush_pending_metrics()
                    .await
                    .expect("flush pending partition metrics");

                assert_eq!(
                    partition_operation_counts(&telemetry_registry),
                    vec![("success".to_string(), 1)]
                );
            });
    }

    /// Scenario: batches where only some will be partitioned because of configured signal type
    /// Guarantees: only the selected batches are partitioned
    #[test]
    fn test_treats_non_configured_batch_types_as_passthrough() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let processor = create_processor_with_config(
            serde_json::json!({
                "partition_by": { "opl_expression": "instrumentation_scope.name" },
                "signal_type": "Logs",
                "partition_header_name": "partition-header",
            }),
            &runtime,
        )
        .expect("create partition processor");

        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let logs_batch = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![
                            ScopeLogs::new(
                                InstrumentationScope::build().name("scope1").finish(),
                                vec![LogRecord::build().event_name("hello1").finish()],
                            ),
                            ScopeLogs::new(
                                InstrumentationScope::build().name("scope2").finish(),
                                vec![LogRecord::build().event_name("hello2").finish()],
                            ),
                        ],
                    )],
                }));

                let metrics_batch = otlp_to_otap(&OtlpProtoMessage::Metrics(MetricsData {
                    resource_metrics: vec![ResourceMetrics::new(
                        Resource::default(),
                        vec![
                            ScopeMetrics::new(
                                InstrumentationScope::build().name("scope1").finish(),
                                vec![Metric::build().name("hello1").finish()],
                            ),
                            ScopeMetrics::new(
                                InstrumentationScope::build().name("scope2").finish(),
                                vec![Metric::build().name("hello2").finish()],
                            ),
                        ],
                    )],
                }));

                ctx.process(Message::PData(OtapPdata::new_default(logs_batch.into())))
                    .await
                    .unwrap();
                ctx.process(Message::PData(OtapPdata::new_default(metrics_batch.into())))
                    .await
                    .unwrap();

                let output_batches = ctx.drain_pdata().await;

                let mut logs_count = 0;
                let mut metrics_count = 0;
                for batch in output_batches {
                    match batch.signal_type() {
                        SignalType::Logs => logs_count += 1,
                        SignalType::Metrics => metrics_count += 1,
                        SignalType::Traces => panic!("unexpected signal type"),
                    }
                }

                assert_eq!(logs_count, 2);
                assert_eq!(metrics_count, 1);
            })
            .validate(move |_ctx| async move {})
    }

    /// Scenario: A partition expression divides by zero while processing a PData message.
    /// Guarantees: The processor returns an error and reports one failed partition operation.
    #[test]
    fn test_partition_error_reports_failure_outcome() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let telemetry_registry = runtime.metrics_registry();
        let metrics_reporter = runtime.metrics_reporter();
        let processor = create_processor_with_config(
            serde_json::json!({
                "partition_by": { "opl_expression": "severity_number / 0" },
                "signal_type": "Logs",
                "partition_header_name": "partition-header",
            }),
            &runtime,
        )
        .expect("create partition processor");

        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(
                            InstrumentationScope::default(),
                            vec![
                                LogRecord::build()
                                    .event_name("event0")
                                    .severity_number(1)
                                    .finish(),
                            ],
                        )],
                    )],
                }));

                let error = ctx
                    .process(Message::PData(OtapPdata::new_default(otap_batch.into())))
                    .await
                    .expect_err("partition expression should fail at runtime");
                assert!(
                    error.to_string().contains("Error partitioning batch"),
                    "unexpected partition error: {error}"
                );

                ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                    metrics_reporter,
                }))
                .await
                .expect("collect partition metrics");
            })
            .validate(move |_ctx| async move {
                telemetry_registry
                    .flush_pending_metrics()
                    .await
                    .expect("flush pending partition metrics");

                assert_eq!(
                    partition_operation_counts(&telemetry_registry),
                    vec![("failure".to_string(), 1)]
                );
            });
    }

    /// Scenario: partitioning an empty subscribed batch produces no partitions.
    /// Guarantees: the input is acknowledged without producing downstream pdata.
    #[test]
    fn test_empty_batch() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let expression = "attributes[\"x\"]";
        let header_name = "partition-header";
        let processor = create_processor_with_config(
            serde_json::json!({
                "partition_by": { "opl_expression": expression },
                "partition_header_name": header_name,
            }),
            &runtime,
        )
        .unwrap();

        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let upstream_node_id = 999;
                let pdata = create_pdata_with_subscriber(
                    OtapArrowRecords::Logs(Logs::default()),
                    Interests::ACKS_OR_NACKS,
                    1,
                    upstream_node_id,
                );

                // send the Acks and ensure we eventually get an Ack for the inbound context
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, mut pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                ctx.process(Message::PData(pdata)).await.unwrap();

                // nothing came out b/c there was no rows going in so there's no partitions
                let out = ctx.drain_pdata().await.into_iter().collect::<Vec<_>>();
                assert_eq!(out.len(), 0);

                // check we just Ack'd it
                // assert we finally receive an Ack for the inbound pdata
                let ack_msg = pipeline_completion_rx.recv().await.unwrap();
                match ack_msg {
                    PipelineCompletionMsg::DeliverAck { ack } => {
                        let (node_id, _ack) = next_ack(ack).expect("expected ack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                    }
                    other => {
                        panic!("got unexpected pipeline ctrl message {other:?}")
                    }
                };
            })
            .validate(|_ctx| async move {})
    }

    /// Scenario: inputs carrying a captured header (and, for the multi-
    /// partition input, a peer address and flow metrics) are partitioned
    /// into several outputs and into a single output.
    /// Guarantees: every output keeps the captured header and peer address
    /// next to the added partition header, and the flow compute counter is
    /// split in proportion to each output's size.
    #[test]
    fn test_preserves_existing_context_including_headers() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let expression = "attributes[\"x\"]";
        let header_name = "partition-header";
        let processor = create_processor_with_config(
            serde_json::json!({
                "partition_by": { "opl_expression": expression },
                "partition_header_name": header_name,
            }),
            &runtime,
        )
        .unwrap();

        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let log_records = vec![
                    LogRecord::build()
                        .event_name("event0")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("0"))])
                        .finish(),
                    LogRecord::build()
                        .event_name("event1")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("1"))])
                        .finish(),
                    LogRecord::build()
                        .event_name("event2")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("0"))])
                        .finish(),
                    LogRecord::build()
                        .event_name("event3")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("2"))])
                        .finish(),
                ];

                let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(
                            InstrumentationScope::default(),
                            log_records.clone(),
                        )],
                    )],
                }));

                let mut headers = TransportHeaders::new();
                headers.push(TransportHeader::captured(
                    context_name("h1"),
                    "header1",
                    true,
                    ValueKind::Text,
                    "hello world".as_bytes(),
                ));
                let metadata = ContextFixture::builder()
                    .capture(&headers)
                    .compile_standalone()
                    .form_captured(&headers, Some("10.0.0.1:5005".parse().unwrap()));
                let mut pdata = OtapPdata::new(Context::default(), OtapPayload::from(otap_batch))
                    .with_metadata(metadata);
                pdata.start_flow_metric();
                pdata.add_flow_compute(8);
                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                for mut out in ctx.drain_pdata().await {
                    let flow_counter = out.take_flow_compute();
                    let (context, _) = out.into_parts();
                    let headers = captured_headers(context.metadata()).unwrap();
                    assert!(headers.find_by_name("h1").next().is_some());
                    assert_eq!(
                        peer(context.metadata()),
                        Some("10.0.0.1:5005".parse().unwrap())
                    );

                    // assert the flow counter is distributed outbound batches in proportion
                    // to their size relative to the input
                    let partition_header = headers.find_by_name(header_name).next().unwrap();
                    if partition_header.value.bytes == b"0" {
                        assert_eq!(flow_counter, Some(4));
                    }
                    if partition_header.value.bytes == b"1" {
                        assert_eq!(flow_counter, Some(2));
                    }
                    if partition_header.value.bytes == b"2" {
                        assert_eq!(flow_counter, Some(2));
                    }
                }

                // assert headers also preserved for a single partition batch
                let log_records = vec![
                    LogRecord::build()
                        .event_name("event0")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("1"))])
                        .finish(),
                    LogRecord::build()
                        .event_name("event1")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("1"))])
                        .finish(),
                ];
                let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(
                            InstrumentationScope::default(),
                            log_records.clone(),
                        )],
                    )],
                }));
                let mut headers = TransportHeaders::new();
                headers.push(TransportHeader::captured(
                    context_name("h1"),
                    "header1",
                    true,
                    ValueKind::Text,
                    "hello world".as_bytes(),
                ));
                let pdata = OtapPdata::new(Context::default(), OtapPayload::from(otap_batch))
                    .with_metadata(headers_metadata(&headers));
                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");
                let out = ctx.drain_pdata().await.into_iter().collect::<Vec<_>>();
                assert_eq!(out.len(), 1);
                let out = out.into_iter().next().unwrap();
                let (context, _) = out.into_parts();
                let headers = captured_headers(context.metadata()).unwrap();
                assert!(headers.find_by_name("h1").next().is_some());
            })
            .validate(|_ctx| async move {})
    }

    /// Scenario: One partition is ACK'd and another is NACK'd transiently.
    /// Guarantees: The inbound batch is NACK'd permanently because some data was consumed.
    #[test]
    fn test_partitioned_outbound_nack_causes_inbound_to_be_nackd() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let expression = "attributes[\"x\"]";
        let header_name = "partition-header";
        let processor = create_processor_with_config(
            serde_json::json!({
                "partition_by": { "opl_expression": expression },
                "partition_header_name": header_name,
            }),
            &runtime,
        )
        .unwrap();

        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let upstream_node_id = 999;

                let log_records = vec![
                    LogRecord::build()
                        .event_name("event0")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("0"))])
                        .finish(),
                    LogRecord::build()
                        .event_name("event1")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("1"))])
                        .finish(),
                ];

                let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(
                            InstrumentationScope::default(),
                            log_records.clone(),
                        )],
                    )],
                }));

                let pdata = create_pdata_with_subscriber(
                    otap_batch,
                    Interests::ACKS_OR_NACKS,
                    1,
                    upstream_node_id,
                );
                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                let out = ctx.drain_pdata().await.into_iter().collect::<Vec<_>>();
                assert_eq!(out.len(), 2);

                let mut outbound_contexts = out
                    .into_iter()
                    .map(|pdata| {
                        let (context, _) = pdata.into_parts();
                        context
                    })
                    .collect::<Vec<_>>();

                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, mut pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                send_ack(&mut ctx, outbound_contexts.pop().unwrap(), SignalType::Logs)
                    .await
                    .unwrap();
                assert!(pipeline_completion_rx.is_empty());

                send_nack(
                    &mut ctx,
                    outbound_contexts.pop().unwrap(),
                    SignalType::Logs,
                    "error happened",
                    NackCause::Refused,
                )
                .await
                .unwrap();

                let completion = pipeline_completion_rx.recv().await.unwrap();
                match completion {
                    PipelineCompletionMsg::DeliverNack { nack } => {
                        let (node_id, nack) = next_nack(nack).expect("expected nack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                        assert!(
                            nack.permanent,
                            "nack should be permanent when any downstream partition was ACK'd"
                        );
                        assert_eq!(nack.reason, "error happened");
                        assert_eq!(nack.cause, NackCause::Refused);
                    }
                    other => {
                        panic!("got unexpected pipeline ctrl message {other:?}")
                    }
                };
            })
            .validate(|_ctx| async move {})
    }

    /// Scenario: Every partition is NACK'd transiently and the upstream subscriber requests data.
    /// Guarantees: The inbound Nack remains transient and includes the original inbound payload.
    #[test]
    fn test_partitioned_all_transient_nacks_preserve_payload() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let expression = "attributes[\"x\"]";
        let processor = create_processor_with_config(
            serde_json::json!({
                "partition_by": { "opl_expression": expression },
                "partition_header_name": "partition-header",
            }),
            &runtime,
        )
        .unwrap();

        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let upstream_node_id = 999;
                let log_records = vec![
                    LogRecord::build()
                        .event_name("event0")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("0"))])
                        .finish(),
                    LogRecord::build()
                        .event_name("event1")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("1"))])
                        .finish(),
                ];
                let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(InstrumentationScope::default(), log_records)],
                    )],
                }));
                let expected_num_items = OtapPayload::from(otap_batch.clone()).num_items();
                let pdata = create_pdata_with_subscriber(
                    otap_batch,
                    Interests::NACKS | Interests::RETURN_DATA,
                    1,
                    upstream_node_id,
                );

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                let out = ctx.drain_pdata().await.into_iter().collect::<Vec<_>>();
                assert_eq!(out.len(), 2);
                let mut outbound_contexts = out
                    .into_iter()
                    .map(|pdata| pdata.into_parts().0)
                    .collect::<Vec<_>>();

                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, mut pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                send_nack(
                    &mut ctx,
                    outbound_contexts.pop().unwrap(),
                    SignalType::Logs,
                    "first transient error",
                    NackCause::Refused,
                )
                .await
                .unwrap();
                assert!(pipeline_completion_rx.is_empty());

                send_nack(
                    &mut ctx,
                    outbound_contexts.pop().unwrap(),
                    SignalType::Logs,
                    "second transient error",
                    NackCause::NodeShutdown,
                )
                .await
                .unwrap();

                let completion = pipeline_completion_rx.recv().await.unwrap();
                match completion {
                    PipelineCompletionMsg::DeliverNack { nack } => {
                        let (node_id, mut nack) =
                            next_nack(nack).expect("expected nack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                        assert!(
                            !nack.permanent,
                            "nack should remain transient when all downstream nacks are transient"
                        );
                        assert_eq!(nack.reason, "first transient error");
                        assert_eq!(nack.cause, NackCause::Refused);
                        assert_eq!(
                            nack.refused.num_items(),
                            expected_num_items,
                            "nack should preserve the original payload when RETURN_DATA is set"
                        );
                    }
                    other => panic!("expected DeliverNack, got {other:?}"),
                }
            })
            .validate(|_ctx| async move {})
    }

    /// Scenario: A partition is NACK'd transiently and another partition is NACK'd permanently.
    /// Guarantees: The inbound Nack is permanent because not every downstream Nack was transient.
    #[test]
    fn test_partitioned_permanent_nack_makes_inbound_permanent() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let expression = "attributes[\"x\"]";
        let processor = create_processor_with_config(
            serde_json::json!({
                "partition_by": { "opl_expression": expression },
                "partition_header_name": "partition-header",
            }),
            &runtime,
        )
        .unwrap();

        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let upstream_node_id = 999;
                let log_records = vec![
                    LogRecord::build()
                        .event_name("event0")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("0"))])
                        .finish(),
                    LogRecord::build()
                        .event_name("event1")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("1"))])
                        .finish(),
                ];
                let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(InstrumentationScope::default(), log_records)],
                    )],
                }));
                let pdata =
                    create_pdata_with_subscriber(otap_batch, Interests::NACKS, 1, upstream_node_id);

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                let out = ctx.drain_pdata().await.into_iter().collect::<Vec<_>>();
                assert_eq!(out.len(), 2);
                let mut outbound_contexts = out
                    .into_iter()
                    .map(|pdata| pdata.into_parts().0)
                    .collect::<Vec<_>>();

                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, mut pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                send_nack(
                    &mut ctx,
                    outbound_contexts.pop().unwrap(),
                    SignalType::Logs,
                    "transient error",
                    NackCause::Refused,
                )
                .await
                .unwrap();
                assert!(pipeline_completion_rx.is_empty());

                send_permanent_nack(
                    &mut ctx,
                    outbound_contexts.pop().unwrap(),
                    SignalType::Logs,
                    "permanent error",
                    NackCause::NodeShutdown,
                )
                .await
                .unwrap();

                let completion = pipeline_completion_rx.recv().await.unwrap();
                match completion {
                    PipelineCompletionMsg::DeliverNack { nack } => {
                        let (node_id, nack) = next_nack(nack).expect("expected nack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                        assert!(
                            nack.permanent,
                            "nack should be permanent when any downstream nack is permanent"
                        );
                        assert_eq!(nack.reason, "transient error");
                        assert_eq!(nack.cause, NackCause::Refused);
                    }
                    other => panic!("expected DeliverNack, got {other:?}"),
                }
            })
            .validate(|_ctx| async move {})
    }

    #[test]
    fn test_partition_value_to_transport_header_to_bytes_lossy() {
        let header_name = context_name("partition");
        let strategy = PartitionValueSerializeStrategy::ToBytesLossy {
            text_as_binary_header: false,
        };

        let header = partition_value_to_transport_header(
            &header_name,
            &strategy,
            PartitionValue::String("test".to_string()),
        );
        assert_eq!(
            header,
            transport_header(&header_name, ValueKind::Text, "test".as_bytes())
        );

        // ensure we also encode as Binary if configured ...
        let header = partition_value_to_transport_header(
            &header_name,
            &PartitionValueSerializeStrategy::ToBytesLossy {
                text_as_binary_header: true,
            },
            PartitionValue::String("test".to_string()),
        );
        assert_eq!(
            header,
            TransportHeader::binary(header_name.clone(), "test".as_bytes().to_vec())
        );

        // check other header types ...

        let header =
            partition_value_to_transport_header(&header_name, &strategy, PartitionValue::Int(514));
        assert_eq!(
            header,
            transport_header(&header_name, ValueKind::Binary, 514i64.to_le_bytes())
        );

        let header = partition_value_to_transport_header(
            &header_name,
            &strategy,
            PartitionValue::Float(14.7),
        );
        assert_eq!(
            header,
            transport_header(&header_name, ValueKind::Binary, 14.7f64.to_le_bytes())
        );

        let header = partition_value_to_transport_header(
            &header_name,
            &strategy,
            PartitionValue::Boolean(true),
        );
        assert_eq!(
            header,
            transport_header(&header_name, ValueKind::Binary, [1])
        );

        let header = partition_value_to_transport_header(
            &header_name,
            &strategy,
            PartitionValue::Boolean(false),
        );
        assert_eq!(
            header,
            transport_header(&header_name, ValueKind::Binary, [0])
        );

        let header = partition_value_to_transport_header(
            &header_name,
            &strategy,
            PartitionValue::Binary(vec![4, 1, 8]),
        );
        assert_eq!(
            header,
            transport_header(&header_name, ValueKind::Binary, [4, 1, 8])
        );

        let header =
            partition_value_to_transport_header(&header_name, &strategy, PartitionValue::Null);
        assert_eq!(
            header,
            transport_header(&header_name, ValueKind::Binary, [])
        );
    }

    #[test]
    fn test_partition_value_to_transport_header_json() {
        let header_name = context_name("partition");
        let strategy = PartitionValueSerializeStrategy::Json;

        let header = partition_value_to_transport_header(
            &header_name,
            &strategy,
            PartitionValue::String("test".to_string()),
        );
        assert_eq!(
            header,
            transport_header(&header_name, ValueKind::Text, "\"test\"".as_bytes())
        );

        let header =
            partition_value_to_transport_header(&header_name, &strategy, PartitionValue::Int(514));
        assert_eq!(
            header,
            transport_header(&header_name, ValueKind::Text, "514".as_bytes())
        );

        let header = partition_value_to_transport_header(
            &header_name,
            &strategy,
            PartitionValue::Float(14.7),
        );
        assert_eq!(
            header,
            transport_header(&header_name, ValueKind::Text, "14.7".as_bytes())
        );

        let header = partition_value_to_transport_header(
            &header_name,
            &strategy,
            PartitionValue::Boolean(true),
        );
        assert_eq!(
            header,
            transport_header(&header_name, ValueKind::Text, "true".as_bytes())
        );

        let header = partition_value_to_transport_header(
            &header_name,
            &strategy,
            PartitionValue::Boolean(false),
        );
        assert_eq!(
            header,
            transport_header(&header_name, ValueKind::Text, "false".as_bytes())
        );

        let header = partition_value_to_transport_header(
            &header_name,
            &strategy,
            PartitionValue::Binary(vec![4, 1, 8]),
        );
        assert_eq!(
            header,
            transport_header(&header_name, ValueKind::Text, "[4,1,8]".as_bytes())
        );

        let header =
            partition_value_to_transport_header(&header_name, &strategy, PartitionValue::Null);
        assert_eq!(
            header,
            transport_header(&header_name, ValueKind::Text, "null".as_bytes())
        );
    }

    /// When the outbound slot limit is exhausted mid-way through emitting partitions,
    /// the processor should:
    /// 1. Return an error containing "outbound slots not available"
    /// 2. Still have sent the partitions that were emitted before the failure
    /// 3. When those already-emitted outbound batches are Ack'd, Nack the inbound with
    ///    reason "insufficient outbound slots for partitions"
    #[test]
    fn test_full_outbound_slots_some_partitions_already_emitted() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let expression = "attributes[\"x\"]";
        let header_name = "partition-header";

        // only 1 outbound slot -- but a batch producing 3 partitions needs 3
        let processor = create_processor_with_config(
            serde_json::json!({
                "partition_by": { "opl_expression": expression },
                "partition_header_name": header_name,
                "outbound_request_limit": 1,
            }),
            &runtime,
        )
        .unwrap();

        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let upstream_node_id = 999;

                // 3 distinct partition values -> 3 partitions
                let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(
                            InstrumentationScope::default(),
                            vec![
                                LogRecord::build()
                                    .event_name("e0")
                                    .attributes(vec![KeyValue::new("x", AnyValue::new_string("0"))])
                                    .finish(),
                                LogRecord::build()
                                    .event_name("e1")
                                    .attributes(vec![KeyValue::new("x", AnyValue::new_string("1"))])
                                    .finish(),
                                LogRecord::build()
                                    .event_name("e2")
                                    .attributes(vec![KeyValue::new("x", AnyValue::new_string("2"))])
                                    .finish(),
                            ],
                        )],
                    )],
                }));

                let pdata = create_pdata_with_subscriber(
                    otap_batch,
                    Interests::ACKS_OR_NACKS,
                    1,
                    upstream_node_id,
                );

                // process should fail because the 2nd partition can't allocate an outbound slot
                let err = ctx
                    .process(Message::PData(pdata))
                    .await
                    .expect_err("should fail when outbound slots exhausted");
                assert!(
                    err.to_string().contains("outbound slots not available"),
                    "unexpected error: {err}",
                );

                // the first partition should still have been sent
                let out = ctx.drain_pdata().await;
                assert_eq!(out.len(), 1, "first partition should have been emitted");
                let (outbound_context, _) = out.into_iter().next().unwrap().into_parts();

                // set up pipeline completion channel to observe Ack/Nack delivery
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, mut pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                // Ack the single emitted outbound -- should trigger a Nack for the inbound
                // because some partitions were not emitted
                send_ack(&mut ctx, outbound_context, SignalType::Logs)
                    .await
                    .unwrap();

                let completion_msg = pipeline_completion_rx.recv().await.unwrap();
                match completion_msg {
                    PipelineCompletionMsg::DeliverNack { nack } => {
                        let (node_id, nack) = next_nack(nack).expect("expected nack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                        assert_eq!(nack.reason, "insufficient outbound slots for partitions",);
                    }
                    other => panic!("expected DeliverNack, got {other:?}"),
                };
            })
            .validate(|_ctx| async move {});
    }

    /// When outbound slots are already fully consumed from a prior batch, the next batch's
    /// very first outbound allocation fails (outbound_emitted_subscribed == 0). In this case
    /// the processor should clear the inbound slot it just allocated, return an error, and
    /// not leak the inbound slot so that subsequent batches can succeed once slots are freed.
    #[test]
    fn test_full_outbound_slots_no_partitions_emitted() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let expression = "attributes[\"x\"]";
        let header_name = "partition-header";

        // 2 outbound slots -- the first batch (2 partitions) will fill them
        let processor = create_processor_with_config(
            serde_json::json!({
                "partition_by": { "opl_expression": expression },
                "partition_header_name": header_name,
                "inbound_request_limit": 2,
                "outbound_request_limit": 2,
            }),
            &runtime,
        )
        .unwrap();

        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let upstream_node_id = 999;

                // 2 distinct partition values -> 2 partitions -> fills 2 outbound slots
                let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(
                            InstrumentationScope::default(),
                            vec![
                                LogRecord::build()
                                    .event_name("e0")
                                    .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                                    .finish(),
                                LogRecord::build()
                                    .event_name("e1")
                                    .attributes(vec![KeyValue::new("x", AnyValue::new_string("b"))])
                                    .finish(),
                            ],
                        )],
                    )],
                }));

                let pdata = create_pdata_with_subscriber(
                    otap_batch.clone(),
                    Interests::ACKS_OR_NACKS,
                    1,
                    upstream_node_id,
                );

                // first batch succeeds and fills both outbound slots
                ctx.process(Message::PData(pdata)).await.unwrap();
                let first_batch_out = ctx.drain_pdata().await;
                assert_eq!(first_batch_out.len(), 2);

                // second batch -- outbound slots are full, first insert_outbound fails immediately
                let pdata2 = create_pdata_with_subscriber(
                    otap_batch.clone(),
                    Interests::ACKS_OR_NACKS,
                    2,
                    upstream_node_id,
                );
                let err = ctx
                    .process(Message::PData(pdata2))
                    .await
                    .expect_err("should fail when outbound slots full");
                assert!(
                    err.to_string().contains("outbound slots not available"),
                    "unexpected error: {err}",
                );

                // nothing new was emitted
                assert!(ctx.drain_pdata().await.is_empty());

                // now Ack the first batch's outbounds to free the slots
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, _pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                for out in first_batch_out {
                    let (outbound_ctx, _) = out.into_parts();
                    send_ack(&mut ctx, outbound_ctx, SignalType::Logs)
                        .await
                        .unwrap();
                }

                // a new batch should now succeed -- verifying the inbound slot from the failed
                // second batch was properly cleaned up (not leaked)
                let pdata3 = create_pdata_with_subscriber(
                    otap_batch,
                    Interests::ACKS_OR_NACKS,
                    3,
                    upstream_node_id,
                );
                ctx.process(Message::PData(pdata3))
                    .await
                    .expect("should succeed after slots freed");

                let out = ctx.drain_pdata().await;
                assert_eq!(out.len(), 2, "third batch should produce 2 partitions");
            })
            .validate(|_ctx| async move {});
    }

    /// When the inbound slot limit is exhausted, the processor should return an error.
    /// After the outstanding inbound is cleared (via Ack'ing its outbounds), new batches
    /// should succeed.
    #[test]
    fn test_full_inbound_slots() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let expression = "attributes[\"x\"]";
        let header_name = "partition-header";

        // 1 inbound slot, plenty of outbound
        let processor = create_processor_with_config(
            serde_json::json!({
                "partition_by": { "opl_expression": expression },
                "partition_header_name": header_name,
                "inbound_request_limit": 1,
                "outbound_request_limit": 10,
            }),
            &runtime,
        )
        .unwrap();

        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let upstream_node_id = 999;

                // 2 distinct partition values -> 2 partitions (triggers the multi-partition path
                // which is the only path that allocates inbound slots)
                let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(
                            InstrumentationScope::default(),
                            vec![
                                LogRecord::build()
                                    .event_name("e0")
                                    .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                                    .finish(),
                                LogRecord::build()
                                    .event_name("e1")
                                    .attributes(vec![KeyValue::new("x", AnyValue::new_string("b"))])
                                    .finish(),
                            ],
                        )],
                    )],
                }));

                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, _pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                // first batch fills the single inbound slot
                let pdata1 = create_pdata_with_subscriber(
                    otap_batch.clone(),
                    Interests::ACKS_OR_NACKS,
                    1,
                    upstream_node_id,
                );
                ctx.process(Message::PData(pdata1)).await.unwrap();

                // second batch should fail because the inbound slot is occupied
                let pdata2 = create_pdata_with_subscriber(
                    otap_batch.clone(),
                    Interests::ACKS_OR_NACKS,
                    2,
                    upstream_node_id,
                );
                let err = ctx
                    .process(Message::PData(pdata2))
                    .await
                    .expect_err("should fail when inbound slots full");
                assert!(
                    err.to_string().contains("inbound slots not available"),
                    "unexpected error: {err}",
                );

                // Ack the first batch's outbounds to free the inbound slot
                let first_batch_out = ctx.drain_pdata().await;
                assert_eq!(first_batch_out.len(), 2);

                for out in first_batch_out {
                    let (outbound_ctx, _) = out.into_parts();
                    send_ack(&mut ctx, outbound_ctx, SignalType::Logs)
                        .await
                        .unwrap();
                }

                // now a new batch should succeed
                let pdata3 = create_pdata_with_subscriber(
                    otap_batch.clone(),
                    Interests::ACKS_OR_NACKS,
                    3,
                    upstream_node_id,
                );
                ctx.process(Message::PData(pdata3))
                    .await
                    .expect("should succeed after inbound slot freed");

                // verify the batch was processed
                let out = ctx.drain_pdata().await;
                assert_eq!(out.len(), 2, "third batch should produce 2 partitions");

                // and the inbound slot is full again
                let pdata4 = create_pdata_with_subscriber(
                    otap_batch,
                    Interests::ACKS_OR_NACKS,
                    4,
                    upstream_node_id,
                );
                let err = ctx
                    .process(Message::PData(pdata4))
                    .await
                    .expect_err("should fail again when inbound slot re-filled");
                assert!(
                    err.to_string().contains("inbound slots not available"),
                    "unexpected error: {err}",
                );
            })
            .validate(|_ctx| async move {});
    }

    /// Scenario: a partition processor has an output header.
    /// Guarantees: its factory declares an edit adding the output name.
    #[test]
    fn partition_declaration_names_output() {
        let config = serde_json::json!({
            "partition_by": { "opl_expression": "name" },
            "partition_header_name": "x-partition"
        });
        let config: Config = serde_json::from_value(config).unwrap();
        let decls = config.context_declarations().unwrap();
        assert_eq!(decls.len(), 1);
        assert_eq!(
            decls.iter().next().expect("one declaration"),
            &ContextDeclaration::Edits {
                actions: Box::new([ContextAction::Add {
                    entry: context_name("x-partition"),
                }]),
            }
        );
    }

    /// Partition node id in the propagating-partitions fixture.
    const SHARD_PARTITION_NODE: &str = "partition";

    /// Helper: Compiles the RFC "propagating partitions" pipeline. Arrival
    /// captures `captured`; the `shard` composite reads the client's
    /// `x-tenant` and the partition's `k8s-ns`; the partition node adds
    /// `k8s-ns`; and an exporter propagates both `shard` members.
    fn shard_fixture(captured: &TransportHeaders, partition: &NodeUserConfig) -> ContextFixture {
        ContextFixture::builder()
            .capture(captured)
            .policy(
                "context",
                serde_json::json!({
                    "entries": {
                        "shard": [
                            { "type": "transport_header", "name": "x-tenant", "store_as": "tenant" },
                            { "type": "transport_header", "name": "k8s-ns", "store_as": "namespace" }
                        ]
                    }
                }),
            )
            .node(
                SHARD_PARTITION_NODE,
                serde_json::to_value(partition).expect("serializable partition config"),
            )
            .sink(
                "export",
                serde_json::json!({
                    "default": {
                        "selector": { "type": "named", "named": ["shard:tenant", "shard:namespace"] }
                    }
                }),
            )
            .compile(&OTAP_PIPELINE_FACTORY)
    }

    /// One partition output of a `shard_fixture` pipeline.
    struct ShardOutput {
        /// The output's `shard:namespace` value.
        namespace: String,
        /// The output context.
        context: Context,
        /// Headers the exporter sends for this output, as `name: value`.
        exported: Vec<String>,
    }

    /// Helper: Partitions logs by their `ns` attribute in a `shard_fixture`
    /// pipeline whose arrival captured `client` headers, and returns the
    /// outputs ordered by namespace.
    fn partition_shard_logs(client: TransportHeaders) -> Vec<ShardOutput> {
        let runtime = TestRuntime::<OtapPdata>::new();
        let mut node_config = NodeUserConfig::new_processor_config(PARTITION_PROCESSOR_URN);
        node_config.config = serde_json::json!({
            "partition_by": { "opl_expression": "attributes[\"ns\"]" },
            "partition_header_name": "k8s-ns",
        });
        let fixture = shard_fixture(&client, &node_config);
        let processor = create_partition_processor(
            fixture.node_context(SHARD_PARTITION_NODE),
            test_node(SHARD_PARTITION_NODE),
            Arc::new(node_config),
            runtime.config(),
            &Capabilities::empty(),
        )
        .expect("partition processor");
        let metadata = fixture.form_captured(&client, None);

        let outputs = Rc::new(RefCell::new(Vec::new()));
        let collected = Rc::clone(&outputs);
        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let log_records = ["ns-a", "ns-b", "ns-a"]
                    .into_iter()
                    .map(|ns| {
                        LogRecord::build()
                            .attributes(vec![KeyValue::new("ns", AnyValue::new_string(ns))])
                            .finish()
                    })
                    .collect::<Vec<_>>();
                let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(InstrumentationScope::default(), log_records)],
                    )],
                }));
                let pdata = OtapPdata::new(Context::default(), OtapPayload::from(otap_batch))
                    .with_metadata(metadata);
                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");
                for out in ctx.drain_pdata().await {
                    let (context, _) = out.into_parts();
                    let namespace = materialized_member(context.metadata(), "shard", "namespace")
                        .expect("shard namespace member")
                        .values[0]
                        .as_str()
                        .expect("text namespace")
                        .to_owned();
                    collected.borrow_mut().push((namespace, context));
                }
            })
            .validate(|_ctx| async move {});
        let bindings = fixture.node_bindings("export");
        let sink = bindings.sink().expect("exporter propagates headers");
        let mut outputs = outputs
            .take()
            .into_iter()
            .map(|(namespace, context): (String, Context)| {
                let mut exported = Vec::new();
                sink.propagate(context.metadata(), |value| {
                    exported.push(format!(
                        "{}: {}",
                        value.wire_name,
                        String::from_utf8_lossy(value.bytes)
                    ));
                })
                .expect("exporter reads the output context");
                ShardOutput {
                    namespace,
                    context,
                    exported,
                }
            })
            .collect::<Vec<_>>();
        outputs.sort_by(|left, right| left.namespace.cmp(&right.namespace));
        outputs
    }

    /// Helper: Returns the text values of every captured header named `name`,
    /// compared ASCII case-insensitively.
    fn header_values(context: &Context, name: &str) -> Vec<String> {
        captured_headers(context.metadata())
            .map(|headers| {
                headers
                    .iter()
                    .filter(|header| header.name.as_str().eq_ignore_ascii_case(name))
                    .map(|header| String::from_utf8(header.value.bytes.to_vec()).unwrap())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Helper: Returns the text values of `shard` member `member`.
    fn shard_member(context: &Context, member: &str) -> Vec<String> {
        materialized_member(context.metadata(), "shard", member)
            .map(|values| {
                values
                    .values
                    .iter()
                    .map(|value| value.as_str().expect("text member").to_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Scenario: the RFC "propagating partitions" example. A client sends
    /// `x-tenant: acme` and no `k8s-ns`; the `shard` composite reads both
    /// headers and is absent at arrival; the partition node adds `k8s-ns`.
    /// Guarantees: every partition output carries `x-tenant: acme`, exactly
    /// its own `k8s-ns` value, and a present `shard` composite holding both
    /// members, which the exporter sends as both headers.
    #[test]
    fn partition_header_makes_dependent_composite_present() {
        let mut client = TransportHeaders::new();
        client.push(transport_header(
            "x-tenant",
            ValueKind::Text,
            b"acme".to_vec(),
        ));

        let outputs = partition_shard_logs(client);

        let namespaces: Vec<&str> = outputs.iter().map(|out| out.namespace.as_str()).collect();
        assert_eq!(namespaces, ["ns-a", "ns-b"]);
        for out in &outputs {
            let namespace = out.namespace.as_str();
            assert_eq!(header_values(&out.context, "x-tenant"), ["acme"]);
            assert_eq!(header_values(&out.context, "k8s-ns"), [namespace]);
            assert_eq!(shard_member(&out.context, "tenant"), ["acme"]);
            assert_eq!(shard_member(&out.context, "namespace"), [namespace]);
            assert_eq!(
                out.exported,
                ["x-tenant: acme".to_owned(), format!("k8s-ns: {namespace}")]
            );
        }
    }

    /// Scenario: a client sends `x-tenant: acme` and its own `K8s-Ns:
    /// client` (different case), so `shard` is present at arrival with the
    /// client's namespace; the partition node adds `k8s-ns`.
    /// Guarantees: the partition value replaces the client's header rather
    /// than being appended next to it, `shard` is updated to read only the
    /// partition value, and the exporter sends only the partition value.
    #[test]
    fn partition_header_replaces_client_header() {
        let mut client = TransportHeaders::new();
        client.push(transport_header(
            "x-tenant",
            ValueKind::Text,
            b"acme".to_vec(),
        ));
        client.push(TransportHeader::captured(
            context_name("k8s-ns"),
            "K8s-Ns",
            true,
            ValueKind::Text,
            b"client".to_vec(),
        ));

        let outputs = partition_shard_logs(client);

        let namespaces: Vec<&str> = outputs.iter().map(|out| out.namespace.as_str()).collect();
        assert_eq!(namespaces, ["ns-a", "ns-b"]);
        for out in &outputs {
            let namespace = out.namespace.as_str();
            assert_eq!(header_values(&out.context, "k8s-ns"), [namespace]);
            assert_eq!(shard_member(&out.context, "tenant"), ["acme"]);
            assert_eq!(shard_member(&out.context, "namespace"), [namespace]);
            assert_eq!(
                out.exported,
                ["x-tenant: acme".to_owned(), format!("k8s-ns: {namespace}")]
            );
        }
    }

    /// Scenario: the config partition expression references a field that is not valid for the
    /// configured signal type
    /// Guarantees: an error is returned when validating the config which explains the problem.
    #[test]
    fn test_invalid_field_name_is_config_error() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let config = serde_json::json!({
            "partition_by": { "opl_expression": "name" },
            "partition_header_name": "x-partition",
            "signal_type": "Logs"
        });

        let Err(error) = create_processor_with_config(config, &runtime) else {
            panic!("expected error, got Ok")
        };
        let error_message = error.to_string();
        assert!(
            error_message.contains("unknown field name for signal type Single"),
            "unexpected error {}",
            error_message
        )
    }
}
