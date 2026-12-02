// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Experimental logs-only processor: one evolving flat schema, one open Parquet file.

mod codec;
mod projection;
#[cfg(test)]
mod tests;

use async_trait::async_trait;
use linkme::distributed_slice;
use otel_arrow_dfe_config::{
    SignalType, context::transport_headers::ValueKind, error::Error as ConfigError,
    validation::no_config,
};
use otel_arrow_dfe_engine::{
    ConsumerEffectHandlerExtension, Interests, MessageSourceLocalEffectHandlerExtension,
    ProcessorFactory, ProcessorRuntimeRequirements, ProducerEffectHandlerExtension, WakeupError,
    clock,
    control::{AckMsg, CallData, NackCause, NackMsg, NodeControlMsg, WakeupSlot},
    error::Error,
    local::processor::{EffectHandler, Processor},
    memory_limiter::MemoryPressureLevel,
    message::Message,
    pdata_context::{
        ContextAction, ContextDeclaration, ContextDeclarationProvider, EditBinding, EditEntry,
        EditValue, Metadata,
    },
    processor::{FlowMetricHook, ProcessorWrapper},
    wiring_contract::WiringContract,
};
use otel_arrow_dfe_otap::{
    OTAP_PROCESSOR_FACTORIES,
    accessory::slots::{Key, State},
    pdata::{OtapPdata, PdataDelivery, PdataEffectHandlerExtension},
};
use otel_arrow_dfe_pdata::{proto::opentelemetry::logs::v1::LogsData, views::otap::OtapLogsView};
use otel_arrow_dfe_pdata_codec::{AcceptedEncodings, PdataEncoding, PdataView, ResolvedCodec};
use otel_arrow_dfe_telemetry::{instrument::Counter, metrics::MetricSet};
use otel_arrow_dfe_telemetry_macros::metric_set;
use projection::{Columns, Row};
use prost::Message as _;
use std::{
    mem,
    time::{Duration, Instant},
};

const URN: &str = "urn:otel:processor:log_analytics_columnar";
const TRACE_ENTRY: &str = "payload-trace-id";
const SLOT: WakeupSlot = WakeupSlot(0);
const MAX_AGE: Duration = Duration::from_millis(200);
const MAX_ROWS: usize = 2048;
// In addition to a preceding partial batch, one bounded input can trigger at most
// one output per full byte or row budget. Reserve a slot for its remaining tail.
const OUTPUT_HEADROOM: usize =
    2 + projection::MAX_INPUT_BYTES / codec::BYTE_LIMIT + projection::MAX_INPUT_ROWS / MAX_ROWS;

#[metric_set(name = "processor.log_analytics_columnar")]
#[derive(Debug, Default, Clone)]
struct Metrics {
    /// Rows intentionally skipped because an established column changed type.
    #[metric(unit = "{row}")]
    schema_conflicts: Counter<u64>,
    /// Nonempty batches that failed preparation and were not emitted.
    #[metric(unit = "{batch}")]
    preparation_failures: Counter<u64>,
}

struct Input {
    delivery: PdataDelivery,
    references: usize,
    retained: usize,
}

#[derive(Default)]
struct Pending {
    rows: Vec<Row>,
    owners: Vec<Key>,
    bytes: usize,
    deadline: Option<Instant>,
}

struct Columnar {
    codec: ResolvedCodec,
    accepted: AcceptedEncodings,
    columns: Columns,
    pending: Pending,
    inputs: State<Input>,
    retained: usize,
    outputs: State<Vec<Key>>,
    edit: EditBinding,
    trace_entry: EditEntry,
    metrics: MetricSet<Metrics>,
}

type Effect = EffectHandler<OtapPdata>;
type Failure<'a> = (&'a str, bool, NackCause);

impl Columnar {
    async fn release(
        &mut self,
        key: Key,
        failure: Option<Failure<'_>>,
        effect: &Effect,
    ) -> Result<(), Error> {
        let finished = self.inputs.mutate(key, |input| {
            input.references -= 1;
            failure.is_none() && input.references != 0
        });
        if let Some(input) = finished {
            self.retained -= input.retained;
            let pdata = input.delivery.into_pdata();
            if let Some((reason, permanent, cause)) = failure {
                let nack = if permanent {
                    NackMsg::new_permanent_with_cause(reason, pdata, cause)
                } else {
                    NackMsg::new_with_cause(reason, pdata, cause)
                };
                effect.notify_nack(nack).await?;
            } else {
                effect.notify_ack(AckMsg::new(pdata)).await?;
            }
        }
        Ok(())
    }

    async fn complete(
        &mut self,
        token: CallData,
        failure: Option<Failure<'_>>,
        effect: &Effect,
    ) -> Result<(), Error> {
        if !token.is_empty()
            && let Some(owners) = self.outputs.take(token.try_into()?)
        {
            for key in owners {
                self.release(key, failure, effect).await?;
            }
        }
        Ok(())
    }

    async fn flush(&mut self, effect: &Effect) -> Result<(), Error> {
        let pending = mem::take(&mut self.pending);
        if pending.rows.is_empty() {
            return Ok(());
        }
        _ = effect.cancel_wakeup(SLOT);
        let columns = self.columns.clone();
        let codec = self.codec;
        // The synchronous Parquet writer cannot yield while compressing. Await the
        // one bounded job before admitting another; no background writer queue.
        let result = tokio::task::spawn_blocking(move || {
            let batch = columns.batch(&pending.rows).map_err(|e| e.to_string())?;
            codec::encode(codec, &batch).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
        .and_then(|payload| {
            let metadata = self
                .edit
                .form(
                    Metadata::default(),
                    [EditValue {
                        entry: &self.trace_entry,
                        kind: ValueKind::Text,
                        bytes: uuid::Uuid::new_v4()
                            .simple()
                            .to_string()
                            .into_bytes()
                            .into_boxed_slice(),
                    }],
                )
                .map_err(|e| e.to_string())?;
            Ok(OtapPdata::new(metadata.into(), payload))
        });
        let mut output = match result {
            Ok(output) => output,
            Err(reason) => {
                self.metrics.preparation_failures.inc();
                for key in pending.owners {
                    self.release(key, Some((&reason, true, NackCause::Refused)), effect)
                        .await?;
                }
                return Ok(());
            }
        };
        let key = self
            .outputs
            .allocate_with_data(pending.owners)
            .map_err(|_| Error::InternalError {
                message: "no reserved Parquet output slot".into(),
            })?;
        effect.subscribe_to(Interests::ACKS | Interests::NACKS, key.into(), &mut output);
        if effect.send_message_with_source_node(output).await.is_err() {
            self.complete(
                key.into(),
                Some(("Parquet handoff failed", false, NackCause::RouteClosed)),
                effect,
            )
            .await?;
        }
        Ok(())
    }

    async fn receive(&mut self, mut pdata: OtapPdata, effect: &Effect) -> Result<(), Error> {
        if pdata.signal_type() != SignalType::Logs {
            return effect
                .notify_nack(NackMsg::new_permanent("flat Parquet requires logs", pdata))
                .await;
        }
        // No routing/authentication context may be accidentally mixed or discarded.
        // Socket peer addresses are not used to route the synthetic PoC outputs.
        if pdata.metadata().transport_headers().is_some()
            || pdata.metadata().materialized_context().is_some()
            || pdata.metadata().authorized_identity_entries().is_some()
        {
            return effect
                .notify_nack(NackMsg::new_permanent(
                    "PoC requires inputs without delivery headers, composites or identity",
                    pdata,
                ))
                .await;
        }
        let input_bytes = pdata.payload_ref().retained_memory_bytes();
        if input_bytes > projection::MAX_INPUT_BYTES {
            return effect
                .notify_nack(NackMsg::new_permanent(
                    "input exceeds PoC byte budget",
                    pdata,
                ))
                .await;
        }
        let projected = match effect.view(pdata.payload_ref(), &self.accepted).await {
            Ok(PdataView::Native(records)) => match OtapLogsView::try_from(records.as_ref()) {
                Ok(view) => projection::project(&view, &self.columns).await,
                Err(_) => Err("invalid native log tables"),
            },
            Ok(PdataView::Encoded(view)) => match LogsData::decode(view.bytes()) {
                Ok(logs) => projection::project(&logs, &self.columns).await,
                Err(_) => Err("invalid OTLP logs"),
            },
            Err(_) => Err("cannot read input as logs"),
        };
        let (rows, skipped) = match projected {
            Ok(rows) => rows,
            Err(reason) => {
                return effect
                    .notify_nack(NackMsg::new_permanent(reason, pdata))
                    .await;
            }
        };
        self.metrics.schema_conflicts.add(skipped);
        effect.record_flow_dropped_items(SignalType::Logs, skipped);
        if rows.is_empty() {
            pdata.complete_processor_without_output(effect);
            return effect.notify_ack(AckMsg::new(pdata)).await;
        }
        // The processing reference keeps the owner alive while one input spans
        // several outputs. Every batch it contributes to owns one more reference.
        let retained = if pdata.context_mut().may_return_payload() {
            input_bytes
        } else {
            0
        };
        let key = match self.inputs.allocate_with_data(Input {
            delivery: pdata.into_delivery(),
            references: 1,
            retained,
        }) {
            Ok(key) => key,
            Err(input) => {
                return effect
                    .notify_nack(NackMsg::new(
                        "input delivery slots exhausted",
                        input.delivery.into_pdata(),
                    ))
                    .await;
            }
        };
        self.retained += retained;
        let mut shutting_down = false;
        for row in rows {
            if self.pending.owners.last() != Some(&key) {
                let Some(owner) = self.inputs.get_mut(key) else {
                    break;
                }; // Earlier preparation failed.
                owner.references += 1;
                self.pending.owners.push(key);
            }
            self.columns.learn(&row);
            self.pending.bytes += row.size;
            self.pending.rows.push(row);
            if self.pending.bytes >= codec::BYTE_LIMIT || self.pending.rows.len() >= MAX_ROWS {
                self.flush(effect).await?;
            } else if self.pending.deadline.is_none() {
                let deadline = clock::now() + MAX_AGE;
                self.pending.deadline = Some(deadline);
                match effect.set_wakeup(SLOT, deadline) {
                    Ok(_) => {}
                    Err(WakeupError::ShuttingDown) => shutting_down = true,
                    Err(error) => {
                        return Err(Error::InternalError {
                            message: format!("cannot schedule Parquet flush: {error:?}"),
                        });
                    }
                }
            }
        }
        if shutting_down || !self.accept_pdata() {
            self.flush(effect).await?;
        }
        self.release(key, None, effect).await
    }
}

#[async_trait(?Send)]
impl Processor<OtapPdata> for Columnar {
    fn accept_pdata(&self) -> bool {
        self.inputs.has_capacity()
            && self.outputs.remaining_capacity() >= OUTPUT_HEADROOM
            && self.retained <= projection::MAX_INPUT_BYTES
    }

    fn runtime_requirements(&self) -> ProcessorRuntimeRequirements {
        ProcessorRuntimeRequirements::with_local_wakeups(1).with_drop_decisions()
    }

    async fn process(&mut self, msg: Message<OtapPdata>, effect: &mut Effect) -> Result<(), Error> {
        match msg {
            Message::PData(pdata) => self.receive(pdata, effect).await,
            Message::Control(NodeControlMsg::Wakeup {
                slot: SLOT, when, ..
            }) if self
                .pending
                .deadline
                .is_some_and(|deadline| when >= deadline) =>
            {
                self.flush(effect).await
            }
            Message::Control(NodeControlMsg::DrainIngress { .. }) => self.flush(effect).await,
            Message::Control(NodeControlMsg::Shutdown { .. }) => {
                self.flush(effect).await?;
                // The inbox cannot deliver further replies after terminal Shutdown.
                // Never convert an unconfirmed handoff into a successful input Ack.
                let keys: Vec<_> = self.inputs.iter().map(|(key, _)| key).collect();
                for key in keys {
                    self.release(
                        key,
                        Some((
                            "shutdown before Parquet delivery was confirmed",
                            false,
                            NackCause::NodeShutdown,
                        )),
                        effect,
                    )
                    .await?;
                }
                Ok(())
            }
            Message::Control(NodeControlMsg::MemoryPressureChanged { update })
                if update.level != MemoryPressureLevel::Normal =>
            {
                self.flush(effect).await
            }
            Message::Control(NodeControlMsg::Ack(ack)) => {
                self.complete(ack.unwind.route.calldata, None, effect).await
            }
            Message::Control(NodeControlMsg::Nack(nack)) => {
                self.complete(
                    nack.unwind.route.calldata,
                    Some((&nack.reason, nack.permanent, nack.cause)),
                    effect,
                )
                .await
            }
            Message::Control(NodeControlMsg::CollectTelemetry {
                mut metrics_reporter,
            }) => metrics_reporter
                .report(&mut self.metrics)
                .map_err(|e| Error::InternalError {
                    message: e.to_string(),
                }),
            _ => Ok(()),
        }
    }
}

/// Opt-in factory for the dynamic-schema Parquet PoC.
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Processor)]
#[distributed_slice(OTAP_PROCESSOR_FACTORIES)]
pub static LOG_ANALYTICS_COLUMNAR_FACTORY: ProcessorFactory<OtapPdata> = ProcessorFactory {
    name: URN,
    create: |ctx, node, config, proc_config, _| {
        no_config(&config.config)?;
        let invalid = |error: String| ConfigError::InvalidUserConfig { error };
        let registry = ctx.codec_registry().map_err(|e| invalid(e.to_string()))?;
        let edit = ctx
            .node_bindings()
            .and_then(|bindings| bindings.edit().cloned())
            .ok_or_else(|| invalid("missing Parquet context edit binding".into()))?;
        let trace_entry = edit.entry(&TRACE_ENTRY.try_into()?)?;
        let processor = Columnar {
            codec: registry
                .resolve(&codec::ENCODING)
                .map_err(|e| invalid(e.to_string()))?,
            accepted: AcceptedEncodings::accept_encoded([registry
                .resolve(&PdataEncoding::OTLP)
                .map_err(|e| invalid(e.to_string()))?]),
            columns: Columns::default(),
            pending: Pending::default(),
            inputs: State::new(256),
            retained: 0,
            outputs: State::new(64),
            edit,
            trace_entry,
            metrics: Metrics::register(&ctx),
        };
        Ok(ProcessorWrapper::local(
            processor,
            node,
            config,
            proc_config,
        ))
    },
    context_declarations: Some(ContextDeclarationProvider {
        declarations: |_| {
            Ok([ContextDeclaration::Edits {
                actions: Box::new([ContextAction::Add {
                    entry: TRACE_ENTRY.try_into()?,
                }]),
            }]
            .into_iter()
            .collect())
        },
    }),
    wiring_contract: WiringContract::UNRESTRICTED,
    validate_config: no_config,
};
