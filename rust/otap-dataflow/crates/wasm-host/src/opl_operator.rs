// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Position 2 (`OPL calling WASM`): vectorized stateful WASM User-Defined Operator
//! (UDO) implemented as a [`PipelineStage`] for `otel-arrow-dfe-query-engine`.
//!
//! The OPL execution engine owns predicate evaluation, passthrough skipping,
//! typed column projection (`xxh3_128` series hashing + requested fields), and
//! validated mutation application (`Arc::clone` + `IdBitmapPool`). The WASM
//! guest only implements `apply(number-point-slice) -> number-point-mutation`,
//! crossing the WASM boundary once per matching batch and zero times on
//! passthrough batches.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use datafusion::config::ConfigOptions;
use datafusion::execution::TaskContext;
use datafusion::execution::context::SessionContext;
use otel_arrow_dfe_engine::pdata_context::NodeBindings;
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata::otap::filter::IdBitmapPool;
use otel_arrow_dfe_pdata::otlp::metrics::MetricType;
use otel_arrow_dfe_query_engine::error::{Error as QueryError, Result as QueryResult};
use otel_arrow_dfe_query_engine::parser::default_parser_options;
use otel_arrow_dfe_query_engine::pipeline::selection::PreparedMetricSelection;
use otel_arrow_dfe_query_engine::pipeline::state::ExecutionState;
use otel_arrow_dfe_query_engine::pipeline::{ParentBehavior, PipelineStage};
use otel_arrow_dfe_query_engine_languages::opl::parser::OplParser;
use wasmtime::component::{Component, HasSelf, Linker};
use wasmtime::{Config, Engine, Store};

use crate::bindings::otel::otap_dataflow_plugin::otel_kernels::NumberPointFields;
use crate::columnar_kernel::{self, ColumnarKernelScratch};
use crate::host::{HostState, add_wasi_clocks_to_linker};
use crate::operator_bindings::WasmOperator;
use crate::processor::ExecutionGuard;

const DEFAULT_MAX_MEMORY_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_MAX_HOSTCALL_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_FUEL_PER_CALL: u64 = 200_000_000;
const EPOCH_TICK_MS: u64 = 10;

/// Configuration for [`WasmNumberPointOperatorStage`].
#[derive(Debug, Clone)]
pub struct WasmNumberPointOperatorConfig {
    /// Path to a compiled `wasm32-wasip3` component exporting `world wasm-operator`.
    pub wasm_path: PathBuf,
    /// Optional OTel metric type scope (for example `Some(MetricType::Sum)`).
    pub metric_type: Option<MetricType>,
    /// Optional OPL metric-level boolean predicate.
    pub metric_predicate: Option<String>,
    /// Optional OPL datapoint-level boolean predicate.
    pub datapoint_predicate: Option<String>,
    /// Bitmask of `NumberDataPoints` columns projected into the operator guest.
    pub fields: NumberPointFields,
    /// JSON configuration passed to the guest during `initialize`.
    pub config: serde_json::Value,
    /// Wasmtime execution guard (`Epoch` or `Fuel`).
    pub execution_guard: ExecutionGuard,
    /// Per-call fuel budget when `execution_guard == ExecutionGuard::Fuel`.
    pub fuel_per_call: u64,
    /// Per-instance linear memory ceiling in bytes.
    pub max_memory_bytes: usize,
    /// Per-lift canonical ABI hostcall byte budget.
    pub max_hostcall_bytes: usize,
    /// Per-call wall-clock deadline (also used to compute epoch ticks).
    pub call_timeout: Duration,
}

impl WasmNumberPointOperatorConfig {
    /// Build a default configuration for a `wasm-operator` component targeting
    /// cumulative monotonic `Sum` datapoints with missing start times.
    #[must_use]
    pub fn new(wasm_path: PathBuf) -> Self {
        Self {
            wasm_path,
            metric_type: None,
            metric_predicate: None,
            datapoint_predicate: None,
            fields: NumberPointFields::SERIES_HASH
                | NumberPointFields::TIME_UNIX_NANO
                | NumberPointFields::VALUE,
            config: serde_json::Value::Null,
            execution_guard: ExecutionGuard::Epoch,
            fuel_per_call: DEFAULT_FUEL_PER_CALL,
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            max_hostcall_bytes: DEFAULT_MAX_HOSTCALL_BYTES,
            call_timeout: Duration::from_secs(5),
        }
    }
}

/// [`PipelineStage`] that drives a vectorized `world wasm-operator` guest from OPL.
pub struct WasmNumberPointOperatorStage {
    selection: PreparedMetricSelection,
    fields: NumberPointFields,
    scratch: ColumnarKernelScratch,
    id_bitmap_pool: IdBitmapPool,
    store: Store<HostState>,
    instance: WasmOperator,
    execution_guard: ExecutionGuard,
    fuel_per_call: u64,
    epoch_ticks: u64,
    poisoned: bool,
}

impl WasmNumberPointOperatorStage {
    /// Compile the OPL selection, instantiate the `wasm-operator` component,
    /// and invoke its `initialize` lifecycle export once.
    pub fn try_new(cfg: WasmNumberPointOperatorConfig) -> QueryResult<Self> {
        let metric_pred = match cfg.metric_predicate.as_deref() {
            Some(expr) if !expr.trim().is_empty() => {
                let parsed =
                    OplParser::parse_logical_expr_with_options(expr, default_parser_options())
                        .map_err(|errs| QueryError::ExecutionError {
                            cause: format!("invalid metric_predicate OPL: {errs:?}"),
                        })?;
                Some(parsed)
            }
            _ => None,
        };
        let dp_pred = match cfg.datapoint_predicate.as_deref() {
            Some(expr) if !expr.trim().is_empty() => {
                let parsed =
                    OplParser::parse_logical_expr_with_options(expr, default_parser_options())
                        .map_err(|errs| QueryError::ExecutionError {
                            cause: format!("invalid datapoint_predicate OPL: {errs:?}"),
                        })?;
                Some(parsed)
            }
            _ => None,
        };
        let selection = PreparedMetricSelection::try_new(
            cfg.metric_type,
            metric_pred,
            dp_pred,
            &NodeBindings::default(),
        )?;

        let mut engine_cfg = Config::new();
        let _ = engine_cfg.wasm_component_model(true);
        let _ = engine_cfg.wasm_component_model_async(true);
        match cfg.execution_guard {
            ExecutionGuard::Fuel => {
                let _ = engine_cfg.consume_fuel(true);
            }
            ExecutionGuard::Epoch => {
                let _ = engine_cfg.epoch_interruption(true);
            }
        }
        let engine = Engine::new(&engine_cfg).map_err(|e| QueryError::ExecutionError {
            cause: format!("failed to build wasmtime engine: {e}"),
        })?;
        let component = Component::from_file(&engine, &cfg.wasm_path).map_err(|e| {
            QueryError::ExecutionError {
                cause: format!("failed to load wasm operator {:?}: {e}", cfg.wasm_path),
            }
        })?;

        let mut linker: Linker<HostState> = Linker::new(&engine);
        crate::bindings::otel::otap_dataflow_plugin::host_services::add_to_linker::<
            HostState,
            HasSelf<HostState>,
        >(&mut linker, |state| state)
        .map_err(|e| QueryError::ExecutionError {
            cause: format!("failed to link wasm-operator host services: {e}"),
        })?;
        wasmtime_wasi::p3::cli::add_to_linker(&mut linker).map_err(|e| {
            QueryError::ExecutionError {
                cause: format!("failed to link WASI CLI interfaces: {e}"),
            }
        })?;
        add_wasi_clocks_to_linker(&mut linker).map_err(|e| QueryError::ExecutionError {
            cause: format!("failed to link WASI clock interfaces: {e}"),
        })?;

        let config_blob =
            serde_json::to_string(&cfg.config).map_err(|e| QueryError::ExecutionError {
                cause: format!("failed to serialize operator config: {e}"),
            })?;
        let mut store = Store::new(
            &engine,
            HostState::with_config_and_limits(
                config_blob,
                "opl_wasm_operator".to_string(),
                cfg.max_memory_bytes,
            ),
        );
        store.set_hostcall_fuel(cfg.max_hostcall_bytes);
        store.limiter(|state| state as &mut dyn wasmtime::ResourceLimiter);

        let epoch_ticks = (cfg.call_timeout.as_millis() as u64)
            .div_ceil(EPOCH_TICK_MS)
            .max(1);
        Self::arm_guard(
            &mut store,
            cfg.execution_guard,
            cfg.fuel_per_call,
            epoch_ticks,
        )?;

        let instance = futures::executor::block_on(WasmOperator::instantiate_async(
            &mut store, &component, &linker,
        ))
        .map_err(|e| QueryError::ExecutionError {
            cause: format!("failed to instantiate wasm operator: {e}"),
        })?;

        Self::arm_guard(
            &mut store,
            cfg.execution_guard,
            cfg.fuel_per_call,
            epoch_ticks,
        )?;
        store.data_mut().begin_guest_call();
        let init_res = futures::executor::block_on(store.run_concurrent(async |accessor| {
            instance
                .otel_otap_dataflow_plugin_lifecycle()
                .call_initialize(accessor)
                .await
        }))
        .map_err(|e| QueryError::ExecutionError {
            cause: format!("wasm operator initialize trapped: {e}"),
        })?
        .map_err(|e| QueryError::ExecutionError {
            cause: format!("wasm operator initialize failed: {e}"),
        })?;
        if let Err(err) = init_res {
            return Err(QueryError::ExecutionError {
                cause: format!("wasm operator initialize returned error: {}", err.message),
            });
        }

        Ok(Self {
            selection,
            fields: cfg.fields,
            scratch: ColumnarKernelScratch::default(),
            id_bitmap_pool: IdBitmapPool::new(),
            store,
            instance,
            execution_guard: cfg.execution_guard,
            fuel_per_call: cfg.fuel_per_call,
            epoch_ticks,
            poisoned: false,
        })
    }

    fn arm_guard(
        store: &mut Store<HostState>,
        guard: ExecutionGuard,
        fuel_per_call: u64,
        epoch_ticks: u64,
    ) -> QueryResult<()> {
        match guard {
            ExecutionGuard::Fuel => {
                store
                    .set_fuel(fuel_per_call)
                    .map_err(|e| QueryError::ExecutionError {
                        cause: format!("failed to set wasm fuel: {e}"),
                    })?;
            }
            ExecutionGuard::Epoch => {
                store.set_epoch_deadline(epoch_ticks);
            }
        }
        Ok(())
    }

    /// Execute the operator stage directly on an [`OtapArrowRecords`] batch.
    pub async fn apply_batch(
        &mut self,
        mut otap_batch: OtapArrowRecords,
    ) -> QueryResult<OtapArrowRecords> {
        if self.poisoned {
            return Err(QueryError::ExecutionError {
                cause: "wasm operator instance is poisoned after an earlier trap".into(),
            });
        }

        columnar_kernel::ensure_plain_ids(&mut otap_batch).map_err(|e| {
            QueryError::ExecutionError {
                cause: format!("failed to decode OTAP ids: {e}"),
            }
        })?;

        // Native OPL predicate evaluation: passthrough batches return immediately
        // without crossing into Wasmtime.
        let Some(masks) = self.selection.evaluate(&otap_batch)? else {
            return Ok(otap_batch);
        };

        let slice = columnar_kernel::read_number_points_with_masks(
            &mut otap_batch,
            masks.metric_mask.as_ref(),
            masks.dp_mask.as_ref(),
            self.fields,
            &mut self.scratch,
        )
        .map_err(|e| QueryError::ExecutionError {
            cause: format!("failed to project number points: {e}"),
        })?;
        if slice.row_indices.is_empty() {
            return Ok(otap_batch);
        }

        Self::arm_guard(
            &mut self.store,
            self.execution_guard,
            self.fuel_per_call,
            self.epoch_ticks,
        )?;
        self.store.data_mut().begin_guest_call();

        let op_slice =
            crate::operator_bindings::otel::otap_dataflow_plugin::otel_kernels::NumberPointSlice {
                row_indices: slice.row_indices,
                series_hash_lo: slice.series_hash_lo,
                series_hash_hi: slice.series_hash_hi,
                time_unix_nano: slice.time_unix_nano,
                start_time_unix_nano: slice.start_time_unix_nano,
                value_kind: slice.value_kind,
                value_bits: slice.value_bits,
            };

        let call_res = self
            .store
            .run_concurrent(async |accessor| {
                self.instance
                    .otel_otap_dataflow_plugin_number_point_operator()
                    .call_apply(accessor, op_slice)
                    .await
            })
            .await;

        let op_mutation = match call_res {
            Ok(Ok(plan)) => plan,
            Ok(Err(e)) | Err(e) => {
                self.poisoned = true;
                return Err(QueryError::ExecutionError {
                    cause: format!("wasm operator apply trapped: {e}"),
                });
            }
        };

        let mutation =
            crate::bindings::otel::otap_dataflow_plugin::otel_kernels::NumberPointMutation {
                row_indices: op_mutation.row_indices,
                keep: op_mutation.keep,
                start_time_unix_nano: op_mutation.start_time_unix_nano,
                value_kind: op_mutation.value_kind,
                value_bits: op_mutation.value_bits,
            };

        columnar_kernel::mutate_number_points(otap_batch, &mutation, &mut self.id_bitmap_pool)
            .map_err(|e| QueryError::ExecutionError {
                cause: format!("failed to apply operator mutation plan: {e}"),
            })
    }
}

#[async_trait(?Send)]
impl PipelineStage for WasmNumberPointOperatorStage {
    async fn execute(
        &mut self,
        otap_batch: OtapArrowRecords,
        _session_context: &SessionContext,
        _config_options: &ConfigOptions,
        _task_context: Arc<TaskContext>,
        _exec_state: &mut ExecutionState,
    ) -> QueryResult<OtapArrowRecords> {
        self.apply_batch(otap_batch).await
    }

    fn parent_behavior(&self) -> ParentBehavior {
        ParentBehavior::Preserves
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_opl_predicate_before_loading_wasm() {
        let mut cfg = WasmNumberPointOperatorConfig::new(PathBuf::from("/nonexistent.wasm"));
        cfg.metric_predicate =
            Some("is_monotonic == true && aggregation_temporality == 2".to_string());
        let err = WasmNumberPointOperatorStage::try_new(cfg)
            .err()
            .expect("invalid OPL predicate must fail");
        assert!(err.to_string().contains("invalid metric_predicate OPL"));
    }
}
