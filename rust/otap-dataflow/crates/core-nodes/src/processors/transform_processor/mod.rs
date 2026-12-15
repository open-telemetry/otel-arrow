// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Transform Processor for OTAP pipelines.
//!
//! This processor performs transformations on the OTAP batches using the
//! [`otel_arrow_dfe_query_engine`] crate.
//!
//! Note: this processor and the query engine that it uses are still under active development.
//! The configuration may change in the future and support for various transformation query is
//! still being developed.
//!
//! ToDo: Detect unsupported pipelines at config time instead of run time.
//!
//! # Ack/Nack behaviour
//!
//! Some transformations may split the batch into multiple outbound batches (notably when the
//! `route_to` operator is used in the query). When this happens, a new context will be created for
//! the outbound batches, and this component will subscribe to Acks/Nacks on these outbound
//! contexts. Once all outbound contexts have been Ack'd or Nack'd, this component will then
//! produce an Ack or Nack for the inbound context.
//!
//! The rules by which it creates this Ack/Nack for the inbound context are as follows:
//!
//! If all outbound contexts were Ack'd, this component will produce an Ack.
//!
//! Otherwise, (when at least one outbound context was NAck'd). The Nack reason will be the first
//! error received from the Nack of any Nack'd outbound batch.
//!
//! This Nack will be non-permanent ONLY if all the outbound contexts were Nack'd with
//! `permanent=false` (e.g. if all the downstream errors were transient). It has this behaviour to
//! avoid a) having the data retried in the case of a permanent downstream error and b) replaying
//! data that has already been Ack'd. This means *a transient downstream error will not necessarily
//! cause the batch to be retried*, and it may be considered good practice to put any retry
//! processors downstream of this component.
//!

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = TRANSFORM_PROCESSOR_URN,
    target = "otel.processor.transform",
);

use std::sync::Arc;

use async_trait::async_trait;
use linkme::distributed_slice;

use otel_arrow_contrib_data_engine_kql_parser::{KqlParser, Parser};
use otel_arrow_dfe_config::{SignalType, error::Error as ConfigError, node::NodeUserConfig};
use otel_arrow_dfe_engine::{
    ConsumerEffectHandlerExtension, Interests, MessageSourceLocalEffectHandlerExtension,
    ProcessorFactory, ProducerEffectHandlerExtension,
    config::ProcessorConfig,
    context::PipelineContext,
    control::{AckMsg, NackCause, NackMsg, NodeControlMsg},
    error::{Error as EngineError, ProcessorErrorKind},
    local::processor::{EffectHandler, Processor},
    message::Message,
    node::NodeId,
    pdata_context::ContextDeclarationProvider,
    processor::{FlowMetricHook, ProcessorRuntimeRequirements, ProcessorWrapper},
};
use otel_arrow_dfe_otap::{
    OTAP_PROCESSOR_FACTORIES,
    accessory::{
        context::split_contexts::{Contexts, OutboundError},
        slots::Key,
    },
    pdata::{OtapPdata, PdataDelivery, PdataEffectHandlerExtension},
};
#[cfg(test)]
use otel_arrow_dfe_pdata::TryIntoWithOptions;
use otel_arrow_dfe_pdata::{
    OtapArrowRecords, OtapPayloadHelpers, otap::transform::sanitize::sanitize_otap_batch,
};
use otel_arrow_dfe_pdata_codec::OtapPayload;
use otel_arrow_dfe_query_engine::{
    parser::default_parser_options,
    pipeline::{
        MetricTypeContext, Pipeline, PipelineOptions, SignalContext, SignalKind,
        routing::RouterExtType,
        state::{ExecutionCounters, ExecutionState},
    },
};
use otel_arrow_dfe_query_engine_languages::{opl::parser::OplParser, ottl::parser::OttlParser};
use serde_json::Value;
use slotmap::Key as _;

use crate::processors::transform_processor::routing::RouterImpl;

use self::config::{Config, Query};
use self::metrics::{TransformErrorType, TransformLanguage, TransformMetrics};

mod config;
mod metrics;
mod routing;

/// URN for the TransformProcessor
pub const TRANSFORM_PROCESSOR_URN: &str = "urn:otel:processor:transform";

/// Transform Processor
pub struct TransformProcessor {
    execution_state: ExecutionState,
    transforms: Vec<Transform>,
    contexts: Contexts,
    metrics: TransformMetrics,
    sanitize_results: bool,
}

struct Transform {
    pipeline: Pipeline,
}

/// A processor error paired with its bounded internal telemetry classification.
struct TransformOperationError {
    error_type: TransformErrorType,
    error: EngineError,
}

impl TransformOperationError {
    const fn new(error_type: TransformErrorType, error: EngineError) -> Self {
        Self { error_type, error }
    }
}

impl TransformProcessor {
    /// Create new instance from serialized configuration
    fn from_config(
        pipeline_ctx: &PipelineContext,
        node_id: &NodeId,
        config: &Value,
    ) -> Result<Self, ConfigError> {
        let config: Config =
            serde_json::from_value(config.clone()).map_err(|e| ConfigError::InvalidUserConfig {
                error: format!("Failed to parse TransformProcessor config: {e}"),
            })?;

        // extract the context bindings from the pipeline context
        let context_bindings = pipeline_ctx.compiled_context_bindings();
        let node_bindings = context_bindings
            .node_bindings(&pipeline_ctx.pipeline_key(), &node_id.name)
            .cloned()
            .unwrap_or_default();

        // TODO we should pass some context to the parser so we can determine if there are valid
        // identifiers when checking the config:
        // https://github.com/open-telemetry/otel-arrow/issues/1530

        let map_parser_err = |e| ConfigError::InvalidUserConfig {
            error: format!("Could not parse TransformProcessor query: {e:?}"),
        };
        let parser_options = default_parser_options();

        let filter_attribute_keys_case_sensitive = config.filter_attribute_keys_case_sensitive;

        let map_pipeline_err = |e| ConfigError::InvalidUserConfig {
            error: format!("Could not create pipeline: {e}"),
        };

        let (transforms, language) = match &config.query {
            Query::KqlQuery(query) => {
                let pipeline_expr = KqlParser::parse_with_options(query, parser_options)
                    .map_err(map_parser_err)?
                    .pipeline;
                let signal_context =
                    SignalContext::try_infer(&pipeline_expr).map_err(map_pipeline_err)?;
                let options = PipelineOptions {
                    signal_context,
                    filter_attribute_keys_case_sensitive,
                    node_bindings,
                };
                let pipeline = Pipeline::new_with_options(pipeline_expr, options);
                (vec![Transform { pipeline }], TransformLanguage::Kql)
            }
            Query::OplQuery(query) => {
                let pipeline_expr = OplParser::parse_with_options(query, parser_options)
                    .map_err(map_parser_err)?
                    .pipeline;
                let signal_context =
                    SignalContext::try_infer(&pipeline_expr).map_err(map_pipeline_err)?;
                let options = PipelineOptions {
                    signal_context,
                    filter_attribute_keys_case_sensitive,
                    node_bindings,
                };
                let pipeline = Pipeline::new_with_options(pipeline_expr, options);
                (vec![Transform { pipeline }], TransformLanguage::Opl)
            }
            Query::Ottl(ottl_config) => {
                let mut transforms = Vec::new();

                // OTTL statements carry no source keyword, so the signal context
                // is fixed per statement list rather than inferred like KQL/OPL.
                let statement_lists = [
                    (ottl_config.log_statements.as_ref(), SignalKind::Logs),
                    (ottl_config.trace_statements.as_ref(), SignalKind::Traces),
                    (
                        ottl_config.metric_statements.as_ref(),
                        SignalKind::Metrics(MetricTypeContext::All),
                    ),
                ];

                for (statements, signal_kind) in statement_lists {
                    let Some(statements) = statements else {
                        continue;
                    };
                    for statement in statements {
                        let pipeline_expr =
                            OttlParser::parse_with_options(statement, parser_options.clone())
                                .map_err(map_parser_err)?
                                .pipeline;

                        let pipeline_options = PipelineOptions {
                            filter_attribute_keys_case_sensitive,
                            signal_context: SignalContext::Single(signal_kind),
                            node_bindings: Arc::clone(&node_bindings),
                        };
                        transforms.push(Transform {
                            pipeline: Pipeline::new_with_options(pipeline_expr, pipeline_options),
                        })
                    }
                }

                (transforms, TransformLanguage::Ottl)
            }
        };

        // TODO: it would be nice if we could validate that the pipeline expr is supported by the
        // query engine here. Currently, validation happens lazily when the first batch is seen.
        // https://github.com/open-telemetry/otel-arrow/issues/1634

        let mut execution_state = ExecutionState::new();
        execution_state.set_extension::<RouterExtType>(Box::new(RouterImpl::new()));

        Ok(Self {
            transforms,
            metrics: TransformMetrics::register(pipeline_ctx, language),
            contexts: Contexts::new(config.inbound_request_limit, config.outbound_request_limit),
            execution_state,
            sanitize_results: !config.skip_sanitize_result,
        })
    }

    /// sends any result batches that were produced by the pipeline to the appropriate output ports
    /// while managing subscriptions and context
    async fn handle_exec_result(
        &mut self,
        delivery: PdataDelivery,
        signal: SignalType,
        pipeline_result: Result<OtapArrowRecords, TransformOperationError>,
        counters: ExecutionCounters,
        effect_handler: &mut EffectHandler<OtapPdata>,
    ) -> Result<(), TransformOperationError> {
        let router_impl = self
            .execution_state
            .get_extension_mut::<RouterExtType>()
            .and_then(|router| router.as_any_mut().downcast_mut::<RouterImpl>())
            .ok_or_else(|| {
                TransformOperationError::new(
                    TransformErrorType::Internal,
                    EngineError::ProcessorError {
                        processor: effect_handler.processor_id(),
                        kind: ProcessorErrorKind::Other,
                        source_detail: "Router not found in pipeline exec state".into(),
                        error: "Routing error:".into(),
                    },
                )
            })?;

        // access the batch that was the output of the call to pipeline.execute. This should
        // eventually be sent on the default output port
        let mut default_otap_batch = match pipeline_result {
            Ok(otap_batch) => otap_batch,
            Err(e) => {
                // clear any batches that are in the buffer to be routed, as the pipeline failed
                // to execute
                router_impl.routed.clear();
                return Err(e);
            }
        };

        // Record flow metrics from the engine's per-batch execution counters
        effect_handler.record_flow_dropped_items(signal, counters.filtered as u64);

        if self.sanitize_results {
            sanitize_otap_batch(&mut default_otap_batch).map_err(|error| {
                router_impl.routed.clear();
                TransformOperationError::new(TransformErrorType::Sanitization, error.into())
            })?;
        }

        // Empty named outputs must not consume downstream capacity or participate
        // in the inbound request's ACK/NACK completion count.
        router_impl
            .routed
            .retain(|(_, routed_batch)| !routed_batch.is_empty());
        let default_has_data = !default_otap_batch.is_empty();

        // With no named outputs, preserve the direct-context fast path. A fully
        // empty transform result instead completes the original request locally.
        if router_impl.routed.is_empty() {
            let mut pdata = delivery.with_payload(default_otap_batch.into());
            if default_has_data {
                effect_handler
                    .send_message_with_source_node(pdata)
                    .await
                    .map_err(|error| {
                        TransformOperationError::new(TransformErrorType::OutputSend, error.into())
                    })?;
            } else {
                // Report successful processing with no emitted output, then unwind
                // the original context so upstream receives its ACK.
                pdata.complete_processor_without_output(effect_handler);
                effect_handler
                    .notify_ack(AckMsg::new(pdata))
                    .await
                    .map_err(|error| {
                        TransformOperationError::new(TransformErrorType::OutputSend, error)
                    })?;
            }
            return Ok(());
        }

        // Validate every route and sanitize its output before emitting anything or allocating
        // completion state, so a failure cannot leave a partially dispatched request.
        let mut routed_outputs = Vec::with_capacity(router_impl.routed.len());
        for (route_name, mut otap_batch) in router_impl.routed.drain(..) {
            let port_name = effect_handler
                .connected_ports()
                .iter()
                .find(|p| p.as_ref() == route_name.as_str())
                .ok_or_else(|| {
                    TransformOperationError::new(
                        TransformErrorType::RouteNotConfigured,
                        EngineError::ProcessorError {
                            processor: effect_handler.processor_id(),
                            kind: ProcessorErrorKind::Transport,
                            error: "Routing error:".into(),
                            source_detail: format!(
                                "output port name {} not configured",
                                route_name
                            ),
                        },
                    )
                })?
                .clone();
            if self.sanitize_results {
                sanitize_otap_batch(&mut otap_batch).map_err(|error| {
                    TransformOperationError::new(TransformErrorType::Sanitization, error.into())
                })?;
            }
            routed_outputs.push((port_name, otap_batch));
        }

        // TODO: When the default output is empty and exactly one routed output
        // remains, reuse the inbound context instead of allocating completion state.

        // Must be built before the context is moved into the slot map below. Holds no
        // frames, so cloning it per outbound batch is cheap.
        let outbound_context = delivery.context().clone_detached();

        // keep error reason if there was an error, so we can send it to upstream in Nack once
        // all routed outbound batches have been Ack/Nack'd
        let inbound_ctx_key = self
            .contexts
            .insert_inbound(delivery, None)
            .ok_or_else(|| {
                TransformOperationError::new(
                    TransformErrorType::InboundCapacity,
                    EngineError::ProcessorError {
                        processor: effect_handler.processor_id(),
                        kind: ProcessorErrorKind::Other,
                        error: "inbound slots not available".into(),
                        source_detail: "".into(),
                    },
                )
            })?;
        // If the default output is empty, the first named output becomes the
        // request's first completion dependency.
        let mut has_registered_outbound = false;

        // Track the default output only when it contains data. Routed outputs still share
        // the inbound context, so their ACK/NACKs determine completion when this is empty.
        if default_has_data {
            let mut pdata = OtapPdata::new(outbound_context.clone(), default_otap_batch.into());
            let outbound_key = self
                .contexts
                .insert_outbound(inbound_ctx_key)
                .ok_or_else(|| {
                    // clear the inbound slot we allocated above as we haven't emitted anything
                    // that would eventually get Ack/Nack'd to clear it later
                    self.contexts.clear_inbound(inbound_ctx_key);

                    TransformOperationError::new(
                        TransformErrorType::OutboundCapacity,
                        EngineError::ProcessorError {
                            processor: effect_handler.processor_id(),
                            kind: ProcessorErrorKind::Other,
                            error: "outbound slots not available".into(),
                            source_detail: "".into(),
                        },
                    )
                })?;
            has_registered_outbound = true;
            if !outbound_key.is_null() {
                effect_handler.subscribe_to(
                    Interests::NACKS | Interests::ACKS,
                    outbound_key.into(),
                    &mut pdata,
                );
            }
            effect_handler
                .send_message_with_source_node(pdata)
                .await
                .map_err(|error| {
                    TransformOperationError::new(TransformErrorType::OutputSend, error.into())
                })?;
        }

        // handle any batches that need to be forwarded to a specific output port thanks to invocation
        // of a "route_to" operator call
        for (port_name, otap_batch) in routed_outputs {
            // setup the pdata with the new outbound context
            let payload = OtapPayload::from(otap_batch);
            let mut pdata = OtapPdata::new(outbound_context.clone(), payload);
            let outbound_key = self
                .contexts
                .insert_outbound(inbound_ctx_key)
                .ok_or_else(|| {
                    if has_registered_outbound {
                        // Earlier outputs will eventually close this inbound context;
                        // record the partial-send failure so that closure sends a NACK.
                        self.contexts.set_failed_inbound(
                            inbound_ctx_key,
                            OutboundError {
                                reason: "outbound slots were not available".into(),
                                cause: NackCause::RouteFull,
                            },
                        );
                    } else {
                        // No default or named output was registered, so nothing can
                        // close an inbound context whose outbound count is still zero.
                        self.contexts.clear_inbound(inbound_ctx_key);
                    }

                    TransformOperationError::new(
                        TransformErrorType::OutboundCapacity,
                        EngineError::ProcessorError {
                            processor: effect_handler.processor_id(),
                            kind: ProcessorErrorKind::Other,
                            error: "outbound slots not available".into(),
                            source_detail: "".into(),
                        },
                    )
                })?;
            has_registered_outbound = true;
            if !outbound_key.is_null() {
                effect_handler.subscribe_to(
                    Interests::NACKS | Interests::ACKS,
                    outbound_key.into(),
                    &mut pdata,
                );
            }

            effect_handler
                .send_message_with_source_node_to(port_name, pdata)
                .await
                .map_err(|error| {
                    TransformOperationError::new(TransformErrorType::OutputSend, error.into())
                })?;
        }

        Ok(())
    }

    /// Clears the outbound context for the given key and send an Ack/Nack for the any
    /// associated inbound if the inbound has no outstanding outbounds.
    async fn handle_ack_nack_inbound(
        &mut self,
        outbound_key: Key,
        effect_handler: &mut EffectHandler<OtapPdata>,
    ) -> Result<(), EngineError> {
        // clear the outbound context.
        if let Some(inbound) = self.contexts.clear_outbound(outbound_key) {
            // if here, we have cleared the final outbound context for some inbound batch,
            // which means we can now Ack or Nack the inbound context
            let pdata = inbound.delivery.into_pdata();
            if let Some(error) = inbound.error {
                let nack_msg = if inbound.outbound_all_transient_errors {
                    // this constructor creates a non-permanent Nack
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

/// Factory for creating [`TransformProcessor`] during plugin registration
fn create_transform_processor(
    pipeline_ctx: PipelineContext,
    node_id: NodeId,
    user_config: Arc<NodeUserConfig>,
    processor_config: &ProcessorConfig,
    _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
) -> Result<ProcessorWrapper<OtapPdata>, ConfigError> {
    let processor = TransformProcessor::from_config(&pipeline_ctx, &node_id, &user_config.config)?;
    Ok(ProcessorWrapper::local(
        processor,
        node_id,
        user_config,
        processor_config,
    ))
}

/// Register TransformProcessor
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Processor)]
#[distributed_slice(OTAP_PROCESSOR_FACTORIES)]
pub static TRANSFORM_PROCESSOR_FACTORY: ProcessorFactory<OtapPdata> = ProcessorFactory {
    name: TRANSFORM_PROCESSOR_URN,
    create: create_transform_processor,
    work_coordinators: None,
    context_declarations: Some(ContextDeclarationProvider::from_typed_config::<Config>()),
    wiring_contract: otel_arrow_dfe_engine::wiring_contract::WiringContract::UNRESTRICTED,
    validate_config: otel_arrow_dfe_config::validation::validate_typed_config::<Config>,
};

#[async_trait(?Send)]
impl Processor<OtapPdata> for TransformProcessor {
    fn runtime_requirements(&self) -> ProcessorRuntimeRequirements {
        // The transform processor can drop signal items via filtering (e.g. a
        // KQL `where`), so it records `dropped.items` when it lies within a
        // flow that enables it.
        ProcessorRuntimeRequirements::none().with_drop_decisions()
    }

    async fn process(
        &mut self,
        message: Message<OtapPdata>,
        effect_handler: &mut EffectHandler<OtapPdata>,
    ) -> Result<(), EngineError> {
        match message {
            Message::Control(control_message) => match control_message {
                NodeControlMsg::CollectTelemetry {
                    mut metrics_reporter,
                } => {
                    if let Err(e) = self.metrics.report(&mut metrics_reporter) {
                        return Err(EngineError::InternalError {
                            message: e.to_string(),
                        });
                    }
                }
                NodeControlMsg::Ack(ack_message) => {
                    let outbound_key: Key = ack_message.unwind.route.calldata.try_into()?;
                    self.contexts
                        .set_outbound_all_transient_errors(outbound_key, false);
                    self.handle_ack_nack_inbound(outbound_key, effect_handler)
                        .await?;
                }
                NodeControlMsg::Nack(nack_message) => {
                    let outbound_key: Key = nack_message.unwind.route.calldata.try_into()?;
                    self.contexts.set_failed_outbound(
                        outbound_key,
                        OutboundError {
                            reason: nack_message.reason,
                            cause: nack_message.cause,
                        },
                    );
                    if nack_message.permanent {
                        self.contexts
                            .set_outbound_all_transient_errors(outbound_key, false);
                    }
                    self.handle_ack_nack_inbound(outbound_key, effect_handler)
                        .await?;
                }
                _ => {
                    // other types of control messages are ignored for now
                }
            },
            Message::PData(pdata) => {
                let signal = pdata.signal_type();
                self.execution_state.reset_counters();
                let Some(first) = self
                    .transforms
                    .iter()
                    .position(|t| t.pipeline.accepts_signal_type(signal))
                else {
                    // Do not snapshot or decode messages that no transform selects.
                    effect_handler.send_message_with_source_node(pdata).await?;
                    return Ok(());
                };
                let (delivery, records) = match effect_handler.prepare_otap_work(pdata).await {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        self.metrics
                            .record_failure(signal, TransformErrorType::PayloadConversion);
                        let (error, pdata) = error.into_parts();
                        effect_handler
                            .notify_nack(NackMsg::new_permanent(error.to_string(), pdata))
                            .await?;
                        return Ok(());
                    }
                };

                let metadata = delivery.context().metadata();
                self.execution_state.set_metadata(metadata.clone());

                let result = async {
                    let mut records = records;
                    for transform in &mut self.transforms[first..] {
                        if !transform.pipeline.accepts_signal_type(signal) {
                            continue;
                        }
                        // Normalization remains explicit at each algorithm boundary.
                        records.decode_transport_optimized_ids().map_err(|error| {
                            TransformOperationError::new(TransformErrorType::IdDecode, error.into())
                        })?;

                        records = transform
                            .pipeline
                            .execute_with_state(records, &mut self.execution_state)
                            .await
                            .map_err(|error| {
                                TransformOperationError::new(
                                    TransformErrorType::QueryExecution,
                                    EngineError::ProcessorError {
                                        processor: effect_handler.processor_id(),
                                        kind: ProcessorErrorKind::Other,
                                        error: format!(
                                            "Error executing query engine pipeline {error}"
                                        ),
                                        source_detail: error.to_string(),
                                    },
                                )
                            })?;
                    }
                    Ok(records)
                }
                .await;
                let counters = self.execution_state.counters();
                match self
                    .handle_exec_result(delivery, signal, result, counters, effect_handler)
                    .await
                {
                    Ok(()) => self.metrics.record_success(signal),
                    Err(operation_error) => {
                        self.metrics
                            .record_failure(signal, operation_error.error_type);
                        return Err(operation_error.error);
                    }
                }
            }
        };

        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::collections::BTreeMap;

    use arrow::{
        array::{DictionaryArray, StringArray},
        compute::kernels::cmp::eq,
        datatypes::UInt8Type,
    };
    use otel_arrow_dfe_channel::mpsc::Receiver;
    use serde_json::json;

    use otel_arrow_dfe_config::{PortName, node::NodeUserConfig};
    use otel_arrow_dfe_engine::{
        context::ControllerContext,
        control::{
            PipelineCompletionMsg, pipeline_completion_msg_channel, runtime_ctrl_msg_channel,
        },
        effect_handler::SourceTagging,
        local::message::LocalSender,
        message::Sender,
        node::NodeWithPDataSender,
        testing::{
            context::{ContextFixture, captured_headers, headers_metadata, peer},
            processor::{TEST_OUT_PORT_NAME, TestContext, TestRuntime},
            single_node_test_context, test_node, test_nodes,
        },
    };
    use otel_arrow_dfe_pdata::{
        TryFromWithOptions,
        proto::{
            OtlpProtoMessage,
            opentelemetry::{
                arrow::v1::ArrowPayloadType,
                common::v1::{AnyValue, InstrumentationScope, KeyValue},
                logs::v1::{LogRecord, LogsData, ResourceLogs, ScopeLogs},
                metrics::v1::{
                    Gauge, Histogram, Metric, MetricsData, NumberDataPoint, ResourceMetrics,
                    ScopeMetrics, Sum,
                },
                resource::v1::Resource,
                trace::v1::{ResourceSpans, ScopeSpans, Span, Status, TracesData},
            },
        },
        schema::consts,
        testing::round_trip::{
            otap_to_otlp, otlp_to_otap, to_logs_data, to_metrics_data, to_otap_logs,
        },
    };

    use otel_arrow_dfe_config::ContextEntryName;
    use otel_arrow_dfe_config::context::transport_headers::{
        TransportHeader, TransportHeaders, ValueKind,
    };
    use otel_arrow_dfe_otap::{
        OTAP_PIPELINE_FACTORY,
        pdata::{Context, OtapPdata},
        testing::{TestCallData, next_ack, next_nack},
    };
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use std::net::SocketAddr;

    fn context_name(raw: &str) -> ContextEntryName {
        ContextEntryName::try_from(raw).expect("valid test context entry name")
    }

    #[derive(Debug, PartialEq, Eq)]
    struct TransformMetricPoint {
        field: String,
        attributes: BTreeMap<String, String>,
        value: u64,
    }

    fn transform_metric_points(
        telemetry_registry: &TelemetryRegistryHandle,
    ) -> Vec<TransformMetricPoint> {
        let mut points = Vec::new();
        telemetry_registry.visit_current_metrics_with_item_attrs(
            |descriptor, _entity_attributes, item_attributes, metrics| {
                if descriptor.name != "processor.transform" {
                    return;
                }

                let attributes = item_attributes
                    .iter()
                    .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
                    .collect::<BTreeMap<_, _>>();
                for (field, value) in metrics {
                    points.push(TransformMetricPoint {
                        field: field.name.to_string(),
                        attributes: attributes.clone(),
                        value: value.to_u64_lossy(),
                    });
                }
            },
            false,
        );
        points
    }

    fn transform_metric_value(
        points: &[TransformMetricPoint],
        field: &str,
        expected_attributes: &[(&str, &str)],
    ) -> Option<u64> {
        points
            .iter()
            .find(|point| {
                point.field == field
                    && expected_attributes.iter().all(|(key, value)| {
                        point.attributes.get(*key).map(String::as_str) == Some(*value)
                    })
            })
            .map(|point| point.value)
    }

    /// Helper to create test log records with specific severity levels
    fn create_log_records(severities: &[&str]) -> Vec<LogRecord> {
        severities
            .iter()
            .map(|severity| LogRecord::build().severity_text(*severity).finish())
            .collect()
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

    /// Helper to send an Ack for a given context
    async fn send_ack(
        ctx: &mut TestContext<OtapPdata>,
        context: Context,
        signal_type: SignalType,
    ) -> Result<(), EngineError> {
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
    ) -> Result<(), EngineError> {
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
    ) -> Result<(), EngineError> {
        let nack = next_nack(NackMsg::new_permanent_with_cause(
            reason,
            OtapPdata::new(context, OtapPayload::empty(signal_type)),
            cause,
        ));
        let (_, nack) = nack.unwrap();
        ctx.process(Message::Control(NodeControlMsg::Nack(nack)))
            .await
    }

    fn try_create_with_config(
        config: Value,
        runtime: &TestRuntime<OtapPdata>,
    ) -> Result<ProcessorWrapper<OtapPdata>, ConfigError> {
        let mut node_config = NodeUserConfig::new_processor_config(TRANSFORM_PROCESSOR_URN);
        node_config.config = config;
        node_config.default_output = Some(TEST_OUT_PORT_NAME.into());

        let telemetry_registry_handle = runtime.metrics_registry();
        let controller_context = ControllerContext::new(telemetry_registry_handle);
        let pipeline_context = controller_context.pipeline_context_with(
            "group_id".into(),
            "pipeline_id".into(),
            0,
            1,
            0,
        );
        let node_id = test_node("transform_processor");
        let pipeline_context = single_node_test_context(
            pipeline_context,
            &OTAP_PIPELINE_FACTORY,
            "transform_processor",
            &node_config,
        )
        .map_err(|e| ConfigError::InvalidUserConfig {
            error: e.to_string(),
        })?;
        create_transform_processor(
            pipeline_context,
            node_id,
            Arc::new(node_config),
            runtime.config(),
            &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
        )
    }

    fn try_create_with_kql_query(
        query: &str,
        runtime: &TestRuntime<OtapPdata>,
    ) -> Result<ProcessorWrapper<OtapPdata>, ConfigError> {
        try_create_with_config(json!({ "kql_query": query }), runtime)
    }

    #[test]
    fn test_declares_drop_decisions() {
        // The transform processor filters records (e.g. via a KQL `where`), so
        // it must declare the drop-decision capability; otherwise the engine
        // never wires its `dropped.items` flow metric.
        let runtime = TestRuntime::<OtapPdata>::new();
        let telemetry_registry_handle = runtime.metrics_registry();
        let controller_context = ControllerContext::new(telemetry_registry_handle);
        let pipeline_context = controller_context.pipeline_context_with(
            "group_id".into(),
            "pipeline_id".into(),
            0,
            1,
            0,
        );
        let processor = TransformProcessor::from_config(
            &pipeline_context,
            &NodeId {
                index: 0,
                name: std::borrow::Cow::Borrowed("test"),
            },
            &json!({ "kql_query": "logs | where severity_text == \"ERROR\"" }),
        )
        .expect("created processor");

        assert!(
            processor.runtime_requirements().makes_drop_decisions,
            "transform processor must declare drop decisions so dropped.items is wired"
        );
    }

    fn try_create_with_opl_query(
        query: &str,
        runtime: &TestRuntime<OtapPdata>,
    ) -> Result<ProcessorWrapper<OtapPdata>, ConfigError> {
        try_create_with_config(json!({ "opl_query": query }), runtime)
    }

    #[test]
    fn test_unparsable_query_is_config_time_error() {
        let runtime = TestRuntime::<OtapPdata>::new();
        match try_create_with_kql_query("logs | invalid operator", &runtime) {
            Err(e) => {
                assert!(
                    e.to_string()
                        .contains("Could not parse TransformProcessor query")
                )
            }
            Ok(_) => {
                panic!("expected pipeline create error")
            }
        }
    }

    /// Scenario: A KQL transform filters a logs batch and dispatches its result successfully.
    /// Guarantees: One successful KQL logs operation is exported without legacy metric fields.
    #[test]
    fn test_simple_transform_pipeline() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let telemetry_registry = runtime.metrics_registry();
        let metrics_reporter = runtime.metrics_reporter();
        let query = "logs | where severity_text == \"ERROR\"";
        let processor = try_create_with_kql_query(query, &runtime).expect("created processor");
        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let log_records = vec![
                    LogRecord::build().severity_text("INFO").finish(),
                    LogRecord::build().severity_text("ERROR").finish(),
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

                let out = ctx
                    .drain_pdata()
                    .await
                    .into_iter()
                    .map(OtapPdata::payload)
                    .map(OtapArrowRecords::try_from_with_default)
                    .map(Result::unwrap);
                let otap_batch = out.into_iter().next().unwrap();

                // double check the result has been "sanitized"
                let logs_batch = otap_batch.get(ArrowPayloadType::Logs).unwrap();
                let severity_text_col = logs_batch
                    .column_by_name(consts::SEVERITY_TEXT)
                    .unwrap()
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt8Type>>()
                    .unwrap();
                let eq_filtered_val =
                    eq(severity_text_col.values(), &StringArray::new_scalar("INFO")).unwrap();
                assert_eq!(eq_filtered_val.true_count(), 0);

                let result = otap_to_otlp(&otap_batch);

                match result {
                    OtlpProtoMessage::Logs(logs_data) => {
                        assert_eq!(logs_data.resource_logs.len(), 1);
                        assert_eq!(logs_data.resource_logs[0].scope_logs.len(), 1);
                        assert_eq!(
                            &logs_data.resource_logs[0].scope_logs[0].log_records,
                            &log_records[1..2]
                        )
                    }
                    invalid => {
                        panic!(
                            "invalid signal type from output. Expected logs, received {invalid:?}"
                        )
                    }
                }

                // Trigger telemetry snapshot
                ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                    metrics_reporter,
                }))
                .await
                .expect("collect");
            })
            .validate(|_ctx| async move {
                telemetry_registry
                    .flush_pending_metrics()
                    .await
                    .expect("flush transform metrics");

                let points = transform_metric_points(&telemetry_registry);
                assert_eq!(
                    transform_metric_value(
                        &points,
                        "operations",
                        &[
                            ("language", "kql"),
                            ("signal", "logs"),
                            ("outcome", "success"),
                        ],
                    ),
                    Some(1)
                );
                assert!(points.iter().all(|point| point.field != "msgs.transformed"
                    && point.field != "msgs.transform.failed"));
            });
    }

    /// Scenario: An OPL transform filters every log from an input carrying an ACK subscriber.
    /// Guarantees: The input is ACKed without forwarding empty PData downstream.
    #[test]
    fn test_fully_filtered_transform_completes_without_output() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let processor = try_create_with_config(
            json!({
                "opl_query": "logs | where false",
                "skip_sanitize_result": true,
            }),
            &runtime,
        )
        .expect("created processor");

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(1);
                ctx.set_pipeline_completion_sender(completion_tx);

                let input = to_otap_logs(vec![LogRecord::build().event_name("filtered").finish()]);
                let pdata = create_pdata_with_subscriber(input, Interests::ACKS, 1, 999);

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");
                assert!(
                    ctx.drain_pdata().await.is_empty(),
                    "fully filtered transform output must not be forwarded"
                );

                match completion_rx.recv().await.expect("upstream completion") {
                    PipelineCompletionMsg::DeliverAck { mut ack } => {
                        assert_eq!(ack.accepted.num_items(), 0);
                        assert_eq!(ack.accepted.signal_type(), SignalType::Logs);
                    }
                    other => panic!("expected DeliverAck, got {other:?}"),
                }
            })
            .validate(|_ctx| async move {});
    }

    /// Scenario: An OPL transform filters every log before routing to a named output.
    /// Guarantees: Empty default and routed batches are omitted and the input is ACKed locally.
    #[test]
    fn test_fully_filtered_routed_transform_completes_without_output() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let mut processor =
            try_create_with_opl_query("logs | where false | route_to \"test_port\"", &runtime)
                .expect("created processor");
        let test_port_rx = set_pdata_sender("test_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(1);
                ctx.set_pipeline_completion_sender(completion_tx);

                let input = to_otap_logs(vec![LogRecord::build().event_name("filtered").finish()]);
                let pdata = create_pdata_with_subscriber(input, Interests::ACKS, 1, 999);

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");
                assert!(
                    ctx.drain_pdata().await.is_empty(),
                    "empty default output must not be forwarded"
                );
                assert!(
                    test_port_rx.is_empty(),
                    "empty routed output must not be forwarded"
                );

                match completion_rx.recv().await.expect("upstream completion") {
                    PipelineCompletionMsg::DeliverAck { mut ack } => {
                        assert_eq!(ack.accepted.num_items(), 0);
                        assert_eq!(ack.accepted.signal_type(), SignalType::Logs);
                    }
                    other => panic!("expected DeliverAck, got {other:?}"),
                }
            })
            .validate(|_ctx| async move {});
    }

    /// Scenario: An OPL query assigns an integer to a string field and fails during execution.
    /// Guarantees: The processor returns the query error and exports one classified failed operation.
    #[test]
    fn test_query_execution_error_reports_failure_attributes() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let telemetry_registry = runtime.metrics_registry();
        let metrics_reporter = runtime.metrics_reporter();
        let processor =
            try_create_with_opl_query("logs | extend instrumentation_scope.name = 42", &runtime)
                .expect("created processor");

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let input = to_otap_logs(vec![LogRecord::build().event_name("event").finish()]);
                let error = ctx
                    .process(Message::PData(OtapPdata::new_default(input.into())))
                    .await
                    .expect_err("query execution should fail");
                assert!(
                    error
                        .to_string()
                        .contains("Error executing query engine pipeline"),
                    "unexpected transform error: {error}"
                );

                ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                    metrics_reporter,
                }))
                .await
                .expect("collect transform metrics");
            })
            .validate(|_ctx| async move {
                telemetry_registry
                    .flush_pending_metrics()
                    .await
                    .expect("flush transform metrics");

                let points = transform_metric_points(&telemetry_registry);
                assert_eq!(
                    transform_metric_value(
                        &points,
                        "operations",
                        &[
                            ("language", "opl"),
                            ("signal", "logs"),
                            ("outcome", "failure"),
                        ],
                    ),
                    Some(1)
                );
                assert_eq!(
                    transform_metric_value(
                        &points,
                        "failures",
                        &[
                            ("language", "opl"),
                            ("signal", "logs"),
                            ("error.type", "query_execution"),
                        ],
                    ),
                    Some(1)
                );
            });
    }

    /// Helper to run a transform processor with the given OTTL log statements over one batch
    /// of two log records, asserting that every output record has severity_text "ERROR" and
    /// event_name "processed" and that exactly one successful OTTL operation is reported.
    fn run_ottl_statements(statements: &[&str], runtime: TestRuntime<OtapPdata>) {
        let telemetry_registry = runtime.metrics_registry();
        let metrics_reporter = runtime.metrics_reporter();
        let processor = try_create_with_config(
            json!({
                "ottl": {
                    "log_statements": statements
                }
            }),
            &runtime,
        )
        .expect("created processor");
        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(
                            InstrumentationScope::default(),
                            create_log_records(&["INFO", "ERROR"]),
                        )],
                    )],
                }));

                let pdata = OtapPdata::new_default(otap_batch.into());
                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                let out = ctx
                    .drain_pdata()
                    .await
                    .into_iter()
                    .map(OtapPdata::payload)
                    .map(OtapArrowRecords::try_from_with_default)
                    .map(Result::unwrap);
                let otap_batch = out.into_iter().next().unwrap();

                let result = otap_to_otlp(&otap_batch);

                match result {
                    OtlpProtoMessage::Logs(logs_data) => {
                        assert_eq!(logs_data.resource_logs.len(), 1);
                        assert_eq!(logs_data.resource_logs[0].scope_logs.len(), 1);
                        assert_eq!(
                            logs_data.resource_logs[0].scope_logs[0].log_records.len(),
                            2
                        );
                        for log_record in &logs_data.resource_logs[0].scope_logs[0].log_records {
                            assert_eq!(log_record.severity_text, "ERROR");
                            assert_eq!(log_record.event_name, "processed");
                        }
                    }
                    invalid => {
                        panic!(
                            "invalid signal type from output. Expected logs, received {invalid:?}"
                        )
                    }
                }

                ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                    metrics_reporter,
                }))
                .await
                .expect("collect transform metrics");
            })
            .validate(|_ctx| async move {
                telemetry_registry
                    .flush_pending_metrics()
                    .await
                    .expect("flush transform metrics");

                let points = transform_metric_points(&telemetry_registry);
                assert_eq!(
                    transform_metric_value(
                        &points,
                        "operations",
                        &[
                            ("language", "ottl"),
                            ("signal", "logs"),
                            ("outcome", "success"),
                        ],
                    ),
                    Some(1)
                );
            });
    }

    /// Scenario: Two configured OTTL statements transform one incoming logs message.
    /// Guarantees: The message is counted as one successful OTTL operation, not once per statement.
    #[test]
    fn test_simple_ottl_pipeline() {
        let runtime = TestRuntime::<OtapPdata>::new();
        run_ottl_statements(
            &[
                "set(severity_text, \"ERROR\")",
                "set(event_name, \"processed\")",
            ],
            runtime,
        );
    }

    /// Scenario: Two OTTL statements written as record-prefixed field paths transform one
    /// incoming logs message.
    /// Guarantees: log.column_name maps to the column_name inside log_statements
    #[test]
    fn test_simple_ottl_pipeline_field_paths() {
        let runtime = TestRuntime::<OtapPdata>::new();
        run_ottl_statements(
            &[
                "set(log.severity_text, \"ERROR\")",
                "set(log.event_name, \"processed\")",
            ],
            runtime,
        );
    }

    /// Scenario: An OTTL `trace_statements` set statement transforms one incoming traces message.
    /// Guarantees: The span's targeted field is updated and the operation is reported once as a
    /// successful OTTL operation on the `traces` signal.
    #[test]
    fn test_ottl_trace_statements() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let telemetry_registry = runtime.metrics_registry();
        let metrics_reporter = runtime.metrics_reporter();
        let processor = try_create_with_config(
            json!({
                "ottl": {
                    "trace_statements": ["set(span.name, \"renamed\")"]
                }
            }),
            &runtime,
        )
        .expect("created processor");
        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let span = Span::build()
                    .name("original")
                    .trace_id([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
                    .span_id([0, 0, 0, 0, 0, 0, 0, 0])
                    .status(Status {
                        message: String::new(),
                        code: 0,
                    })
                    .finish();
                let otap_batch = otlp_to_otap(&OtlpProtoMessage::Traces(TracesData {
                    resource_spans: vec![ResourceSpans::new(
                        Resource::default(),
                        vec![ScopeSpans::new(
                            InstrumentationScope::default(),
                            vec![span.clone()],
                        )],
                    )],
                }));

                let pdata = OtapPdata::new_default(otap_batch.into());
                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                let out = ctx
                    .drain_pdata()
                    .await
                    .into_iter()
                    .map(OtapPdata::payload)
                    .map(OtapArrowRecords::try_from_with_default)
                    .map(Result::unwrap);
                let otap_batch = out.into_iter().next().unwrap();
                let result = otap_to_otlp(&otap_batch);

                match result {
                    OtlpProtoMessage::Traces(traces_data) => {
                        assert_eq!(traces_data.resource_spans.len(), 1);
                        assert_eq!(traces_data.resource_spans[0].scope_spans.len(), 1);
                        assert_eq!(
                            &traces_data.resource_spans[0].scope_spans[0].spans[0],
                            &Span {
                                name: "renamed".into(),
                                ..span
                            }
                        );
                    }
                    invalid => {
                        panic!(
                            "invalid signal type from output. Expected traces, received {invalid:?}"
                        )
                    }
                }

                ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                    metrics_reporter,
                }))
                .await
                .expect("collect transform metrics");
            })
            .validate(|_ctx| async move {
                telemetry_registry
                    .flush_pending_metrics()
                    .await
                    .expect("flush transform metrics");

                let points = transform_metric_points(&telemetry_registry);
                assert_eq!(
                    transform_metric_value(
                        &points,
                        "operations",
                        &[
                            ("language", "ottl"),
                            ("signal", "traces"),
                            ("outcome", "success"),
                        ],
                    ),
                    Some(1)
                );
            });
    }

    /// Scenario: An OTTL `metric_statements` set statement transforms one incoming metrics message.
    /// Guarantees: The metric's targeted field is updated and the operation is reported once as a
    /// successful OTTL operation on the `metrics` signal.
    #[test]
    fn test_ottl_metric_statements() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let telemetry_registry = runtime.metrics_registry();
        let metrics_reporter = runtime.metrics_reporter();
        let processor = try_create_with_config(
            json!({
                "ottl": {
                    "metric_statements": ["set(metric.name, \"renamed\")"]
                }
            }),
            &runtime,
        )
        .expect("created processor");
        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let metric = Metric::build()
                    .name("original")
                    .data_gauge(Gauge::new(vec![NumberDataPoint::build().finish()]))
                    .finish();
                let otap_batch = otlp_to_otap(&OtlpProtoMessage::Metrics(MetricsData {
                    resource_metrics: vec![ResourceMetrics::new(
                        Resource::default(),
                        vec![ScopeMetrics::new(
                            InstrumentationScope::default(),
                            vec![metric.clone()],
                        )],
                    )],
                }));

                let pdata = OtapPdata::new_default(otap_batch.into());
                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                let out = ctx
                    .drain_pdata()
                    .await
                    .into_iter()
                    .map(OtapPdata::payload)
                    .map(OtapArrowRecords::try_from_with_default)
                    .map(Result::unwrap);
                let otap_batch = out.into_iter().next().unwrap();
                let result = otap_to_otlp(&otap_batch);

                match result {
                    OtlpProtoMessage::Metrics(metrics_data) => {
                        assert_eq!(metrics_data.resource_metrics.len(), 1);
                        assert_eq!(metrics_data.resource_metrics[0].scope_metrics.len(), 1);
                        assert_eq!(
                            &metrics_data.resource_metrics[0].scope_metrics[0].metrics[0],
                            &Metric {
                                name: "renamed".into(),
                                ..metric
                            }
                        );
                    }
                    invalid => {
                        panic!(
                            "invalid signal type from output. Expected metrics, received {invalid:?}"
                        )
                    }
                }

                ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                    metrics_reporter,
                }))
                .await
                .expect("collect transform metrics");
            })
            .validate(|_ctx| async move {
                telemetry_registry
                    .flush_pending_metrics()
                    .await
                    .expect("flush transform metrics");

                let points = transform_metric_points(&telemetry_registry);
                assert_eq!(
                    transform_metric_value(
                        &points,
                        "operations",
                        &[
                            ("language", "ottl"),
                            ("signal", "metrics"),
                            ("outcome", "success"),
                        ],
                    ),
                    Some(1)
                );
            });
    }

    #[test]
    fn test_calling_pipeline_with_function_call() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = "logs | set event_name = encode(sha256(event_name), \"hex\")";
        let processor = try_create_with_opl_query(query, &runtime).expect("created processor");
        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let log_records = vec![
                    LogRecord::build().event_name("a").finish(),
                    LogRecord::build().event_name("b").finish(),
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

                let out = ctx
                    .drain_pdata()
                    .await
                    .into_iter()
                    .map(OtapPdata::payload)
                    .map(OtapArrowRecords::try_from_with_default)
                    .map(Result::unwrap);
                let otap_batch = out.into_iter().next().unwrap();
                let result = otap_to_otlp(&otap_batch);

                match result {
                    OtlpProtoMessage::Logs(logs_data) => {
                        assert_eq!(logs_data.resource_logs.len(), 1);
                        assert_eq!(logs_data.resource_logs[0].scope_logs.len(), 1);
                        assert_eq!(
                            &logs_data.resource_logs[0].scope_logs[0].log_records,
                            &[
                                LogRecord::build().event_name("ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb").finish(),
                                LogRecord::build().event_name("3e23e8160039594a33894f6564e1b1348bbd7a0088d42c4acb73eeaed59c009d").finish(),
                            ]
                        )
                    }
                    invalid => {
                        panic!(
                            "invalid signal type from output. Expected logs, received {invalid:?}"
                        )
                    }
                }
            })
            .validate(|_ctx| async move {});
    }

    #[test]
    fn test_calling_pipeline_with_case_insensitive_attrs_key_match() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = "logs | where attributes[\"x\"] == \"y\"";
        let processor = try_create_with_config(
            json!({
                "opl_query": query,
                "filter_attribute_keys_case_sensitive": false
            }),
            &runtime,
        )
        .expect("created processor");
        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let log_records = vec![
                    LogRecord::build()
                        .event_name("event1")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                        .finish(),
                    LogRecord::build()
                        .event_name("event2")
                        .attributes(vec![KeyValue::new("X", AnyValue::new_string("z"))])
                        .finish(),
                    LogRecord::build()
                        .event_name("event3")
                        .attributes(vec![KeyValue::new("X", AnyValue::new_string("y"))])
                        .finish(),
                    LogRecord::build()
                        .event_name("event4")
                        .attributes(vec![KeyValue::new("X", AnyValue::new_string("z"))])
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

                let out = ctx
                    .drain_pdata()
                    .await
                    .into_iter()
                    .map(OtapPdata::payload)
                    .map(OtapArrowRecords::try_from_with_default)
                    .map(Result::unwrap);
                let otap_batch = out.into_iter().next().unwrap();
                let result = otap_to_otlp(&otap_batch);

                match result {
                    OtlpProtoMessage::Logs(logs_data) => {
                        assert_eq!(logs_data.resource_logs.len(), 1);
                        assert_eq!(logs_data.resource_logs[0].scope_logs.len(), 1);
                        assert_eq!(
                            &logs_data.resource_logs[0].scope_logs[0].log_records,
                            &[
                                LogRecord::build()
                                    .event_name("event1")
                                    .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                                    .finish(),
                                LogRecord::build()
                                    .event_name("event3")
                                    .attributes(vec![KeyValue::new("X", AnyValue::new_string("y"))])
                                    .finish(),
                            ]
                        )
                    }
                    invalid => {
                        panic!(
                            "invalid signal type from output. Expected logs, received {invalid:?}"
                        )
                    }
                }
            })
            .validate(|_ctx| async move {});
    }

    /// Send one traces batch and one metrics batch with signals that have the same "name" values
    /// Used to test that the query selects the right signal type
    async fn send_one_traces_one_metrics_same_names(ctx: &mut TestContext<OtapPdata>) {
        let trace_otap_batch = otlp_to_otap(&OtlpProtoMessage::Traces(TracesData::new(vec![
            ResourceSpans::new(
                Resource::default(),
                vec![
                    ScopeSpans::new(
                        InstrumentationScope::build().name("foo").finish(),
                        vec![Span::build().name("foo").finish()],
                    ),
                    ScopeSpans::new(
                        InstrumentationScope::build().name("bar").finish(),
                        vec![Span::build().name("bar").finish()],
                    ),
                ],
            ),
        ])));

        ctx.process(Message::PData(OtapPdata::new_default(
            trace_otap_batch.into(),
        )))
        .await
        .expect("no process error");

        let metrics_otap_batch = otlp_to_otap(&OtlpProtoMessage::Metrics(MetricsData::new(vec![
            ResourceMetrics::new(
                Resource::default(),
                vec![
                    ScopeMetrics::new(
                        InstrumentationScope::build().name("foo").finish(),
                        vec![Metric::build().name("foo").finish()],
                    ),
                    ScopeMetrics::new(
                        InstrumentationScope::build().name("bar").finish(),
                        vec![Metric::build().name("bar").finish()],
                    ),
                ],
            ),
        ])));

        ctx.process(Message::PData(OtapPdata::new_default(
            metrics_otap_batch.into(),
        )))
        .await
        .expect("no process error")
    }

    /// Scenario: A traces query receives native signals and opaque encoded metrics.
    /// Guarantees: Skipped metrics retain their encoded bytes without decoding, and only
    /// the matching traces message produces a transform operation metric.
    #[test]
    fn test_signal_scope() {
        // test ensure it will only operate on traces, but ignores other signals
        let runtime = TestRuntime::<OtapPdata>::new();
        let telemetry_registry = runtime.metrics_registry();
        let metrics_reporter = runtime.metrics_reporter();
        let query = "traces | where name == \"foo\"";
        let processor = try_create_with_kql_query(query, &runtime).expect("created processor");
        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                use bytes::Bytes;
                use otel_arrow_dfe_pdata_codec::{CodecService, PdataEncoding};

                let services = CodecService::new().unwrap();
                let codec = services.registry().resolve(&PdataEncoding::OTLP).unwrap();
                // Invalid protobuf makes accidental decoding observable as a failure.
                let bytes = Bytes::from_static(b"\x0a\xff\xff");
                ctx.process(Message::PData(OtapPdata::new_default(
                    codec
                        .admit(SignalType::Metrics, bytes.clone())
                        .unwrap()
                        .into(),
                )))
                .await
                .expect("skipped input must not decode");
                let skipped = ctx.drain_pdata().await;
                assert_eq!(skipped.len(), 1);
                let view = skipped[0].payload_ref().encoded_view().unwrap();
                assert_eq!(view.encoding(), &PdataEncoding::OTLP);
                assert_eq!(view.signal_type(), SignalType::Metrics);
                assert_eq!(view.bytes().as_ptr(), bytes.as_ptr());
                assert_eq!(view.bytes(), bytes.as_ref());

                send_one_traces_one_metrics_same_names(&mut ctx).await;
                let mut processed_pdata = ctx
                    .drain_pdata()
                    .await
                    .into_iter()
                    .map(OtapPdata::payload)
                    .map(OtapArrowRecords::try_from_with_default)
                    .map(Result::unwrap);
                let traces_batch = processed_pdata.next().expect("sent traces batch");
                let metrics_batch = processed_pdata.next().expect("sent metrics batch");

                // assert one of the spans got filtered out
                let spans = traces_batch
                    .get(ArrowPayloadType::Spans)
                    .expect("spans present");
                assert_eq!(spans.num_rows(), 1);

                // assert the metric did not get filtered out
                let metrics = metrics_batch
                    .get(ArrowPayloadType::UnivariateMetrics)
                    .expect("metrics present");
                assert_eq!(metrics.num_rows(), 2);

                ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                    metrics_reporter,
                }))
                .await
                .expect("collect transform metrics");
            })
            .validate(|_ctx| async move {
                telemetry_registry
                    .flush_pending_metrics()
                    .await
                    .expect("flush transform metrics");

                let points = transform_metric_points(&telemetry_registry);
                assert_eq!(
                    transform_metric_value(
                        &points,
                        "operations",
                        &[
                            ("language", "kql"),
                            ("signal", "traces"),
                            ("outcome", "success"),
                        ],
                    ),
                    Some(1)
                );
                assert_eq!(
                    transform_metric_value(
                        &points,
                        "operations",
                        &[
                            ("language", "kql"),
                            ("signal", "metrics"),
                            ("outcome", "success"),
                        ],
                    ),
                    None
                );
            })
    }

    #[test]
    fn test_signal_scope_all() {
        // test ensure it will only operate on all signals
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = "signals | where instrumentation_scope.name == \"foo\"";
        let processor = try_create_with_kql_query(query, &runtime).expect("created processor");
        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                send_one_traces_one_metrics_same_names(&mut ctx).await;
                let mut processed_pdata = ctx
                    .drain_pdata()
                    .await
                    .into_iter()
                    .map(OtapPdata::payload)
                    .map(OtapArrowRecords::try_from_with_default)
                    .map(Result::unwrap);
                let traces_batch = processed_pdata.next().expect("sent traces batch");
                let metrics_batch = processed_pdata.next().expect("sent metrics batch");

                // assert one of the spans got filtered out
                let spans = traces_batch
                    .get(ArrowPayloadType::Spans)
                    .expect("spans present");
                assert_eq!(spans.num_rows(), 1);

                // assert it also filtered out one of the metrics
                let metrics = metrics_batch
                    .get(ArrowPayloadType::UnivariateMetrics)
                    .expect("metrics present");
                assert_eq!(metrics.num_rows(), 1);
            })
            .validate(|_ctx| async move {})
    }

    #[test]
    fn test_signal_scope_leading_whitespace() {
        // Regression test for https://github.com/open-telemetry/otel-arrow/issues/3209:
        // leading whitespace (including newlines) must not break signal-type detection.
        let runtime = TestRuntime::<OtapPdata>::new();
        for query in [
            "  logs | where name == \"foo\"",
            "\n\ttraces | where name == \"foo\"",
            "  metrics | where name == \"foo\"",
            " \n signals | where name == \"foo\"",
        ] {
            let _processor = try_create_with_kql_query(query, &runtime)
                .expect("created processor despite leading whitespace");
        }

        // also exercise the OPL path, which shares SignalScope::try_from
        let _opl = try_create_with_opl_query("  logs | where name == \"foo\"", &runtime)
            .expect("created OPL processor despite leading whitespace");
    }

    /// test helper function to set a pdata sender on the processor wrapper for the named output port
    /// returns the receiver for the channel
    fn set_pdata_sender(
        port_name: &'static str,
        processor: &mut ProcessorWrapper<OtapPdata>,
    ) -> Receiver<OtapPdata> {
        let test_node_id = NodeId {
            index: 1,
            name: "test_node".into(),
        };
        let (test_port_tx, test_port_rx) = otel_arrow_dfe_channel::mpsc::Channel::new(10);
        processor
            .set_pdata_sender(
                test_node_id,
                PortName::from(port_name),
                Sender::Local(LocalSender::mpsc(test_port_tx)),
            )
            .unwrap();

        test_port_rx
    }

    /// Scenario: A transform routes an entire log batch to a named output.
    /// Guarantees: The default output is empty and all input records reach the named output unchanged.
    #[test]
    fn test_simple_route_to() {
        // test ensure it will only operate on all signals
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = "logs | route_to \"test_port\"";
        let mut processor = try_create_with_opl_query(query, &runtime).expect("created processor");

        let test_port_rx = set_pdata_sender("test_port", &mut processor);
        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let input = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(
                            InstrumentationScope::default(),
                            vec![LogRecord::build().severity_text("ERROR").finish()],
                        )],
                    )],
                }));
                let pdata = OtapPdata::new_default(input.clone().into());
                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                assert!(
                    ctx.drain_pdata().await.is_empty(),
                    "empty default output must not be forwarded"
                );

                let mut routed = Vec::new();
                while let Ok(msg) = test_port_rx.try_recv() {
                    routed.push(msg);
                }
                assert_eq!(routed.len(), 1);
                let (_context, payload) = routed.pop().unwrap().into_parts();
                let result = payload.otap_ref().expect("expected native OTAP output");
                assert_eq!(result, &input);
                // TODO when we support Ack/Nack here assert on routed context
            })
            .validate(|_ctx| async move {})
    }

    /// Scenario: An OPL transform moves every log to a named output.
    /// Guarantees: The empty default output is omitted and the routed ACK completes the input.
    #[test]
    fn test_only_routed_output_controls_inbound_ack() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let mut processor = try_create_with_opl_query("logs | route_to \"test_port\"", &runtime)
            .expect("created processor");
        let test_port_rx = set_pdata_sender("test_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(1);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(completion_tx);

                let input = to_otap_logs(vec![LogRecord::build().severity_text("ERROR").finish()]);
                let pdata = create_pdata_with_subscriber(input, Interests::ACKS, 1, 999);

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");
                assert!(
                    ctx.drain_pdata().await.is_empty(),
                    "empty default output must not be forwarded"
                );

                let (routed_context, _) = test_port_rx
                    .recv()
                    .await
                    .expect("non-empty routed output")
                    .into_parts();
                send_ack(&mut ctx, routed_context, SignalType::Logs)
                    .await
                    .expect("ack routed output");

                match completion_rx.recv().await.expect("upstream completion") {
                    PipelineCompletionMsg::DeliverAck { ack } => {
                        let (node_id, _) = next_ack(ack).expect("expected upstream subscriber");
                        assert_eq!(node_id, 999);
                    }
                    other => panic!("expected DeliverAck, got {other:?}"),
                }
            })
            .validate(|_ctx| async move {});
    }

    /// Scenario: An OPL transform moves every log to a named output that is NACKed downstream.
    /// Guarantees: The empty default output is omitted and the routed NACK completes the input.
    #[test]
    fn test_only_routed_output_controls_inbound_nack() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let mut processor = try_create_with_opl_query("logs | route_to \"test_port\"", &runtime)
            .expect("created processor");
        let test_port_rx = set_pdata_sender("test_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(1);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(completion_tx);

                let input = to_otap_logs(vec![LogRecord::build().severity_text("ERROR").finish()]);
                let pdata =
                    create_pdata_with_subscriber(input, Interests::ACKS | Interests::NACKS, 1, 999);

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");
                assert!(
                    ctx.drain_pdata().await.is_empty(),
                    "empty default output must not be forwarded"
                );

                let (routed_context, _) = test_port_rx
                    .recv()
                    .await
                    .expect("non-empty routed output")
                    .into_parts();
                send_nack(
                    &mut ctx,
                    routed_context,
                    SignalType::Logs,
                    "downstream routed error",
                    NackCause::NodeShutdown,
                )
                .await
                .expect("nack routed output");

                match completion_rx.recv().await.expect("upstream completion") {
                    PipelineCompletionMsg::DeliverNack { nack } => {
                        let (node_id, nack) =
                            next_nack(nack).expect("expected upstream subscriber");
                        assert_eq!(node_id, 999);
                        assert_eq!(nack.reason, "downstream routed error");
                        assert_eq!(nack.cause, NackCause::NodeShutdown)
                    }
                    other => panic!("expected DeliverNack, got {other:?}"),
                }
                assert!(
                    completion_rx.is_empty(),
                    "upstream must be NACKed exactly once"
                );
            })
            .validate(|_ctx| async move {});
    }

    /// Scenario: An OPL fork produces one empty named output and one non-empty named output.
    /// Guarantees: Only the non-empty route participates in and completes upstream ACK tracking.
    #[test]
    fn test_mixed_empty_and_non_empty_routed_outputs() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"logs |
        fork {
            where false |
            route_to "empty_port"
        }
        {
            route_to "data_port"
        }
        "#;
        let mut processor = try_create_with_opl_query(query, &runtime).expect("created processor");
        let empty_port_rx = set_pdata_sender("empty_port", &mut processor);
        let data_port_rx = set_pdata_sender("data_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(1);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(completion_tx);

                let input = to_otap_logs(vec![LogRecord::build().severity_text("ERROR").finish()]);
                let pdata = create_pdata_with_subscriber(input, Interests::ACKS, 1, 999);

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");
                assert!(
                    ctx.drain_pdata().await.is_empty(),
                    "empty default output must not be forwarded"
                );
                assert!(
                    empty_port_rx.is_empty(),
                    "empty routed output must not be forwarded"
                );

                let (data_context, mut data_payload) = data_port_rx
                    .recv()
                    .await
                    .expect("non-empty routed output")
                    .into_parts();
                assert_eq!(data_payload.num_items(), 1);
                send_ack(&mut ctx, data_context, SignalType::Logs)
                    .await
                    .expect("ack non-empty routed output");

                match completion_rx.recv().await.expect("upstream completion") {
                    PipelineCompletionMsg::DeliverAck { ack } => {
                        let (node_id, _) = next_ack(ack).expect("expected upstream subscriber");
                        assert_eq!(node_id, 999);
                    }
                    other => panic!("expected DeliverAck, got {other:?}"),
                }
                assert!(
                    completion_rx.is_empty(),
                    "empty route must not add a completion dependency"
                );
            })
            .validate(|_ctx| async move {});
    }

    /// Scenario: One input selects configured and unconfigured named output routes.
    /// Guarantees: Route validation is atomic and a later valid routed input can still be ACKed.
    #[test]
    fn test_unconfigured_route_prevents_partial_send_and_context_leak() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"logs
            | if (severity_text == "ERROR") {
                route_to "configured_port"
            } else if (severity_text == "INFO") {
                route_to "missing_port"
            }"#;
        let mut processor = try_create_with_config(
            json!({
                "opl_query": query,
                "inbound_request_limit": 1,
            }),
            &runtime,
        )
        .expect("created processor");
        let configured_port_rx = set_pdata_sender("configured_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(2);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(completion_tx);

                let failing_input = to_otap_logs(create_log_records(&["ERROR", "INFO"]));
                let failing_pdata = create_pdata_with_subscriber(
                    failing_input,
                    Interests::ACKS | Interests::NACKS,
                    1,
                    999,
                );
                let error = ctx
                    .process(Message::PData(failing_pdata))
                    .await
                    .expect_err("unconfigured route must fail");
                assert!(
                    error
                        .to_string()
                        .contains("output port name missing_port not configured")
                );
                assert!(
                    ctx.drain_pdata().await.is_empty(),
                    "default output must not be partially sent"
                );
                assert!(
                    configured_port_rx.is_empty(),
                    "configured route must not be partially sent"
                );
                assert!(
                    completion_rx.is_empty(),
                    "the processor error is completed by the runtime"
                );

                let valid_input =
                    to_otap_logs(vec![LogRecord::build().severity_text("ERROR").finish()]);
                let valid_pdata =
                    create_pdata_with_subscriber(valid_input, Interests::ACKS, 2, 999);
                ctx.process(Message::PData(valid_pdata))
                    .await
                    .expect("failed request must not retain inbound capacity");

                let (routed_context, _) = configured_port_rx
                    .recv()
                    .await
                    .expect("configured routed output")
                    .into_parts();
                send_ack(&mut ctx, routed_context, SignalType::Logs)
                    .await
                    .expect("ack configured routed output");

                match completion_rx.recv().await.expect("upstream completion") {
                    PipelineCompletionMsg::DeliverAck { ack } => {
                        let (node_id, _) = next_ack(ack).expect("expected upstream subscriber");
                        assert_eq!(node_id, 999);
                    }
                    other => panic!("expected DeliverAck, got {other:?}"),
                }
            })
            .validate(|_ctx| async move {});
    }

    #[test]
    fn test_conditional_on_signal_type() {
        // test ensure it will only operate on all signals
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"signals |
            if (is Log) {
                set attributes["is_log"] = true
            } else if (is Metric) {
                set attributes["is_metric"] = true
            } else if (is Span) {
                set attributes["is_span"] = true
            }"#;
        let processor = try_create_with_opl_query(query, &runtime).expect("created processor");

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let log_record = LogRecord::build().severity_text("ERROR").finish();
                let input = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(
                            InstrumentationScope::default(),
                            vec![log_record.clone()],
                        )],
                    )],
                }));
                let pdata = OtapPdata::new_default(input.clone().into());
                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                let span = Span::build()
                    .name("hello")
                    .trace_id([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
                    .span_id([0, 0, 0, 0, 0, 0, 0, 0])
                    .status(Status {
                        message: "hello".into(),
                        code: 0,
                    })
                    .finish();
                let input = otlp_to_otap(&OtlpProtoMessage::Traces(TracesData {
                    resource_spans: vec![ResourceSpans::new(
                        Resource::default(),
                        vec![ScopeSpans::new(
                            InstrumentationScope::default(),
                            vec![span.clone()],
                        )],
                    )],
                }));
                let pdata = OtapPdata::new_default(input.clone().into());
                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                let metric = Metric::build().name("my_metric").finish();
                let input = otlp_to_otap(&OtlpProtoMessage::Metrics(MetricsData {
                    resource_metrics: vec![ResourceMetrics::new(
                        Resource::default(),
                        vec![ScopeMetrics::new(
                            InstrumentationScope::default(),
                            vec![metric.clone()],
                        )],
                    )],
                }));
                let pdata = OtapPdata::new_default(input.clone().into());
                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                // check anything not routed get outputted to the default port
                let mut out = ctx
                    .drain_pdata()
                    .await
                    .into_iter()
                    .map(OtapPdata::payload)
                    .map(OtapArrowRecords::try_from_with_default)
                    .map(Result::unwrap)
                    .map(|otap_batch| otap_to_otlp(&otap_batch));

                let result = out.next().unwrap();
                let OtlpProtoMessage::Logs(output_logs) = result else {
                    panic!("expected logs, got {result:?}")
                };
                assert_eq!(
                    &output_logs.resource_logs[0].scope_logs[0].log_records[0],
                    &LogRecord {
                        attributes: vec![KeyValue::new("is_log", AnyValue::new_bool(true))],
                        ..log_record
                    }
                );

                let result = out.next().unwrap();
                let OtlpProtoMessage::Traces(output_traces) = result else {
                    panic!("expected trace, got {result:?}")
                };
                assert_eq!(
                    &output_traces.resource_spans[0].scope_spans[0].spans[0],
                    &Span {
                        attributes: vec![KeyValue::new("is_span", AnyValue::new_bool(true))],
                        ..span
                    }
                );

                let result = out.next().unwrap();
                let OtlpProtoMessage::Metrics(output_metrics) = result else {
                    panic!("expected metric, got {result:?}")
                };
                assert_eq!(
                    &output_metrics.resource_metrics[0].scope_metrics[0].metrics[0],
                    &Metric {
                        metadata: vec![KeyValue::new("is_metric", AnyValue::new_bool(true))],
                        ..metric
                    }
                )
            })
            .validate(|_ctx| async move {})
    }

    /// Scenario: A transform routes logs by severity to named and default outputs.
    /// Guarantees: Each log reaches the expected output and unused dictionary values are removed.
    #[test]
    fn test_conditional_route_to() {
        // test ensure it will only operate on all signals
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"logs
            | if (severity_text == "ERROR") {
                route_to "error_port"
            } else if (severity_text == "INFO") {
                route_to "info_port"
            }"#;
        let mut processor = try_create_with_opl_query(query, &runtime).expect("created processor");

        let error_port_rx = set_pdata_sender("error_port", &mut processor);
        let info_port_rx = set_pdata_sender("info_port", &mut processor);

        fn assert_logs_records_equal(otap_batch: &OtapArrowRecords, log_record: LogRecord) {
            let result = otap_to_otlp(otap_batch);
            match result {
                OtlpProtoMessage::Logs(logs) => {
                    assert_eq!(
                        &logs.resource_logs[0].scope_logs[0].log_records,
                        &[log_record]
                    )
                }
                _ => panic!("unexpected result"),
            }
        }

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let error_log_record = LogRecord::build().severity_text("ERROR").finish();
                let info_log_record = LogRecord::build().severity_text("INFO").finish();
                let other_log_record = LogRecord::build().severity_text("DEBUG").finish();
                let input = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(
                            InstrumentationScope::default(),
                            vec![
                                error_log_record.clone(),
                                info_log_record.clone(),
                                other_log_record.clone(),
                            ],
                        )],
                    )],
                }));
                let pdata = OtapPdata::new_default(input.clone().into());
                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                // check anything not routed get outputted to the default port
                let out = ctx.drain_pdata().await;
                let default_result = out
                    .first()
                    .expect("one result")
                    .payload_ref()
                    .otap_ref()
                    .expect("expected native OTAP output");
                assert_logs_records_equal(default_result, other_log_record);

                // check error log record got routed to correct out port
                let mut routed = Vec::new();
                while let Ok(msg) = error_port_rx.try_recv() {
                    routed.push(msg);
                }
                assert_eq!(routed.len(), 1);
                let (_context, payload) = routed.pop().unwrap().into_parts();
                let result = payload.otap_ref().expect("expected native OTAP output");
                // ensure the routed record was "sanitized"
                let logs_batch = result.get(ArrowPayloadType::Logs).unwrap();
                let severity_text_col = logs_batch
                    .column_by_name(consts::SEVERITY_TEXT)
                    .unwrap()
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt8Type>>()
                    .unwrap();
                let eq_filtered_val =
                    eq(severity_text_col.values(), &StringArray::new_scalar("INFO")).unwrap();
                assert_eq!(eq_filtered_val.true_count(), 0);

                // ensure the routed record equals what was expected
                assert_logs_records_equal(result, error_log_record);

                // check info log record got routed to correct out port
                let mut routed = Vec::new();
                while let Ok(msg) = info_port_rx.try_recv() {
                    routed.push(msg);
                }
                assert_eq!(routed.len(), 1);
                let (_context, payload) = routed.pop().unwrap().into_parts();
                let result = payload.otap_ref().expect("expected native OTAP output");
                assert_logs_records_equal(result, info_log_record);
            })
            .validate(|_ctx| async move {})
    }

    /// Scenario: an OPL program conditionally routes batches based on whether some transport
    /// header is present in the batch metadata
    /// Guarantees: pipeline is planned executed with the correct metadata and context entry
    /// types such that the batches are correctly routed by determination of header presence
    #[test]
    fn test_route_conditionally_based_on_transport_header_presence() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"signals | if (has_transport_header("foo")) {
            route_to "has_header"
        } else {
            route_to "no_header"
        }
        "#;

        let mut processor = try_create_with_opl_query(query, &runtime).expect("created processor");
        let has_header_rx = set_pdata_sender("has_header", &mut processor);
        let no_header_rx = set_pdata_sender("no_header", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                // create one batch that has the transport header
                let batch1 = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(vec![
                    LogRecord::build().event_name("batch1").finish(),
                ])));

                let mut transport_headers = TransportHeaders::new();
                transport_headers.push(TransportHeader::text(
                    ContextEntryName::try_from("foo").unwrap(),
                    "bar".to_string(),
                ));

                let context =
                    Context::default().with_metadata(headers_metadata(&transport_headers));
                let pdata1 = OtapPdata::new(context, batch1.into());

                // create another batch that doesn't have the transport header
                let batch2 = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(vec![
                    LogRecord::build().event_name("batch2").finish(),
                ])));
                let pdata2 = OtapPdata::new_default(batch2.into());

                ctx.process(Message::PData(pdata1.clone())).await.unwrap();
                ctx.process(Message::PData(pdata2.clone())).await.unwrap();

                let out = ctx.drain_pdata().await;
                assert!(out.is_empty()); // everything routed

                let has_header_batch = has_header_rx.try_recv().unwrap();
                assert_eq!(
                    pdata1.payload_ref().otap_ref().unwrap(),
                    has_header_batch.payload_ref().otap_ref().unwrap()
                );

                let no_header_batch = no_header_rx.try_recv().unwrap();
                assert_eq!(
                    pdata2.payload_ref().otap_ref().unwrap(),
                    no_header_batch.payload_ref().otap_ref().unwrap()
                );
            })
            .validate(|_ctx| async move {});
    }

    /// Scenario: a KQL query filters batches based on whether a transport header is present
    /// in the batch metadata
    /// Guarantees: batches with the header pass through; batches without it are dropped
    #[test]
    fn test_filter_batches_by_transport_header_presence_kql() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let processor =
            try_create_with_kql_query(r#"logs | where has_transport_header("foo")"#, &runtime)
                .expect("created processor");

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                // batch with the transport header -- should pass through
                let batch1 = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(vec![
                    LogRecord::build().event_name("has_header").finish(),
                ])));
                let mut transport_headers = TransportHeaders::new();
                transport_headers.push(TransportHeader::text(
                    ContextEntryName::try_from("foo").unwrap(),
                    "bar".to_string(),
                ));
                let context =
                    Context::default().with_metadata(headers_metadata(&transport_headers));
                let pdata1 = OtapPdata::new(context, batch1.into());

                // batch without the transport header -- should be filtered out
                let batch2 = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(vec![
                    LogRecord::build().event_name("no_header").finish(),
                ])));
                let pdata2 = OtapPdata::new_default(batch2.into());

                ctx.process(Message::PData(pdata1.clone())).await.unwrap();
                ctx.process(Message::PData(pdata2)).await.unwrap();

                let out = ctx.drain_pdata().await;
                assert_eq!(out.len(), 1, "only the batch with the header should pass");
                assert_eq!(
                    pdata1.payload_ref().otap_ref().unwrap(),
                    out[0].payload_ref().otap_ref().unwrap()
                );
            })
            .validate(|_ctx| async move {});
    }

    /// Scenario: an OPL query filters data points based on whether a transport header is present
    /// in the batch metadata
    /// Guarantees: batches with the header pass through their data points whereas batches without
    /// it have all their data points removed.
    #[test]
    fn test_filter_metric_data_points_by_header_presence() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let processor = try_create_with_opl_query(
            r#"metrics | apply data_points {
                where has_transport_header("foo")
            }"#,
            &runtime,
        )
        .unwrap();

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let metric = Metric::build()
                    .data_gauge(Gauge {
                        data_points: vec![
                            NumberDataPoint::build().value_int(5).finish(),
                            NumberDataPoint::build().value_int(1).finish(),
                            NumberDataPoint::build().value_int(4).finish(),
                        ],
                    })
                    .finish();
                let batch = otlp_to_otap(&OtlpProtoMessage::Metrics(to_metrics_data(vec![metric])));

                let mut transport_headers = TransportHeaders::new();
                transport_headers.push(TransportHeader::text(
                    ContextEntryName::try_from("foo").unwrap(),
                    "bar".to_string(),
                ));
                let context =
                    Context::default().with_metadata(headers_metadata(&transport_headers));
                let pdata1 = OtapPdata::new(context, batch.clone().into());

                // create another batch that doesn't have the transport header
                let pdata2 = OtapPdata::new_default(batch.into());

                ctx.process(Message::PData(pdata1.clone())).await.unwrap();
                ctx.process(Message::PData(pdata2.clone())).await.unwrap();

                let out = ctx.drain_pdata().await;
                assert_eq!(out.len(), 2);

                // assert all dat data points retained from batch that had the header
                assert_eq!(out[0].payload_ref().otap_ref().unwrap().num_items(), 3);

                // assert no data points retained from batch that doesn't have the header
                assert_eq!(out[1].payload_ref().otap_ref().unwrap().num_items(), 0);
            })
            .validate(|_ctx| async move {})
    }

    /// Scenario: an OPL program conditionally routes batches based on the string value of a
    /// transport header
    /// Guarantees: transport_header_string_value is correctly planned and executed through the
    /// full transform processor lifecycle including context declaration and node binding wiring
    #[test]
    fn test_route_based_on_transport_header_string_value() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"signals | if (transport_header_string_value("tenant") == "acme") {
            route_to "acme_route"
        } else {
            route_to "other_route"
        }
        "#;

        let mut processor = try_create_with_opl_query(query, &runtime).expect("created processor");
        let acme_rx = set_pdata_sender("acme_route", &mut processor);
        let other_rx = set_pdata_sender("other_route", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                // batch with tenant=acme header -- should route to acme_route
                let batch1 = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(vec![
                    LogRecord::build().event_name("acme_batch").finish(),
                ])));
                let mut transport_headers = TransportHeaders::new();
                transport_headers.push(TransportHeader::text(
                    ContextEntryName::try_from("tenant").unwrap(),
                    "acme".to_string(),
                ));
                let context =
                    Context::default().with_metadata(headers_metadata(&transport_headers));
                let pdata1 = OtapPdata::new(context, batch1.into());

                // batch with tenant=other header -- should route to other_route
                let batch2 = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(vec![
                    LogRecord::build().event_name("other_batch").finish(),
                ])));
                let mut transport_headers = TransportHeaders::new();
                transport_headers.push(TransportHeader::text(
                    ContextEntryName::try_from("tenant").unwrap(),
                    "other".to_string(),
                ));
                let context =
                    Context::default().with_metadata(headers_metadata(&transport_headers));
                let pdata2 = OtapPdata::new(context, batch2.into());

                ctx.process(Message::PData(pdata1.clone())).await.unwrap();
                ctx.process(Message::PData(pdata2.clone())).await.unwrap();

                let out = ctx.drain_pdata().await;
                assert!(out.is_empty(), "everything should be routed");

                let acme_batch = acme_rx.try_recv().unwrap();
                assert_eq!(
                    pdata1.payload_ref().otap_ref().unwrap(),
                    acme_batch.payload_ref().otap_ref().unwrap()
                );

                let other_batch = other_rx.try_recv().unwrap();
                assert_eq!(
                    pdata2.payload_ref().otap_ref().unwrap(),
                    other_batch.payload_ref().otap_ref().unwrap()
                );
            })
            .validate(|_ctx| async move {});
    }

    #[test]
    fn test_fork_with_route_to() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"logs |
        fork {
            where severity_text == "ERROR" |
            route_to "errors_only_port"
        }
        {
            set attributes["x"] = "foo" |
            route_to "decorated_everything"
        }
        "#;

        let mut processor = try_create_with_opl_query(query, &runtime).unwrap();
        let error_port = set_pdata_sender("errors_only_port", &mut processor);
        let everything_port = set_pdata_sender("decorated_everything", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let log_records = vec![
                    LogRecord::build()
                        .severity_text("ERROR")
                        .event_name("event1")
                        .finish(),
                    LogRecord::build()
                        .severity_text("WARN")
                        .event_name("event1")
                        .finish(),
                ];
                let pdata = OtapPdata::new_default(
                    otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records))).into(),
                );

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                assert!(
                    ctx.drain_pdata().await.is_empty(),
                    "empty default output must not be forwarded"
                );

                // assert on what came out of the error out port
                let mut routed = Vec::new();
                while let Ok(msg) = error_port.try_recv() {
                    routed.push(msg);
                }
                assert_eq!(routed.len(), 1);
                let (_, r) = routed.pop().unwrap().into_parts();
                let OtlpProtoMessage::Logs(logs_data) =
                    otap_to_otlp(&r.try_into_with_default().unwrap())
                else {
                    panic!("unexpected signal type from result")
                };
                assert_eq!(logs_data.resource_logs.len(), 1);
                assert_eq!(logs_data.resource_logs[0].scope_logs.len(), 1);
                assert_eq!(
                    &logs_data.resource_logs[0].scope_logs[0].log_records,
                    &[LogRecord::build()
                        .severity_text("ERROR")
                        .event_name("event1")
                        .finish()]
                );

                // assert on what came out of the everything out port
                let mut routed = Vec::new();
                while let Ok(msg) = everything_port.try_recv() {
                    routed.push(msg);
                }
                assert_eq!(routed.len(), 1);
                let (_, r) = routed.pop().unwrap().into_parts();
                let OtlpProtoMessage::Logs(logs_data) =
                    otap_to_otlp(&r.try_into_with_default().unwrap())
                else {
                    panic!("unexpected signal type from result")
                };
                assert_eq!(logs_data.resource_logs.len(), 1);
                assert_eq!(logs_data.resource_logs[0].scope_logs.len(), 1);
                assert_eq!(
                    &logs_data.resource_logs[0].scope_logs[0].log_records,
                    &[
                        LogRecord::build()
                            .severity_text("ERROR")
                            .event_name("event1")
                            .attributes(vec![KeyValue::new("x", AnyValue::new_string("foo"))])
                            .finish(),
                        LogRecord::build()
                            .severity_text("WARN")
                            .event_name("event1")
                            .attributes(vec![KeyValue::new("x", AnyValue::new_string("foo"))])
                            .finish(),
                    ]
                );
            })
            .validate(|_ctx| async move {})
    }

    #[test]
    fn test_ack_nack_with_subscribers_no_routing() {
        // Smoke test to ensure Ack/Nack handling works correctly when there are subscribers.
        // This verifies that the context tracking mechanism properly preserves subscriber
        // information through the transform processor, allowing proper Ack/Nack propagation.
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = "logs | where severity_text == \"INFO\"";
        let processor = try_create_with_kql_query(query, &runtime).expect("created processor");

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                // Enable source node tagging to simulate multi-source wiring
                ctx.set_source_tagging(SourceTagging::Enabled);

                // Create a log record
                let log_records = vec![LogRecord::build().severity_text("INFO").finish()];

                let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(
                            InstrumentationScope::default(),
                            log_records.clone(),
                        )],
                    )],
                }));

                // Create pdata with a subscriber - this simulates an upstream component
                // that wants to be notified when processing completes
                let pdata = OtapPdata::new_default(otap_batch.into()).test_subscribe_to(
                    Interests::ACKS,
                    TestCallData::new_with(1, 0).into(),
                    999,
                );

                let (mut inbound_context, payload) = pdata.into_parts();
                let pdata = OtapPdata::new(inbound_context.clone(), payload);

                // Process the message through the transform processor
                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                // Drain output and verify message was transformed and emitted
                let mut output = ctx.drain_pdata().await;
                assert_eq!(output.len(), 1, "Should emit one transformed message");

                let outbound_pdata = output.pop().unwrap();

                let (outbound_context, _payload) = outbound_pdata.clone().into_parts();

                // assert that since the pipeline did no routing, the outbound context should be
                // same as the inbound (after adding the processor's source node)
                assert_eq!(inbound_context.source_node(), Some(999));
                assert_eq!(outbound_context.source_node(), Some(0));
                inbound_context.set_source_node(0);
                assert_eq!(inbound_context, outbound_context);
                assert!(outbound_context.has_ack_or_nack_subscribers());
            })
            .validate(|_ctx| async move {})
    }

    #[test]
    fn test_multi_source_tags_nonzero_node_id() {
        // When needs_source_tag is enabled (simulating multi-source wiring), the
        // processor should push a source-node frame with its own (non-zero) node ID
        // and empty interests onto the context stack.
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = "logs | where severity_text == \"INFO\"";

        // Build the processor with node index 5 (non-zero) by allocating 6 node IDs.
        let nodes = test_nodes(vec!["n0", "n1", "n2", "n3", "n4", "transform-processor"]);
        let node_id = nodes[5].clone();
        assert_eq!(node_id.index, 5);

        let mut node_config = NodeUserConfig::new_processor_config(TRANSFORM_PROCESSOR_URN);
        node_config.config = json!({ "kql_query": query });
        node_config.default_output = Some(TEST_OUT_PORT_NAME.into());

        let telemetry_registry_handle = runtime.metrics_registry();
        let controller_context = ControllerContext::new(telemetry_registry_handle);
        let pipeline_context = controller_context.pipeline_context_with(
            "group_id".into(),
            "pipeline_id".into(),
            0,
            1,
            0,
        );
        let processor = create_transform_processor(
            pipeline_context,
            node_id,
            Arc::new(node_config),
            runtime.config(),
            &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
        )
        .expect("created processor");

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                // Enable source node tagging to simulate multi-source wiring
                ctx.set_source_tagging(SourceTagging::Enabled);

                let log_records = vec![LogRecord::build().severity_text("INFO").finish()];
                let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(
                            InstrumentationScope::default(),
                            log_records.clone(),
                        )],
                    )],
                }));

                // Subscribe at node 999 with ACK interest
                let pdata = OtapPdata::new_default(otap_batch.into()).test_subscribe_to(
                    Interests::ACKS,
                    TestCallData::new_with(1, 0).into(),
                    999,
                );

                let (inbound_context, payload) = pdata.into_parts();
                assert_eq!(inbound_context.source_node(), Some(999));

                let pdata = OtapPdata::new(inbound_context, payload);
                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                let mut output = ctx.drain_pdata().await;
                assert_eq!(output.len(), 1, "Should emit one transformed message");

                let outbound_pdata = output.pop().unwrap();

                // The processor at node 5 should have tagged the outbound source.
                assert_eq!(outbound_pdata.get_source_node(), Some(5));
                // The original ACK subscriber should still be present.
                assert!(outbound_pdata.has_ack_or_nack_interests());

                // Behavior check: ACK unwinds back to the original subscriber.
                let (node_id, ack) = next_ack(AckMsg::new(outbound_pdata))
                    .expect("expected ACK subscriber after transform");
                assert_eq!(node_id, 999);
                let got_calldata: TestCallData = ack
                    .unwind
                    .route
                    .calldata
                    .try_into()
                    .expect("expected TestCallData in unwind route");
                assert_eq!(got_calldata, TestCallData::new_with(1, 0));
            })
            .validate(|_ctx| async move {})
    }

    #[test]
    fn test_ack_with_subscribers_with_routing() {
        // test to ensure we don't Ack the inbound batch until all outbound batches have been Ack'd
        // in the case that the inbound batch has subscribers
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"logs
            | if (severity_text == "ERROR") {
                route_to "error_port"
            } else if (severity_text == "INFO") {
                route_to "info_port"
            }"#;
        let mut processor = try_create_with_opl_query(query, &runtime).expect("created processor");

        let error_port_rx = set_pdata_sender("error_port", &mut processor);
        let info_port_rx = set_pdata_sender("info_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let log_records = create_log_records(&["ERROR", "INFO", "DEBUG"]);
                let input = to_otap_logs(log_records);

                let upstream_node_id = 999;
                let pdata = create_pdata_with_subscriber(
                    input.clone(),
                    Interests::ACKS,
                    1,
                    upstream_node_id,
                );

                // preserve the inbound context for later
                let (inbound_context, payload) = pdata.into_parts();
                let pdata = OtapPdata::new(inbound_context.clone(), payload);

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                // assert that since some routing (splitting of the batch) did occur, we get a
                // new context
                let (outbound_context1, _) = ctx.drain_pdata().await.pop().unwrap().into_parts();
                assert_ne!(inbound_context, outbound_context1);

                let (outbound_context2, _) = error_port_rx.recv().await.unwrap().into_parts();
                let (outbound_context3, _) = info_port_rx.recv().await.unwrap().into_parts();

                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, mut pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                // now we'll Ack the outbound messages and ensure that we eventually emit an ack
                // for the inbound message
                send_ack(&mut ctx, outbound_context1, SignalType::Logs)
                    .await
                    .unwrap();
                // no ack b/c not all outbound are ack'd
                assert!(pipeline_completion_rx.is_empty());

                send_ack(&mut ctx, outbound_context2, SignalType::Logs)
                    .await
                    .unwrap();
                // still no ack b/c not all outbound are ack'd
                assert!(pipeline_completion_rx.is_empty());

                send_ack(&mut ctx, outbound_context3, SignalType::Logs)
                    .await
                    .unwrap();
                // now we've ack'd all three outbound, so it should emit an Ack message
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

    /// Scenario: an inbound batch carrying transport headers and a peer address is
    /// split across the default output port and two routed output ports.
    /// Guarantees: every outbound batch carries the originating request's transport
    /// headers and peer address, while the inbound Ack frames stay behind so the
    /// upstream node is still Ack'd exactly once after all outbound batches settle.
    #[test]
    fn test_split_batch_retains_inbound_request_metadata() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"logs
            | if (severity_text == "ERROR") {
                route_to "error_port"
            } else if (severity_text == "INFO") {
                route_to "info_port"
            }"#;
        let mut processor = try_create_with_opl_query(query, &runtime).expect("created processor");

        let error_port_rx = set_pdata_sender("error_port", &mut processor);
        let info_port_rx = set_pdata_sender("info_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let peer_addr: SocketAddr = "10.0.0.1:5005".parse().unwrap();
                let mut headers = TransportHeaders::new();
                headers.push(TransportHeader::captured(
                    context_name("tenant"),
                    "x-tenant",
                    true,
                    ValueKind::Text,
                    "acme".as_bytes(),
                ));

                let upstream_node_id = 999;
                let pdata = create_pdata_with_subscriber(
                    to_otap_logs(create_log_records(&["ERROR", "INFO", "DEBUG"])),
                    Interests::ACKS,
                    1,
                    upstream_node_id,
                )
                .with_metadata(
                    ContextFixture::builder()
                        .capture(&headers)
                        .retain_original_names()
                        .compile_standalone()
                        .form_captured(&headers, Some(peer_addr)),
                );

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                // DEBUG stays on the default port, ERROR and INFO are routed
                let (default_ctx, _) = ctx.drain_pdata().await.pop().unwrap().into_parts();
                let (error_ctx, _) = error_port_rx.recv().await.unwrap().into_parts();
                let (info_ctx, _) = info_port_rx.recv().await.unwrap().into_parts();

                for (port, context) in [
                    ("default", &default_ctx),
                    ("error_port", &error_ctx),
                    ("info_port", &info_ctx),
                ] {
                    assert_eq!(
                        captured_headers(context.metadata()).expect("transport headers retained"),
                        headers,
                        "{port} lost the inbound transport headers"
                    );
                    assert_eq!(
                        peer(context.metadata()),
                        Some(peer_addr),
                        "{port} lost the inbound peer address"
                    );
                }

                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, mut pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                send_ack(&mut ctx, default_ctx, SignalType::Logs)
                    .await
                    .unwrap();
                assert!(pipeline_completion_rx.is_empty());
                send_ack(&mut ctx, error_ctx, SignalType::Logs)
                    .await
                    .unwrap();
                assert!(pipeline_completion_rx.is_empty());
                send_ack(&mut ctx, info_ctx, SignalType::Logs)
                    .await
                    .unwrap();

                match pipeline_completion_rx.recv().await.unwrap() {
                    PipelineCompletionMsg::DeliverAck { ack } => {
                        let (node_id, _ack) = next_ack(ack).expect("expected ack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                    }
                    other => panic!("got unexpected pipeline ctrl message {other:?}"),
                };
                assert!(
                    pipeline_completion_rx.is_empty(),
                    "upstream must be Ack'd once, not once per outbound batch"
                );
            })
            .validate(|_ctx| async move {})
    }

    #[test]
    fn test_nack_with_subscribers_with_routing_downstream_routed_error() {
        // test that the inbound batch will be Nack'd with the reason from a downstream routed
        // batch that was Nack'd by something downstreams
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"logs
            | if (severity_text == "ERROR") {
                route_to "error_port"
            }
            "#;
        let mut processor = try_create_with_opl_query(query, &runtime).expect("created processor");
        let error_port_rx = set_pdata_sender("error_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, _pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                let log_records = create_log_records(&["ERROR", "INFO"]);
                let input = to_otap_logs(log_records);

                let upstream_node_id = 999;
                let pdata = create_pdata_with_subscriber(
                    input.clone(),
                    Interests::ACKS | Interests::NACKS,
                    1,
                    upstream_node_id,
                );

                // preserve the inbound context for later
                let (inbound_context, payload) = pdata.into_parts();
                let pdata = OtapPdata::new(inbound_context.clone(), payload);

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                // get the outbound context from the default output port
                let (outbound_ctx_default, _) = ctx.drain_pdata().await.pop().unwrap().into_parts();
                assert_ne!(inbound_context, outbound_ctx_default);

                // get the outbound context from the routed output port
                let (outbound_ctx_routed, _) = error_port_rx.recv().await.unwrap().into_parts();

                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, mut pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                // simulate an Ack coming from the message that got sent on the default output port
                send_ack(&mut ctx, outbound_ctx_default, SignalType::Logs)
                    .await
                    .unwrap();
                // ensure we haven't Ack'd yet b/c there are still outstanding outbound messages
                assert!(pipeline_completion_rx.is_empty());

                // simulate a Nack coming from the message that got routed
                send_nack(
                    &mut ctx,
                    outbound_ctx_routed,
                    SignalType::Logs,
                    "downstream routed error",
                    NackCause::Refused,
                )
                .await
                .unwrap();

                // now ensure that we receive a Nack for the inbound b/c one of the downstream
                // routed messages was Nack'd
                let nack_msg = pipeline_completion_rx.recv().await.unwrap();
                match nack_msg {
                    PipelineCompletionMsg::DeliverNack { nack } => {
                        let (node_id, nack) = next_nack(nack).expect("expected nack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                        assert_eq!(nack.reason, "downstream routed error");
                        assert_eq!(nack.cause, NackCause::Refused)
                    }
                    other => {
                        panic!("got unexpected pipeline ctrl message {other:?}")
                    }
                };
            })
            .validate(|_ctx| async move {})
    }

    #[test]
    fn test_nack_with_subscribers_with_routing_downstream_default_error() {
        // Test that we correctly Nack the inbound message when the batch that gets sent
        // via the default output port is Nack'd by something downstream of this processor
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"logs
            | if (severity_text == "ERROR") {
                route_to "error_port"
            }
            "#;
        let mut processor = try_create_with_opl_query(query, &runtime).expect("created processor");
        let error_port_rx = set_pdata_sender("error_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, _pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                let log_records = create_log_records(&["ERROR", "INFO"]);
                let input = to_otap_logs(log_records);

                let upstream_node_id = 999;
                let pdata = create_pdata_with_subscriber(
                    input.clone(),
                    Interests::ACKS | Interests::NACKS,
                    1,
                    upstream_node_id,
                );

                // preserve the inbound context for later
                let (inbound_context, payload) = pdata.into_parts();
                let pdata = OtapPdata::new(inbound_context.clone(), payload);

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                // get the outbound context from the default output port
                let (outbound_ctx_default, _) = ctx.drain_pdata().await.pop().unwrap().into_parts();
                assert_ne!(inbound_context, outbound_ctx_default);

                // get the outbound context from the routed output port
                let (outbound_ctx_routed, _) = error_port_rx.recv().await.unwrap().into_parts();

                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, mut pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                // simulate an Nack coming from the message that got sent on the default output port
                send_nack(
                    &mut ctx,
                    outbound_ctx_default,
                    SignalType::Logs,
                    "downstream default error",
                    NackCause::RouteFull,
                )
                .await
                .unwrap();
                // ensure we haven't Ack'd yet b/c there are still outstanding outbound messages
                assert!(pipeline_completion_rx.is_empty());

                // simulate a Ack coming from the message that got routed
                send_ack(&mut ctx, outbound_ctx_routed, SignalType::Logs)
                    .await
                    .unwrap();

                // now ensure that we receive a Nack for the inbound b/c one of the downstream
                // messages sent on the default output port were Nack'd
                let nack_msg = pipeline_completion_rx.recv().await.unwrap();
                match nack_msg {
                    PipelineCompletionMsg::DeliverNack { nack } => {
                        let (node_id, nack) = next_nack(nack).expect("expected nack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                        assert_eq!(nack.reason, "downstream default error");
                        assert_eq!(nack.cause, NackCause::RouteFull)
                    }
                    other => {
                        panic!("got unexpected pipeline ctrl message {other:?}")
                    }
                };
            })
            .validate(|_ctx| async move {})
    }

    /// Scenario: A routed transform exhausts its configured outbound context capacity.
    /// Guarantees: The partial dispatch fails once with the outbound-capacity classification.
    #[test]
    fn test_ack_nack_full_contexts_outbound_slots_for_routed_batch() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let telemetry_registry = runtime.metrics_registry();
        let metrics_reporter = runtime.metrics_reporter();
        let query = r#"logs
            | if (severity_text == "ERROR") {
                route_to "error_port"
            }
            "#;

        let mut processor = try_create_with_config(
            json!({
                "opl_query": query,
                "outbound_request_limit": 1,
            }),
            &runtime,
        )
        .unwrap();
        let error_port_rx = set_pdata_sender("error_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, _pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                let log_records = create_log_records(&["ERROR", "INFO"]);
                let input = to_otap_logs(log_records);

                let upstream_node_id = 999;
                let pdata = create_pdata_with_subscriber(
                    input.clone(),
                    Interests::ACKS | Interests::NACKS,
                    1,
                    upstream_node_id,
                );

                // preserve the inbound context for later
                let (inbound_context, payload) = pdata.into_parts();
                let pdata = OtapPdata::new(inbound_context.clone(), payload);

                // try to process the message. This should return an error b/c only 1
                // outbound slot is available, but two outbound batches will be produced
                let err = ctx
                    .process(Message::PData(pdata))
                    .await
                    .expect_err("process error");
                assert!(err.to_string().contains("outbound slots not available"));

                // we should still have sent the first batch produced
                let (outbound_ctx_default, _) = ctx.drain_pdata().await.pop().unwrap().into_parts();
                assert_ne!(inbound_context, outbound_ctx_default);

                // the second batch, which will have been routed, will not have been sent due to
                // insufficient outbound slots
                assert!(error_port_rx.is_empty());

                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, mut pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                // because there's only one outbound message, if this message gets Ack'd, we should
                // then Nack the inbound batch b/c some part of it was not processed
                send_ack(&mut ctx, outbound_ctx_default, SignalType::Logs)
                    .await
                    .unwrap();

                let nack_msg = pipeline_completion_rx.try_recv().unwrap();
                match nack_msg {
                    PipelineCompletionMsg::DeliverNack { nack } => {
                        let (node_id, nack) = next_nack(nack).expect("expected nack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                        assert_eq!(nack.reason, "outbound slots were not available");
                        assert_eq!(nack.cause, NackCause::RouteFull);
                    }
                    other => {
                        panic!("got unexpected pipeline ctrl message {other:?}")
                    }
                };

                ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                    metrics_reporter,
                }))
                .await
                .expect("collect transform metrics");
            })
            .validate(|_ctx| async move {
                telemetry_registry
                    .flush_pending_metrics()
                    .await
                    .expect("flush transform metrics");

                let points = transform_metric_points(&telemetry_registry);
                assert_eq!(
                    transform_metric_value(
                        &points,
                        "operations",
                        &[
                            ("language", "opl"),
                            ("signal", "logs"),
                            ("outcome", "failure"),
                        ],
                    ),
                    Some(1)
                );
                assert_eq!(
                    transform_metric_value(
                        &points,
                        "failures",
                        &[
                            ("language", "opl"),
                            ("signal", "logs"),
                            ("error.type", "outbound_capacity"),
                        ],
                    ),
                    Some(1)
                );
            })
    }

    /// Scenario: Two named outputs share one outbound slot while the default output is empty.
    /// Guarantees: ACKing the one dispatched route NACKs upstream after the second route fails.
    #[test]
    fn test_routed_only_partial_send_nacks_after_dispatched_route_completes() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"logs |
        fork {
            route_to "first_port"
        }
        {
            route_to "second_port"
        }
        "#;
        let mut processor = try_create_with_config(
            json!({
                "opl_query": query,
                "outbound_request_limit": 1,
            }),
            &runtime,
        )
        .expect("created processor");
        let first_port_rx = set_pdata_sender("first_port", &mut processor);
        let second_port_rx = set_pdata_sender("second_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(1);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(completion_tx);

                let input = to_otap_logs(vec![LogRecord::build().severity_text("ERROR").finish()]);
                let pdata =
                    create_pdata_with_subscriber(input, Interests::ACKS | Interests::NACKS, 1, 999);

                let error = ctx
                    .process(Message::PData(pdata))
                    .await
                    .expect_err("second route must exhaust outbound capacity");
                assert!(error.to_string().contains("outbound slots not available"));
                assert!(
                    ctx.drain_pdata().await.is_empty(),
                    "empty default output must not be forwarded"
                );

                let (first_context, _) = first_port_rx
                    .recv()
                    .await
                    .expect("first routed output")
                    .into_parts();
                assert!(
                    second_port_rx.is_empty(),
                    "second route must not be dispatched without an outbound slot"
                );
                assert!(
                    completion_rx.is_empty(),
                    "upstream completion must wait for the dispatched route"
                );

                send_ack(&mut ctx, first_context, SignalType::Logs)
                    .await
                    .expect("ack dispatched route");

                match completion_rx.recv().await.expect("upstream completion") {
                    PipelineCompletionMsg::DeliverNack { nack } => {
                        let (node_id, nack) =
                            next_nack(nack).expect("expected upstream subscriber");
                        assert_eq!(node_id, 999);
                        assert_eq!(nack.reason, "outbound slots were not available");
                        assert_eq!(nack.cause, NackCause::RouteFull);
                    }
                    other => panic!("expected DeliverNack, got {other:?}"),
                }
            })
            .validate(|_ctx| async move {});
    }

    #[test]
    fn test_ack_nack_full_contexts_outbound_slots_for_default_batch() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"logs
            | if (severity_text == "ERROR") {
                route_to "error_port"
            }
            "#;

        let mut processor = try_create_with_config(
            json!({
                "opl_query": query,
                "inbound_request_limit": 2,
                "outbound_request_limit": 2,
            }),
            &runtime,
        )
        .unwrap();
        let error_port_rx = set_pdata_sender("error_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, _pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                let log_records = create_log_records(&["ERROR", "INFO"]);
                let input = to_otap_logs(log_records);

                let upstream_node_id = 999;
                let pdata = create_pdata_with_subscriber(
                    input.clone(),
                    Interests::ACKS | Interests::NACKS,
                    1,
                    upstream_node_id,
                );

                // send a first batch that should fill up the slot map
                ctx.process(Message::PData(pdata)).await.unwrap();

                // send another pdata - this should fail b/c the outbound slot map is full
                let pdata = OtapPdata::new_default(input.clone().into()).test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::new_with(1, 0).into(),
                    upstream_node_id,
                );
                let err = ctx
                    .process(Message::PData(pdata))
                    .await
                    .expect_err("process error");
                assert!(err.to_string().contains("outbound slots not available"));

                // now drain and ack the messages from the first batch to clear out the slot map
                let (outbound_ctx_default, _) = ctx.drain_pdata().await.pop().unwrap().into_parts();
                let (outbound_ctx_routed, _) = error_port_rx.recv().await.unwrap().into_parts();

                for pdata_ctx in [outbound_ctx_default, outbound_ctx_routed] {
                    send_ack(&mut ctx, pdata_ctx, SignalType::Logs)
                        .await
                        .unwrap();
                }

                // send another pdata and it should succeed b/c the slot map is cleared out
                let pdata = create_pdata_with_subscriber(
                    input.clone(),
                    Interests::ACKS | Interests::NACKS,
                    1,
                    upstream_node_id,
                );
                ctx.process(Message::PData(pdata)).await.unwrap();

                // send yet another failed batch -- we do this to ensure that when we returned
                // an error for the first failed batch, that we cleared the inbound slot. If
                // we didn't, we'd see an error saying the inbound slot cannot be allocated
                let pdata = create_pdata_with_subscriber(
                    input.clone(),
                    Interests::ACKS | Interests::NACKS,
                    1,
                    upstream_node_id,
                );
                let err = ctx
                    .process(Message::PData(pdata))
                    .await
                    .expect_err("process error");
                assert!(err.to_string().contains("outbound slots not available"));
            })
            .validate(|_ctx| async move {})
    }

    #[test]
    fn test_ack_nack_full_contexts_inbound_slots() {
        // Test that when inbound slots are full, the processor returns an error
        // and properly cleans up so subsequent requests can succeed once slots are freed
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"logs
            | if (severity_text == "ERROR") {
                route_to "error_port"
            }
            "#;

        let mut processor = try_create_with_config(
            json!({
                "opl_query": query,
                "inbound_request_limit": 1,
                "outbound_request_limit": 10,
            }),
            &runtime,
        )
        .unwrap();
        let error_port_rx = set_pdata_sender("error_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (pipeline_completion_tx, _pipeline_completion_rx) =
                    pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(pipeline_completion_tx);

                let log_records = create_log_records(&["ERROR", "INFO"]);
                let input = to_otap_logs(log_records);

                let upstream_node_id = 999;

                // Send first batch - this should fill the single inbound slot
                let pdata1 = create_pdata_with_subscriber(
                    input.clone(),
                    Interests::ACKS | Interests::NACKS,
                    1,
                    upstream_node_id,
                );
                ctx.process(Message::PData(pdata1)).await.unwrap();

                // Try to send another batch - this should fail because inbound slot is full
                let pdata2 = create_pdata_with_subscriber(
                    input.clone(),
                    Interests::ACKS | Interests::NACKS,
                    2,
                    upstream_node_id,
                );
                let err = ctx
                    .process(Message::PData(pdata2))
                    .await
                    .expect_err("should fail when inbound slots full");
                assert!(
                    err.to_string().contains("inbound slots not available"),
                    "Expected inbound slots error, got: {}",
                    err
                );

                // Collect the outbound messages from the first batch
                let (outbound_ctx_default, _) = ctx.drain_pdata().await.pop().unwrap().into_parts();
                let (outbound_ctx_routed, _) = error_port_rx.recv().await.unwrap().into_parts();

                // Ack both outbound messages to free the inbound slot
                for pdata_ctx in [outbound_ctx_default, outbound_ctx_routed] {
                    send_ack(&mut ctx, pdata_ctx, SignalType::Logs)
                        .await
                        .unwrap();
                }

                // Now try again - should succeed because inbound slot was freed
                let pdata3 = create_pdata_with_subscriber(
                    input.clone(),
                    Interests::ACKS | Interests::NACKS,
                    3,
                    upstream_node_id,
                );
                ctx.process(Message::PData(pdata3))
                    .await
                    .expect("should succeed after inbound slot freed");

                // Verify we can process again and fill the slot
                let pdata4 = create_pdata_with_subscriber(
                    input.clone(),
                    Interests::ACKS | Interests::NACKS,
                    4,
                    upstream_node_id,
                );
                let err = ctx
                    .process(Message::PData(pdata4))
                    .await
                    .expect_err("should fail again when inbound slot full");
                assert!(
                    err.to_string().contains("inbound slots not available"),
                    "Expected inbound slots error, got: {}",
                    err
                );
            })
            .validate(|_ctx| async move {})
    }

    /// Scenario: A transform routes a batch with sanitization disabled.
    /// Guarantees: Routed output retains unreferenced dictionary values when sanitization is disabled.
    #[test]
    fn test_skip_sanitize() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"logs
            | if (severity_text == "ERROR") {
                route_to "error_port"
            }
            | where severity_text != "DEBUG"
            "#;

        let mut processor = try_create_with_config(
            json!({
                "opl_query": query,
                "skip_sanitize_result": true
            }),
            &runtime,
        )
        .unwrap();
        let error_port_rx = set_pdata_sender("error_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let error_log_record = LogRecord::build().severity_text("ERROR").finish();
                let info_log_record = LogRecord::build().severity_text("INFO").finish();
                let other_log_record = LogRecord::build().severity_text("DEBUG").finish();
                let input = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource::default(),
                        vec![ScopeLogs::new(
                            InstrumentationScope::default(),
                            vec![
                                error_log_record.clone(),
                                info_log_record.clone(),
                                other_log_record.clone(),
                            ],
                        )],
                    )],
                }));
                let pdata = OtapPdata::new_default(input.clone().into());
                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                // check anything not routed get outputted to the default port
                let out = ctx
                    .drain_pdata()
                    .await
                    .into_iter()
                    .map(OtapPdata::payload)
                    .map(OtapArrowRecords::try_from_with_default)
                    .map(Result::unwrap);
                let default_result = out.into_iter().next().expect("one result");
                // check we skipped the sanitization on the default output
                // check sanitization was skipped on routed record
                let logs_batch = default_result.get(ArrowPayloadType::Logs).unwrap();
                let severity_text_col = logs_batch
                    .column_by_name(consts::SEVERITY_TEXT)
                    .unwrap()
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt8Type>>()
                    .unwrap();
                let eq_filtered_val = eq(
                    severity_text_col.values(),
                    &StringArray::new_scalar("DEBUG"),
                )
                .unwrap();
                assert_eq!(eq_filtered_val.true_count(), 1);

                // check error log record got routed to correct out port
                let mut routed = Vec::new();
                while let Ok(msg) = error_port_rx.try_recv() {
                    routed.push(msg);
                }
                assert_eq!(routed.len(), 1);
                let (_context, payload) = routed.pop().unwrap().into_parts();
                let result = payload.otap_ref().expect("expected native OTAP output");
                // check sanitization was skipped on routed record
                let logs_batch = result.get(ArrowPayloadType::Logs).unwrap();
                let severity_text_col = logs_batch
                    .column_by_name(consts::SEVERITY_TEXT)
                    .unwrap()
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt8Type>>()
                    .unwrap();
                let eq_filtered_val =
                    eq(severity_text_col.values(), &StringArray::new_scalar("INFO")).unwrap();
                assert_eq!(eq_filtered_val.true_count(), 1);
            })
            .validate(|_ctx| async move {})
    }

    /// Scenario: Process metrics with an OPL pipeline sourced from some specific metric type.
    /// Guarantees: Only selected metric type are modified; rows w/out this metric type and batches
    /// without of the selected metric type pass through unchanged.
    #[test]
    fn test_process_histogram_concrete_data_types() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = "histograms | set name = \"new_histogram_name\"";
        let processor = try_create_with_opl_query(query, &runtime).expect("created processor");

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let gauge_metric = Metric::build()
                    .name("gauge_name")
                    .data_gauge(Gauge::default())
                    .finish();

                let histogram_metric = Metric::build()
                    .name("histogram_metric")
                    .data_histogram(Histogram::default())
                    .finish();

                let input_batch1 = vec![gauge_metric.clone(), histogram_metric.clone()];
                let otap_batch1 = otlp_to_otap(&OtlpProtoMessage::Metrics(MetricsData {
                    resource_metrics: vec![ResourceMetrics::new(
                        Resource::default(),
                        vec![ScopeMetrics::new(
                            InstrumentationScope::default(),
                            input_batch1.clone(),
                        )],
                    )],
                }));
                let pdata_batch1 =
                    OtapPdata::new(Context::default(), OtapPayload::from(otap_batch1));
                ctx.process(Message::PData(pdata_batch1)).await.unwrap();

                // check it still processes correctly metrics batches even if they don't have
                // any of the specific metric type selected by the query
                let sum_metric = Metric::build()
                    .name("sum_metric")
                    .data_sum(Sum::default())
                    .finish();

                let input_batch2 = vec![sum_metric.clone()];
                let otap_batch2 = otlp_to_otap(&OtlpProtoMessage::Metrics(MetricsData {
                    resource_metrics: vec![ResourceMetrics::new(
                        Resource::default(),
                        vec![ScopeMetrics::new(
                            InstrumentationScope::default(),
                            input_batch2.clone(),
                        )],
                    )],
                }));
                let pdata_batch2 =
                    OtapPdata::new(Context::default(), OtapPayload::from(otap_batch2));
                ctx.process(Message::PData(pdata_batch2)).await.unwrap();

                let output = ctx.drain_pdata().await;
                assert_eq!(output.len(), 2);

                let mut outputs = output.into_iter();
                let mut result1 = outputs.next().unwrap();
                let mut result2 = outputs.next().unwrap();

                let payload1: OtapArrowRecords =
                    result1.take_payload().try_into_with_default().unwrap();
                let OtlpProtoMessage::Metrics(metrics_result1) = otap_to_otlp(&payload1) else {
                    panic!("invalid signal type result")
                };
                assert_eq!(metrics_result1.resource_metrics.len(), 1);
                assert_eq!(metrics_result1.resource_metrics[0].scope_metrics.len(), 1);
                assert_eq!(
                    metrics_result1.resource_metrics[0].scope_metrics[0].metrics,
                    vec![
                        gauge_metric.clone(),
                        Metric::build()
                            .name("new_histogram_name")
                            .data_histogram(Histogram::default())
                            .finish()
                    ]
                );

                let payload2: OtapArrowRecords =
                    result2.take_payload().try_into_with_default().unwrap();
                let OtlpProtoMessage::Metrics(metrics_result2) = otap_to_otlp(&payload2) else {
                    panic!("invalid signal type result")
                };
                assert_eq!(metrics_result2.resource_metrics.len(), 1);
                assert_eq!(metrics_result2.resource_metrics[0].scope_metrics.len(), 1);
                assert_eq!(
                    metrics_result2.resource_metrics[0].scope_metrics[0].metrics,
                    vec![sum_metric.clone()]
                );
            })
            .validate(|_ctx| async move {})
    }

    /// Scenario: A routed transform splits into a default output and a routed output, and both
    /// downstream consumers respond with non-permanent (transient) nacks.
    /// Guarantees: The upstream inbound batch receives a non-permanent nack, indicating the
    /// failure is retryable since all downstream failures were transient.
    #[test]
    fn test_nack_permanence_all_transient_nacks() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"logs
            | if (severity_text == "ERROR") {
                route_to "error_port"
            }
            "#;
        let mut processor = try_create_with_opl_query(query, &runtime).expect("created processor");
        let error_port_rx = set_pdata_sender("error_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(completion_tx);

                let log_records = create_log_records(&["ERROR", "INFO"]);
                let input = to_otap_logs(log_records);

                let upstream_node_id = 999;
                let pdata = create_pdata_with_subscriber(
                    input,
                    Interests::ACKS | Interests::NACKS,
                    1,
                    upstream_node_id,
                );

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                // collect outbound contexts from both outputs
                let (outbound_ctx_default, _) = ctx.drain_pdata().await.pop().unwrap().into_parts();
                let (outbound_ctx_routed, _) = error_port_rx.recv().await.unwrap().into_parts();

                // both downstream consumers respond with transient (non-permanent) nacks
                send_nack(
                    &mut ctx,
                    outbound_ctx_default,
                    SignalType::Logs,
                    "transient error on default",
                    NackCause::Refused,
                )
                .await
                .unwrap();
                assert!(
                    completion_rx.is_empty(),
                    "upstream must not complete until all outbound batches are resolved"
                );

                send_nack(
                    &mut ctx,
                    outbound_ctx_routed,
                    SignalType::Logs,
                    "transient error on routed",
                    NackCause::NodeShutdown,
                )
                .await
                .unwrap();

                // the upstream inbound batch should now receive a non-permanent nack
                let completion = completion_rx.recv().await.unwrap();
                match completion {
                    PipelineCompletionMsg::DeliverNack { nack } => {
                        let (node_id, nack) =
                            next_nack(nack).expect("expected upstream nack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                        assert!(
                            !nack.permanent,
                            "nack should be non-permanent when all downstream errors are transient"
                        );
                        // first error wins
                        assert_eq!(nack.reason, "transient error on default");
                        assert_eq!(nack.cause, NackCause::Refused);
                    }
                    other => {
                        panic!("expected DeliverNack, got {other:?}")
                    }
                };
            })
            .validate(|_ctx| async move {});
    }

    /// Scenario: A routed transform splits into a default output and a routed output. The
    /// default output is ACK'd (success) and the routed output is NACK'd with a transient error.
    /// Guarantees: The upstream nack is permanent because at least one downstream consumer
    /// successfully consumed the data (ACK), making the batch non-retryable as a whole.
    #[test]
    fn test_nack_permanence_mixed_ack_and_transient_nack() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"logs
            | if (severity_text == "ERROR") {
                route_to "error_port"
            }
            "#;
        let mut processor = try_create_with_opl_query(query, &runtime).expect("created processor");
        let error_port_rx = set_pdata_sender("error_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(completion_tx);

                let log_records = create_log_records(&["ERROR", "INFO"]);
                let input = to_otap_logs(log_records);

                let upstream_node_id = 999;
                let pdata = create_pdata_with_subscriber(
                    input,
                    Interests::ACKS | Interests::NACKS,
                    1,
                    upstream_node_id,
                );

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                let (outbound_ctx_default, _) = ctx.drain_pdata().await.pop().unwrap().into_parts();
                let (outbound_ctx_routed, _) = error_port_rx.recv().await.unwrap().into_parts();

                // default output is ACK'd (downstream consumed the data)
                send_ack(&mut ctx, outbound_ctx_default, SignalType::Logs)
                    .await
                    .unwrap();
                assert!(completion_rx.is_empty());

                // routed output is NACK'd with a transient error
                send_nack(
                    &mut ctx,
                    outbound_ctx_routed,
                    SignalType::Logs,
                    "transient error on routed",
                    NackCause::Refused,
                )
                .await
                .unwrap();

                let completion = completion_rx.recv().await.unwrap();
                match completion {
                    PipelineCompletionMsg::DeliverNack { nack } => {
                        let (node_id, nack) =
                            next_nack(nack).expect("expected upstream nack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                        assert!(
                            nack.permanent,
                            "nack should be permanent when any downstream ACK'd (data was consumed)"
                        );
                        assert_eq!(nack.reason, "transient error on routed");
                        assert_eq!(nack.cause, NackCause::Refused);
                    }
                    other => {
                        panic!("expected DeliverNack, got {other:?}")
                    }
                };
            })
            .validate(|_ctx| async move {});
    }

    /// Scenario: A routed transform splits into a default output and a routed output. The
    /// default output responds with a transient nack and the routed output responds with a
    /// permanent nack.
    /// Guarantees: The upstream nack is permanent because at least one downstream failure
    /// was permanent (non-retryable).
    #[test]
    fn test_nack_permanence_one_permanent_nack() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let query = r#"logs
            | if (severity_text == "ERROR") {
                route_to "error_port"
            }
            "#;
        let mut processor = try_create_with_opl_query(query, &runtime).expect("created processor");
        let error_port_rx = set_pdata_sender("error_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(completion_tx);

                let log_records = create_log_records(&["ERROR", "INFO"]);
                let input = to_otap_logs(log_records);

                let upstream_node_id = 999;
                let pdata = create_pdata_with_subscriber(
                    input,
                    Interests::ACKS | Interests::NACKS,
                    1,
                    upstream_node_id,
                );

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");

                let (outbound_ctx_default, _) = ctx.drain_pdata().await.pop().unwrap().into_parts();
                let (outbound_ctx_routed, _) = error_port_rx.recv().await.unwrap().into_parts();

                // default output responds with a transient nack
                send_nack(
                    &mut ctx,
                    outbound_ctx_default,
                    SignalType::Logs,
                    "transient error on default",
                    NackCause::RouteClosed,
                )
                .await
                .unwrap();
                assert!(completion_rx.is_empty());

                // routed output responds with a permanent nack
                send_permanent_nack(
                    &mut ctx,
                    outbound_ctx_routed,
                    SignalType::Logs,
                    "permanent error on routed",
                    NackCause::NodeShutdown,
                )
                .await
                .unwrap();

                let completion = completion_rx.recv().await.unwrap();
                match completion {
                    PipelineCompletionMsg::DeliverNack { nack } => {
                        let (node_id, nack) =
                            next_nack(nack).expect("expected upstream nack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                        assert!(
                            nack.permanent,
                            "nack should be permanent when any downstream nack was permanent"
                        );
                        // first error wins
                        assert_eq!(nack.reason, "transient error on default");
                        assert_eq!(nack.cause, NackCause::RouteClosed);
                    }
                    other => {
                        panic!("expected DeliverNack, got {other:?}")
                    }
                };
            })
            .validate(|_ctx| async move {});
    }

    /// Scenario: A transform with a single output (no routing) receives a transient nack
    /// from downstream.
    /// Guarantees: The upstream nack is non-permanent since the only downstream failure
    /// was transient.
    #[test]
    fn test_nack_permanence_single_transient_nack() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let mut processor = try_create_with_opl_query("logs | route_to \"test_port\"", &runtime)
            .expect("created processor");
        let test_port_rx = set_pdata_sender("test_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(completion_tx);

                let input = to_otap_logs(vec![LogRecord::build().severity_text("ERROR").finish()]);
                let upstream_node_id = 999;
                let pdata = create_pdata_with_subscriber(
                    input,
                    Interests::ACKS | Interests::NACKS,
                    1,
                    upstream_node_id,
                );

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");
                assert!(ctx.drain_pdata().await.is_empty());

                let (routed_context, _) = test_port_rx
                    .recv()
                    .await
                    .expect("routed output")
                    .into_parts();

                send_nack(
                    &mut ctx,
                    routed_context,
                    SignalType::Logs,
                    "transient downstream error",
                    NackCause::Refused,
                )
                .await
                .unwrap();

                let completion = completion_rx.recv().await.unwrap();
                match completion {
                    PipelineCompletionMsg::DeliverNack { nack } => {
                        let (node_id, nack) =
                            next_nack(nack).expect("expected upstream nack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                        assert!(
                            !nack.permanent,
                            "nack should be non-permanent for a single transient downstream error"
                        );
                        assert_eq!(nack.reason, "transient downstream error");
                        assert_eq!(nack.cause, NackCause::Refused);
                    }
                    other => {
                        panic!("expected DeliverNack, got {other:?}")
                    }
                };
            })
            .validate(|_ctx| async move {});
    }

    /// Scenario: A transform with a single output (no routing) receives a permanent nack
    /// from downstream.
    /// Guarantees: The upstream nack is permanent since the downstream failure was permanent.
    #[test]
    fn test_nack_permanence_single_permanent_nack() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let mut processor = try_create_with_opl_query("logs | route_to \"test_port\"", &runtime)
            .expect("created processor");
        let test_port_rx = set_pdata_sender("test_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(completion_tx);

                let input = to_otap_logs(vec![LogRecord::build().severity_text("ERROR").finish()]);
                let upstream_node_id = 999;
                let pdata = create_pdata_with_subscriber(
                    input,
                    Interests::ACKS | Interests::NACKS,
                    1,
                    upstream_node_id,
                );

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");
                assert!(ctx.drain_pdata().await.is_empty());

                let (routed_context, _) = test_port_rx
                    .recv()
                    .await
                    .expect("routed output")
                    .into_parts();

                send_permanent_nack(
                    &mut ctx,
                    routed_context,
                    SignalType::Logs,
                    "permanent downstream error",
                    NackCause::Refused,
                )
                .await
                .unwrap();

                let completion = completion_rx.recv().await.unwrap();
                match completion {
                    PipelineCompletionMsg::DeliverNack { nack } => {
                        let (node_id, nack) =
                            next_nack(nack).expect("expected upstream nack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                        assert!(
                            nack.permanent,
                            "nack should be permanent for a single permanent downstream error"
                        );
                        assert_eq!(nack.reason, "permanent downstream error");
                        assert_eq!(nack.cause, NackCause::Refused);
                    }
                    other => {
                        panic!("expected DeliverNack, got {other:?}")
                    }
                };
            })
            .validate(|_ctx| async move {});
    }

    /// Scenario: An inbound batch subscribes with RETURN_DATA interest and is NACK'd downstream.
    /// Guarantees: The upstream nack includes the original inbound payload, allowing upstream
    /// components (e.g. retry processors) to re-process the data.
    #[test]
    fn test_nack_includes_payload_when_return_data_requested() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let mut processor = try_create_with_opl_query("logs | route_to \"test_port\"", &runtime)
            .expect("created processor");
        let test_port_rx = set_pdata_sender("test_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(completion_tx);

                let input = to_otap_logs(vec![LogRecord::build().severity_text("ERROR").finish()]);
                let expected_num_items = OtapPayload::from(input.clone()).num_items();

                let upstream_node_id = 999;
                // subscribe with RETURN_DATA so payload is preserved during unwind
                let pdata = create_pdata_with_subscriber(
                    input,
                    Interests::NACKS | Interests::RETURN_DATA,
                    1,
                    upstream_node_id,
                );

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");
                assert!(ctx.drain_pdata().await.is_empty());

                let (routed_context, _) = test_port_rx
                    .recv()
                    .await
                    .expect("routed output")
                    .into_parts();

                send_nack(
                    &mut ctx,
                    routed_context,
                    SignalType::Logs,
                    "downstream error",
                    NackCause::Refused,
                )
                .await
                .unwrap();

                let completion = completion_rx.recv().await.unwrap();
                match completion {
                    PipelineCompletionMsg::DeliverNack { nack } => {
                        let (node_id, mut nack) =
                            next_nack(nack).expect("expected upstream nack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                        assert_eq!(
                            nack.refused.num_items(),
                            expected_num_items,
                            "nack should include the original payload when RETURN_DATA is set"
                        );
                        assert_eq!(nack.cause, NackCause::Refused);
                    }
                    other => {
                        panic!("expected DeliverNack, got {other:?}")
                    }
                };
            })
            .validate(|_ctx| async move {});
    }

    /// Scenario: An inbound batch subscribes with NACKS interest but without RETURN_DATA, and
    /// is NACK'd downstream.
    /// Guarantees: The upstream nack has an empty payload since the subscriber did not request
    /// data return.
    #[test]
    fn test_nack_excludes_payload_when_return_data_not_requested() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let mut processor = try_create_with_opl_query("logs | route_to \"test_port\"", &runtime)
            .expect("created processor");
        let test_port_rx = set_pdata_sender("test_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(completion_tx);

                let input = to_otap_logs(vec![LogRecord::build().severity_text("ERROR").finish()]);

                let upstream_node_id = 999;
                // subscribe with NACKS only -- no RETURN_DATA
                let pdata =
                    create_pdata_with_subscriber(input, Interests::NACKS, 1, upstream_node_id);

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");
                assert!(ctx.drain_pdata().await.is_empty());

                let (routed_context, _) = test_port_rx
                    .recv()
                    .await
                    .expect("routed output")
                    .into_parts();

                send_nack(
                    &mut ctx,
                    routed_context,
                    SignalType::Logs,
                    "downstream error",
                    NackCause::RouteClosed,
                )
                .await
                .unwrap();

                let completion = completion_rx.recv().await.unwrap();
                match completion {
                    PipelineCompletionMsg::DeliverNack { nack } => {
                        let (node_id, mut nack) =
                            next_nack(nack).expect("expected upstream nack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                        assert_eq!(
                            nack.refused.num_items(),
                            0,
                            "nack should have empty payload when RETURN_DATA is not set"
                        );
                        assert_eq!(nack.cause, NackCause::RouteClosed);
                    }
                    other => {
                        panic!("expected DeliverNack, got {other:?}")
                    }
                };
            })
            .validate(|_ctx| async move {});
    }

    /// Scenario: An inbound batch subscribes with RETURN_DATA interest and all downstream
    /// outputs are ACK'd.
    /// Guarantees: The upstream ack includes the original inbound payload.
    #[test]
    fn test_ack_includes_payload_when_return_data_requested() {
        let runtime = TestRuntime::<OtapPdata>::new();
        let mut processor = try_create_with_opl_query("logs | route_to \"test_port\"", &runtime)
            .expect("created processor");
        let test_port_rx = set_pdata_sender("test_port", &mut processor);

        runtime
            .set_processor(processor)
            .run_test(|mut ctx| async move {
                let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(10);
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(10);
                ctx.set_runtime_ctrl_sender(runtime_ctrl_tx);
                ctx.set_pipeline_completion_sender(completion_tx);

                let input = to_otap_logs(vec![LogRecord::build().severity_text("ERROR").finish()]);
                let expected_num_items = OtapPayload::from(input.clone()).num_items();

                let upstream_node_id = 999;
                // subscribe with RETURN_DATA so payload is preserved during unwind
                let pdata = create_pdata_with_subscriber(
                    input,
                    Interests::ACKS | Interests::RETURN_DATA,
                    1,
                    upstream_node_id,
                );

                ctx.process(Message::PData(pdata))
                    .await
                    .expect("no process error");
                assert!(ctx.drain_pdata().await.is_empty());

                let (routed_context, _) = test_port_rx
                    .recv()
                    .await
                    .expect("routed output")
                    .into_parts();

                send_ack(&mut ctx, routed_context, SignalType::Logs)
                    .await
                    .unwrap();

                let completion = completion_rx.recv().await.unwrap();
                match completion {
                    PipelineCompletionMsg::DeliverAck { ack } => {
                        let (node_id, mut ack) =
                            next_ack(ack).expect("expected upstream ack subscriber");
                        assert_eq!(node_id, upstream_node_id);
                        assert_eq!(
                            ack.accepted.num_items(),
                            expected_num_items,
                            "ack should include the original payload when RETURN_DATA is set"
                        );
                    }
                    other => {
                        panic!("expected DeliverAck, got {other:?}")
                    }
                };
            })
            .validate(|_ctx| async move {});
    }
}
