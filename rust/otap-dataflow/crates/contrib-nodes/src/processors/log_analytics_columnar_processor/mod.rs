// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Experimental logs-only processor: one evolving flat schema, one open Parquet file.

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = URN,
    target = "otel.processor.log_analytics_columnar",
);

mod codec;
mod projection;
#[cfg(test)]
mod tests;

use async_trait::async_trait;
use linkme::distributed_slice;
use otel_arrow_dfe_config::{
    SignalType, context::transport_headers::ValueKind, error::Error as ConfigError,
    validation::deserialize_typed_config,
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
use otel_arrow_dfe_pdata_codec::{
    AcceptedEncodings, OtapPayload, PdataEncoding, PdataView, ResolvedCodec,
};
use otel_arrow_dfe_telemetry::{instrument::Counter, metrics::MetricSet};
use otel_arrow_dfe_telemetry_macros::metric_set;
use projection::{Columns, Row};
use prost::Message as _;
use std::{
    io::{self, Write},
    mem,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const URN: &str = "urn:otel:processor:log_analytics_columnar";
const TRACE_ENTRY: &str = "payload-trace-id";
const SLOT: WakeupSlot = WakeupSlot(0);
const MAX_AGE: Duration = Duration::from_millis(200);
const MAX_ROWS: usize = 2048;
// Reserve headroom for ordinary row groups and a partial file. Hard-limit
// splits can require additional slots; emit checks capacity before handoff.
const OUTPUT_HEADROOM: usize =
    2 + projection::MAX_INPUT_BYTES / codec::BYTE_LIMIT + projection::MAX_INPUT_ROWS / MAX_ROWS;

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    capture_dir: Option<PathBuf>,
    target_file_bytes: Option<usize>,
    #[serde(default, with = "humantime_serde::option")]
    max_batch_age: Option<Duration>,
}

fn parse_config(value: &serde_json::Value) -> Result<Config, ConfigError> {
    let config = deserialize_typed_config::<Option<Config>>(value)?.unwrap_or_default();
    if config
        .target_file_bytes
        .is_some_and(|n| !(1..codec::BYTE_LIMIT).contains(&n))
    {
        return Err(ConfigError::InvalidUserConfig {
            error: "target_file_bytes must be positive and below the finished-file limit of 1 MiB"
                .into(),
        });
    }
    if config
        .max_batch_age
        .is_some_and(|age| age.is_zero() || Instant::now().checked_add(age).is_none())
    {
        return Err(ConfigError::InvalidUserConfig {
            error: "max_batch_age must be a positive, representable duration".into(),
        });
    }
    if config
        .capture_dir
        .as_ref()
        .is_some_and(|p| p.as_os_str().is_empty())
    {
        return Err(ConfigError::InvalidUserConfig {
            error: "capture_dir must not be empty".into(),
        });
    }
    Ok(config)
}

fn save_capture(dir: &Path, id: uuid::Uuid, bytes: &[u8]) -> io::Result<PathBuf> {
    let dir = std::path::absolute(dir)?;
    std::fs::create_dir_all(&dir)?;
    let mut file = tempfile::NamedTempFile::new_in(&dir)?;
    file.write_all(bytes)?;
    // Publish only the finished file; preserve any previous capture.
    let path = dir.join(format!("{}.parquet", id.simple()));
    let _ = file.persist_noclobber(&path)?;
    Ok(path)
}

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
    writer: Option<Box<codec::FileWriter>>,
    rows: Vec<Row>,
    row_keys: Vec<Key>,
    owners: Vec<Key>,
    bytes: usize,
    start: Option<Instant>,
    group_start: Option<Instant>,
    deadline: Option<Instant>,
}

struct Columnar {
    capture_dir: Option<PathBuf>,
    target_file_bytes: Option<usize>,
    max_batch_age: Duration,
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

    async fn flush(&mut self, effect: &Effect, reason: &'static str) -> Result<(), Error> {
        self.write_group(effect, Some(reason)).await
    }

    fn arm_deadline(&mut self, effect: &Effect) -> Result<bool, Error> {
        if let Some(start) = self.pending.start
            && self.pending.deadline.is_none()
        {
            let deadline = start + self.max_batch_age;
            match effect.set_wakeup(SLOT, deadline) {
                Ok(_) => self.pending.deadline = Some(deadline),
                Err(WakeupError::ShuttingDown) => return Ok(false),
                Err(error) => {
                    return Err(Error::InternalError {
                        message: format!("cannot schedule Parquet flush: {error:?}"),
                    });
                }
            }
        }
        Ok(true)
    }

    async fn write_group(
        &mut self,
        effect: &Effect,
        force: Option<&'static str>,
    ) -> Result<(), Error> {
        let Pending {
            writer,
            rows,
            mut row_keys,
            mut owners,
            start,
            group_start,
            deadline,
            ..
        } = mem::take(&mut self.pending);
        if rows.is_empty() && writer.is_none() {
            return Ok(());
        }
        let row_count = rows.len();
        let columns = self.columns.clone();
        let codec = self.codec;
        let size_target = self.target_file_bytes;
        let parts = tokio::task::spawn_blocking(move || {
            let batch = (!rows.is_empty()).then(|| columns.batch(&rows)).transpose();
            match batch {
                Ok(batch) => codec::stage(writer, batch, size_target, force, codec),
                Err(e) => vec![(row_count, Err(e.to_string()))],
            }
        })
        .await
        .unwrap_or_else(|e| vec![(row_count, Err(e.to_string()))]);
        let mut keys = row_keys.as_slice();
        for (index, (count, part)) in parts.into_iter().enumerate() {
            let (contributors, remaining) = keys.split_at(count);
            keys = remaining;
            for &key in contributors {
                if owners.last() != Some(&key) {
                    if let Some(input) = self.inputs.get_mut(key) {
                        input.references += 1;
                    }
                    owners.push(key);
                }
            }
            match part {
                Ok(codec::SizedFile::Open(writer)) => {
                    self.pending.writer = Some(writer);
                    self.pending.owners = mem::take(&mut owners);
                    self.pending.start = if index == 0 { start } else { group_start };
                    self.pending.deadline = if index == 0 { deadline } else { None };
                }
                Ok(codec::SizedFile::Closed(payload, why)) => {
                    self.emit(effect, mem::take(&mut owners), Ok((payload, why)))
                        .await?
                }
                Err(e) => self.emit(effect, mem::take(&mut owners), Err(e)).await?,
            }
        }
        debug_assert!(keys.is_empty());
        if self.pending.deadline.is_none() {
            _ = effect.cancel_wakeup(SLOT);
        }
        // Staging held one reference per input until every split had its own owner.
        row_keys.dedup();
        for key in row_keys {
            self.release(key, None, effect).await?;
        }
        Ok(())
    }

    async fn emit(
        &mut self,
        effect: &Effect,
        owners: Vec<Key>,
        result: Result<(OtapPayload, &'static str), String>,
    ) -> Result<(), Error> {
        let trace_id = uuid::Uuid::new_v4();
        let result = result.and_then(|(payload, reason)| {
            let metadata = self
                .edit
                .form(
                    Metadata::default(),
                    [EditValue {
                        entry: &self.trace_entry,
                        kind: ValueKind::Text,
                        bytes: trace_id
                            .simple()
                            .to_string()
                            .into_bytes()
                            .into_boxed_slice(),
                    }],
                )
                .map_err(|e| e.to_string())?;
            Ok((OtapPdata::new(metadata.into(), payload), reason))
        });
        let (mut output, reason) = match result {
            Ok(output) => output,
            Err(reason) => {
                self.metrics.preparation_failures.inc();
                for key in owners {
                    self.release(key, Some((&reason, true, NackCause::Refused)), effect)
                        .await?;
                }
                return Ok(());
            }
        };
        if !self.outputs.has_capacity() {
            for key in owners {
                self.release(
                    key,
                    Some(("Parquet output slots exhausted", false, NackCause::Refused)),
                    effect,
                )
                .await?;
            }
            return Ok(());
        }
        if let Some(dir) = self.capture_dir.clone() {
            let bytes = output
                .payload_ref()
                .encoded_bytes()
                .cloned()
                .ok_or_else(|| Error::InternalError {
                    message: "missing encoded Parquet bytes".into(),
                })?;
            let file_bytes = bytes.len();
            let captured =
                tokio::task::spawn_blocking(move || save_capture(&dir, trace_id, &bytes))
                    .await
                    .map_err(io::Error::other)
                    .and_then(|r| r);
            match captured {
                Ok(path) => otel_info!(
                    "log_analytics_columnar.capture.saved",
                    message = "Open the saved Parquet file in a viewer",
                    "file.path" = %path.display(),
                    "payload-trace-id" = %trace_id.simple(),
                    rows = output.payload_ref().known_item_count(),
                    file_bytes,
                    input_batches = owners.len(),
                    flush_reason = reason,
                ),
                Err(err) => {
                    self.metrics.preparation_failures.inc();
                    let reason = format!("Parquet capture failed: {err}");
                    for key in owners {
                        self.release(key, Some((&reason, false, NackCause::Unspecified)), effect)
                            .await?;
                    }
                    return Ok(());
                }
            }
        }
        let key = self
            .outputs
            .allocate_with_data(owners)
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
            if self.pending.writer.is_some() && self.columns.would_extend(&row) {
                // Parquet fixes the schema when the first row group is encoded.
                self.flush(effect, "schema_change").await?;
            }
            if self.pending.row_keys.last() != Some(&key) {
                let Some(owner) = self.inputs.get_mut(key) else {
                    break;
                }; // Earlier preparation failed.
                owner.references += 1;
            }
            let start = *self.pending.group_start.get_or_insert_with(clock::now);
            _ = self.pending.start.get_or_insert(start);
            self.pending.row_keys.push(key);
            self.columns.learn(&row);
            self.pending.bytes += row.size;
            self.pending.rows.push(row);
            let group_limit = if self.pending.bytes >= codec::BYTE_LIMIT {
                Some("projected_bytes")
            } else if self.pending.rows.len() >= MAX_ROWS {
                Some("row_limit")
            } else {
                None
            };
            if let Some(reason) = group_limit {
                self.write_group(effect, self.target_file_bytes.is_none().then_some(reason))
                    .await?;
            }
            shutting_down = shutting_down || !self.arm_deadline(effect)?;
        }
        if shutting_down || !self.accept_pdata() {
            self.flush(
                effect,
                if shutting_down {
                    "shutdown"
                } else {
                    "capacity"
                },
            )
            .await?;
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
                self.flush(effect, "deadline").await?;
                if !self.arm_deadline(effect)? {
                    self.flush(effect, "shutdown").await?;
                }
                Ok(())
            }
            Message::Control(NodeControlMsg::DrainIngress { .. }) => {
                self.flush(effect, "drain").await
            }
            Message::Control(NodeControlMsg::Shutdown { .. }) => {
                self.flush(effect, "shutdown").await?;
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
                self.flush(effect, "memory_pressure").await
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
        let settings = parse_config(&config.config)?;
        let invalid = |error: String| ConfigError::InvalidUserConfig { error };
        let registry = ctx.codec_registry().map_err(|e| invalid(e.to_string()))?;
        let edit = ctx
            .node_bindings()
            .and_then(|bindings| bindings.edit().cloned())
            .ok_or_else(|| invalid("missing Parquet context edit binding".into()))?;
        let trace_entry = edit.entry(&TRACE_ENTRY.try_into()?)?;
        let processor = Columnar {
            capture_dir: settings.capture_dir,
            target_file_bytes: settings.target_file_bytes,
            max_batch_age: settings.max_batch_age.unwrap_or(MAX_AGE),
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
    validate_config: |value| parse_config(value).map(|_| ()),
};
