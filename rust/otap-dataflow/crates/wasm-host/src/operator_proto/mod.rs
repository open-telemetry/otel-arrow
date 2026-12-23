// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Experimental synchronous WASI P2 `PipelineStage` prototype for RFC #5243.
//!
//! Tests three open questions without modifying `pdata`, `query-engine`, or
//! `wasm-guest-sdk/wit/plugin.wit`:
//! 1. `metric_start_time` returning adjusted values (WASM subtraction) versus
//!    returning baselines for native host subtraction (indexed loop and Arrow
//!    compute kernel).
//! 2. In-place selection masks (preserving row order) versus splitting and
//!    concatenating disjoint batches (`ConditionalPipelineStage` style).
//! 3. A string/attribute-heavy log redaction operator modeled on
//!    `AaronRM/otel-arrow#4`, plus batch chunking under the 16 KiB canonical
//!    lift budget.
//!
//! NOTE: `attr_hash.rs` and `number_points.rs` are copied from draft PR #5223
//! purely for this throwaway prototype; series identity still needs
//! reconciliation with `temporal_reaggregation_processor/identity.rs`.

#![allow(missing_docs)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use arrow::array::{Array, BooleanArray, Int32Array, TimestampNanosecondArray, UInt8Array};
use arrow::buffer::BooleanBuffer;
use async_trait::async_trait;
use datafusion::config::ConfigOptions;
use datafusion::execution::TaskContext;
use datafusion::execution::context::SessionContext;
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata::arrays::{MaybeDictArrayAccessor, NullableArrayAccessor};
use otel_arrow_dfe_pdata::otap::filter::{IdBitmapPool, filter_otap_batch};
use otel_arrow_dfe_pdata::otap::raw_batch_store::RawMetricsStore;
use otel_arrow_dfe_pdata::otap::transform::concatenate::{ConcatOptions, concatenate};
use otel_arrow_dfe_pdata::otap::{Metrics, OtapBatchStore};
use otel_arrow_dfe_pdata::otlp::metrics::MetricType;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::schema::consts;
use otel_arrow_dfe_query_engine::error::{Error as QueryError, Result as QueryResult};
use otel_arrow_dfe_query_engine::pipeline::state::ExecutionState;
use otel_arrow_dfe_query_engine::pipeline::{ParentBehavior, PipelineStage};
use regex::{RegexSet, RegexSetBuilder};
use wasmtime::component::{Component, Linker, ResourceTable};
use wasmtime::{Config, Engine, ResourceLimiter, Store, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

#[allow(dead_code, clippy::all, clippy::pedantic)]
mod attr_hash;
mod log_strings;
#[allow(dead_code, clippy::all, clippy::pedantic)]
mod number_points;

#[allow(unsafe_code, unused_qualifications, clippy::all, clippy::pedantic)]
mod number_bindings {
    wasmtime::component::bindgen!({
        world: "number-point-udo",
        path: "wit-proto",
    });
}

#[allow(unsafe_code, unused_qualifications, clippy::all, clippy::pedantic)]
mod string_bindings {
    wasmtime::component::bindgen!({
        world: "string-edit-udo",
        path: "wit-proto",
    });
}

pub use number_points::ValueApplyMode;
pub use string_bindings::exports::otel::otap_dataflow_operator::string_edit_operator::ValueTarget;

const EPOCH_TICK_MS: u64 = 10;
const DEFAULT_MAX_MEMORY_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_MAX_HOSTCALL_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_FUEL_PER_CALL: u64 = 200_000_000;
const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(5);
const PREFILTER_PROGRAM_LIMIT: usize = 1024 * 1024;
const CUMULATIVE_TEMPORALITY: i32 = 2;

/// Execution guard used to bound synchronous operator calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OperatorGuard {
    /// Cooperative wall-clock epoch interruption (no per-block fuel codegen).
    #[default]
    Epoch,
    /// Wasmtime deterministic instruction-fuel metering.
    Fuel,
}

/// RAII handle that stops the background epoch ticker when dropped.
struct EpochTickerGuard {
    stop: Arc<AtomicBool>,
}

impl EpochTickerGuard {
    fn spawn(engine: Engine) -> QueryResult<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let _ = thread::Builder::new()
            .name("wasm-p2-epoch-ticker".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(EPOCH_TICK_MS));
                    engine.increment_epoch();
                }
            })
            .map_err(|e| QueryError::ExecutionError {
                cause: format!("failed to spawn epoch ticker: {e}"),
            })?;
        Ok(Self { stop })
    }
}

impl Drop for EpochTickerGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Minimal sandboxed WASI P2 host state: empty WASI context (no preopened
/// directories, network, args, or env) plus a linear-memory ceiling.
struct OperatorHostState {
    wasi: WasiCtx,
    table: ResourceTable,
    limits: StoreLimits,
}

impl OperatorHostState {
    fn new(max_memory_bytes: usize) -> Self {
        Self {
            wasi: WasiCtxBuilder::new().build(),
            table: ResourceTable::new(),
            limits: StoreLimitsBuilder::new()
                .memory_size(max_memory_bytes)
                .build(),
        }
    }
}

impl WasiView for OperatorHostState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl ResourceLimiter for OperatorHostState {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.limits.memory_growing(current, desired, maximum)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.limits.table_growing(current, desired, maximum)
    }
}

fn build_sync_engine_and_store(
    wasm_path: &std::path::Path,
    guard: OperatorGuard,
    max_memory_bytes: usize,
    max_hostcall_bytes: usize,
    call_timeout: Duration,
) -> QueryResult<(
    Component,
    Linker<OperatorHostState>,
    Store<OperatorHostState>,
    Option<EpochTickerGuard>,
    u64,
)> {
    let mut cfg = Config::new();
    let _ = cfg.wasm_component_model(true);
    match guard {
        OperatorGuard::Epoch => {
            let _ = cfg.epoch_interruption(true);
        }
        OperatorGuard::Fuel => {
            let _ = cfg.consume_fuel(true);
        }
    }
    let engine = Engine::new(&cfg).map_err(|e| QueryError::ExecutionError {
        cause: format!("failed to build wasmtime engine: {e}"),
    })?;
    let ticker = match guard {
        OperatorGuard::Epoch => Some(EpochTickerGuard::spawn(engine.clone())?),
        OperatorGuard::Fuel => None,
    };
    let component =
        Component::from_file(&engine, wasm_path).map_err(|e| QueryError::ExecutionError {
            cause: format!("failed to load wasm component {wasm_path:?}: {e}"),
        })?;
    let mut linker = Linker::new(&engine);
    // NOTE: Prototype links full sync WASI P2 against an empty `WasiCtx`; a
    // production host would link only the narrow CLI/clocks/io subset needed.
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker).map_err(|e| QueryError::ExecutionError {
        cause: format!("failed to link sync WASI P2: {e}"),
    })?;

    let mut store = Store::new(&engine, OperatorHostState::new(max_memory_bytes));
    store.set_hostcall_fuel(max_hostcall_bytes);
    store.limiter(|s| s as &mut dyn ResourceLimiter);

    let epoch_ticks = u64::try_from(call_timeout.as_millis())
        .unwrap_or(u64::MAX)
        .div_ceil(EPOCH_TICK_MS)
        .max(1);
    Ok((component, linker, store, ticker, epoch_ticks))
}

fn arm_guard(
    store: &mut Store<OperatorHostState>,
    guard: OperatorGuard,
    fuel_per_call: u64,
    epoch_ticks: u64,
) -> QueryResult<()> {
    match guard {
        OperatorGuard::Epoch => store.set_epoch_deadline(epoch_ticks),
        OperatorGuard::Fuel => {
            store
                .set_fuel(fuel_per_call)
                .map_err(|e| QueryError::ExecutionError {
                    cause: format!("failed to set fuel: {e}"),
                })?;
        }
    }
    Ok(())
}

/// Configuration for [`WasmNumberPointStage`].
#[derive(Debug, Clone)]
pub struct WasmNumberPointConfig {
    pub wasm_path: PathBuf,
    pub config_json: String,
    pub apply_mode: ValueApplyMode,
    pub guard: OperatorGuard,
    pub max_memory_bytes: usize,
    pub max_hostcall_bytes: usize,
    pub fuel_per_call: u64,
    pub call_timeout: Duration,
    /// Optional row cap per synchronous WASM call (for chunking under tight
    /// canonical lift budgets such as 16 KiB).
    pub max_chunk_rows: Option<usize>,
    /// When true, select only cumulative monotonic `Sum` rows whose
    /// `start_time_unix_nano` is absent, null, 0, or equal to `time_unix_nano`.
    pub filter_cumulative_missing_start: bool,
}

impl WasmNumberPointConfig {
    #[must_use]
    pub fn new(wasm_path: PathBuf) -> Self {
        Self {
            wasm_path,
            config_json: "null".into(),
            apply_mode: ValueApplyMode::Replace,
            guard: OperatorGuard::Epoch,
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            max_hostcall_bytes: DEFAULT_MAX_HOSTCALL_BYTES,
            fuel_per_call: DEFAULT_FUEL_PER_CALL,
            call_timeout: DEFAULT_CALL_TIMEOUT,
            max_chunk_rows: None,
            filter_cumulative_missing_start: true,
        }
    }
}

/// Synchronous WASI P2 `NumberDataPoints` operator implementing [`PipelineStage`].
pub struct WasmNumberPointStage {
    store: Store<OperatorHostState>,
    instance: number_bindings::NumberPointUdo,
    apply_mode: ValueApplyMode,
    guard: OperatorGuard,
    fuel_per_call: u64,
    epoch_ticks: u64,
    max_chunk_rows: Option<usize>,
    filter_cumulative_missing_start: bool,
    scratch: number_points::NumberPointScratch,
    bitmap_pool: IdBitmapPool,
    wasm_calls: u64,
    poisoned: bool,
    _ticker: Option<EpochTickerGuard>,
}

impl WasmNumberPointStage {
    pub fn try_new(cfg: WasmNumberPointConfig) -> QueryResult<Self> {
        let (component, linker, mut store, ticker, epoch_ticks) = build_sync_engine_and_store(
            &cfg.wasm_path,
            cfg.guard,
            cfg.max_memory_bytes,
            cfg.max_hostcall_bytes,
            cfg.call_timeout,
        )?;
        arm_guard(&mut store, cfg.guard, cfg.fuel_per_call, epoch_ticks)?;
        let instance = number_bindings::NumberPointUdo::instantiate(
            &mut store, &component, &linker,
        )
        .map_err(|e| QueryError::ExecutionError {
            cause: format!("failed to instantiate number-point operator: {e}"),
        })?;
        arm_guard(&mut store, cfg.guard, cfg.fuel_per_call, epoch_ticks)?;
        instance
            .otel_otap_dataflow_operator_number_point_operator()
            .call_initialize(&mut store, &cfg.config_json)
            .map_err(|e| QueryError::ExecutionError {
                cause: format!("number-point operator initialize trapped: {e}"),
            })?
            .map_err(|e| QueryError::ExecutionError {
                cause: format!("number-point operator initialize failed: {e:?}"),
            })?;

        Ok(Self {
            store,
            instance,
            apply_mode: cfg.apply_mode,
            guard: cfg.guard,
            fuel_per_call: cfg.fuel_per_call,
            epoch_ticks,
            max_chunk_rows: cfg.max_chunk_rows,
            filter_cumulative_missing_start: cfg.filter_cumulative_missing_start,
            scratch: number_points::NumberPointScratch::default(),
            bitmap_pool: IdBitmapPool::new(),
            wasm_calls: 0,
            poisoned: false,
            _ticker: ticker,
        })
    }

    #[must_use]
    pub const fn wasm_calls(&self) -> u64 {
        self.wasm_calls
    }

    /// Execute synchronously over `otap_batch` with optional caller-provided masks.
    pub fn apply_batch_with_masks(
        &mut self,
        mut otap_batch: OtapArrowRecords,
        metric_mask: Option<&BooleanArray>,
        dp_mask: Option<&BooleanArray>,
        exec_state: Option<&mut ExecutionState>,
    ) -> QueryResult<OtapArrowRecords> {
        if self.poisoned {
            return Err(QueryError::ExecutionError {
                cause: "wasm operator instance is poisoned".into(),
            });
        }
        number_points::ensure_plain_number_point_ids(&mut otap_batch).map_err(|e| {
            QueryError::ExecutionError {
                cause: format!("failed to decode OTAP ids: {e}"),
            }
        })?;

        let owned_masks =
            if metric_mask.is_none() && dp_mask.is_none() && self.filter_cumulative_missing_start {
                match cumulative_missing_start_masks(&otap_batch) {
                    Some(m) => Some(m),
                    None => return Ok(otap_batch),
                }
            } else {
                None
            };
        let eff_m = metric_mask.or_else(|| owned_masks.as_ref().map(|(m, _)| m));
        let eff_d = dp_mask.or_else(|| owned_masks.as_ref().map(|(_, d)| d));

        let fields = number_points::NumberPointFields::SERIES_HASH
            | number_points::NumberPointFields::TIME_UNIX_NANO
            | number_points::NumberPointFields::VALUE;
        let slice = number_points::project_number_points_with_masks(
            &mut otap_batch,
            eff_m,
            eff_d,
            fields,
            &mut self.scratch,
        )
        .map_err(|e| QueryError::ExecutionError {
            cause: format!("failed to project number points: {e}"),
        })?;

        let total = slice.row_indices.len();
        if total == 0 {
            return Ok(otap_batch);
        }

        let chunk_size = self.max_chunk_rows.unwrap_or(total).max(1);
        let mut all_keep: Option<Vec<bool>> = None;
        let mut all_starts: Option<Vec<i64>> = None;
        let mut all_kinds: Option<Vec<u8>> = None;
        let mut all_bits: Option<Vec<u64>> = None;

        for start in (0..total).step_by(chunk_size) {
            let end = (start + chunk_size).min(total);
            let chunk_len = end - start;
            let wit_slice = number_bindings::exports::otel::otap_dataflow_operator::number_point_operator::NumberPointSlice {
                series_hash_lo: slice.series_hash_lo[start..end].to_vec(),
                series_hash_hi: slice.series_hash_hi[start..end].to_vec(),
                time_unix_nano: slice.time_unix_nano[start..end].to_vec(),
                value_kind: slice.value_kind[start..end].to_vec(),
                value_bits: slice.value_bits[start..end].to_vec(),
            };

            arm_guard(
                &mut self.store,
                self.guard,
                self.fuel_per_call,
                self.epoch_ticks,
            )?;
            self.poisoned = true;
            self.wasm_calls += 1;
            let guest = self
                .instance
                .otel_otap_dataflow_operator_number_point_operator();
            let call_res = match self.apply_mode {
                ValueApplyMode::Replace => guest.call_apply_direct(&mut self.store, &wit_slice),
                ValueApplyMode::SubtractBaseline | ValueApplyMode::SubtractBaselineArrow => {
                    guest.call_apply_baselines(&mut self.store, &wit_slice)
                }
            };
            let out = call_res
                .map_err(|e| QueryError::ExecutionError {
                    cause: format!("number-point operator trapped: {e}"),
                })?
                .map_err(|e| {
                    // Recoverable error is fail-closed for this batch without
                    // poisoning the instance.
                    self.poisoned = false;
                    QueryError::ExecutionError {
                        cause: format!("number-point operator returned error: {e:?}"),
                    }
                })?;
            self.poisoned = false;

            if let Some(k) = out.keep {
                if k.len() != chunk_len {
                    return Err(QueryError::ExecutionError {
                        cause: "mismatched keep mask length from operator".into(),
                    });
                }
                let buf = all_keep.get_or_insert_with(|| vec![true; total]);
                buf[start..end].copy_from_slice(&k);
            }
            if let Some(s) = out.start_time_unix_nano {
                if s.len() != chunk_len {
                    return Err(QueryError::ExecutionError {
                        cause: "mismatched start_time length from operator".into(),
                    });
                }
                let buf = all_starts.get_or_insert_with(|| vec![0; total]);
                buf[start..end].copy_from_slice(&s);
            }
            if let Some(vk) = out.value_kind {
                if vk.len() != chunk_len {
                    return Err(QueryError::ExecutionError {
                        cause: "mismatched value_kind length from operator".into(),
                    });
                }
                let buf = all_kinds.get_or_insert_with(|| vec![0; total]);
                buf[start..end].copy_from_slice(&vk);
            }
            if let Some(vb) = out.value_bits {
                if vb.len() != chunk_len {
                    return Err(QueryError::ExecutionError {
                        cause: "mismatched value_bits length from operator".into(),
                    });
                }
                let buf = all_bits.get_or_insert_with(|| vec![0; total]);
                buf[start..end].copy_from_slice(&vb);
            }
        }

        let dropped = all_keep
            .as_ref()
            .map_or(0, |k| k.iter().filter(|&&b| !b).count());
        let mutation = number_points::NumberPointMutation {
            row_indices: slice.row_indices,
            keep: all_keep,
            start_time_unix_nano: all_starts,
            value_kind: all_kinds,
            value_bits: all_bits,
        };
        let out = number_points::mutate_number_points_with_mode(
            otap_batch,
            &mutation,
            self.apply_mode,
            &mut self.bitmap_pool,
        )
        .map_err(|e| QueryError::ExecutionError {
            cause: format!("failed to apply number-point mutation: {e}"),
        })?;
        if dropped > 0
            && let Some(state) = exec_state
        {
            state.add_filtered(dropped);
        }
        Ok(out)
    }
}

#[async_trait(?Send)]
impl PipelineStage for WasmNumberPointStage {
    async fn execute(
        &mut self,
        otap_batch: OtapArrowRecords,
        _session_context: &SessionContext,
        _config_options: &ConfigOptions,
        _task_context: Arc<TaskContext>,
        exec_state: &mut ExecutionState,
    ) -> QueryResult<OtapArrowRecords> {
        self.apply_batch_with_masks(otap_batch, None, None, Some(exec_state))
    }

    fn parent_behavior(&self) -> ParentBehavior {
        ParentBehavior::Preserves
    }
}

/// Build `(metric_mask, dp_mask)` matching cumulative monotonic `Sum` rows whose
/// `start_time_unix_nano` is absent, null, 0, or equal to `time_unix_nano`.
/// Returns `None` when zero metrics or zero data points match.
#[must_use]
pub fn cumulative_missing_start_masks(
    records: &OtapArrowRecords,
) -> Option<(BooleanArray, BooleanArray)> {
    let m_mask = cumulative_monotonic_sum_metric_mask(records)?;
    let dp_rb = records.get(ArrowPayloadType::NumberDataPoints)?;
    let n_dp = dp_rb.num_rows();
    if n_dp == 0 {
        return None;
    }
    let times = dp_rb
        .column_by_name(consts::TIME_UNIX_NANO)?
        .as_any()
        .downcast_ref::<TimestampNanosecondArray>()?;
    let starts = dp_rb
        .column_by_name(consts::START_TIME_UNIX_NANO)
        .and_then(|c| c.as_any().downcast_ref::<TimestampNanosecondArray>());

    let mut dp_flags = Vec::with_capacity(n_dp);
    let mut any_dp = false;
    for i in 0..n_dp {
        let missing = match starts {
            None => true,
            Some(sc) => {
                !sc.is_valid(i) || {
                    let s = sc.value(i);
                    s == 0 || (times.is_valid(i) && s == times.value(i))
                }
            }
        };
        dp_flags.push(missing);
        any_dp |= missing;
    }
    if !any_dp {
        return None;
    }
    Some((
        m_mask,
        BooleanArray::new(BooleanBuffer::from(dp_flags), None),
    ))
}

/// Build a metric-level mask selecting cumulative monotonic `Sum` rows.
/// Returns `None` when zero metrics match.
#[must_use]
pub fn cumulative_monotonic_sum_metric_mask(records: &OtapArrowRecords) -> Option<BooleanArray> {
    let m_rb = records.get(ArrowPayloadType::UnivariateMetrics)?;
    let n_m = m_rb.num_rows();
    if n_m == 0 {
        return None;
    }
    let m_types = m_rb
        .column_by_name(consts::METRIC_TYPE)?
        .as_any()
        .downcast_ref::<UInt8Array>()?;
    let is_mono = m_rb
        .column_by_name(consts::IS_MONOTONIC)
        .and_then(|c| c.as_any().downcast_ref::<BooleanArray>());
    let temp = m_rb
        .column_by_name(consts::AGGREGATION_TEMPORALITY)
        .and_then(|c| MaybeDictArrayAccessor::<Int32Array>::try_new(c).ok());

    let sum_code = MetricType::Sum as u8;
    let mut flags = Vec::with_capacity(n_m);
    let mut any = false;
    for i in 0..n_m {
        let ok = m_types.is_valid(i)
            && m_types.value(i) == sum_code
            && is_mono.is_some_and(|m| m.is_valid(i) && m.value(i))
            && temp.as_ref().and_then(|t| t.value_at(i)) == Some(CUMULATIVE_TEMPORALITY);
        flags.push(ok);
        any |= ok;
    }
    any.then(|| BooleanArray::new(BooleanBuffer::from(flags), None))
}

/// Simulate `ConditionalPipelineStage` by splitting `otap_batch` into matching
/// and unmatched metric sub-batches with `filter_otap_batch`, running `stage`
/// on the matching slice, and concatenating with `reindex: false`.
pub fn split_and_apply_conditional(
    stage: &mut WasmNumberPointStage,
    otap_batch: &OtapArrowRecords,
    bitmap_pool: &mut IdBitmapPool,
) -> QueryResult<OtapArrowRecords> {
    let Some(mask) = cumulative_monotonic_sum_metric_mask(otap_batch) else {
        return Ok(otap_batch.clone());
    };
    if mask.true_count() == mask.len() {
        return stage.apply_batch_with_masks(otap_batch.clone(), None, None, None);
    }
    let inv = arrow::compute::not(&mask).map_err(|e| QueryError::ExecutionError {
        cause: format!("failed to invert metric mask: {e}"),
    })?;
    let matching = filter_otap_batch(&mask, otap_batch, bitmap_pool).map_err(|e| {
        QueryError::ExecutionError {
            cause: format!("failed to filter matching branch: {e}"),
        }
    })?;
    let rest = filter_otap_batch(&inv, otap_batch, bitmap_pool).map_err(|e| {
        QueryError::ExecutionError {
            cause: format!("failed to filter default branch: {e}"),
        }
    })?;
    let processed = stage.apply_batch_with_masks(matching, None, None, None)?;
    concatenate_two_metrics(processed, rest)
}

fn concatenate_two_metrics(
    left: OtapArrowRecords,
    right: OtapArrowRecords,
) -> QueryResult<OtapArrowRecords> {
    let left_m: Metrics = left.try_into().map_err(|e| QueryError::ExecutionError {
        cause: format!("expected metrics batch: {e}"),
    })?;
    let right_m: Metrics = right.try_into().map_err(|e| QueryError::ExecutionError {
        cause: format!("expected metrics batch: {e}"),
    })?;
    let mut items = [left_m.into_batches(), right_m.into_batches()];
    let merged = concatenate::<{ Metrics::COUNT }>(&mut items, ConcatOptions { reindex: false })
        .map_err(|e| QueryError::ExecutionError {
            cause: format!("failed to concatenate metric branches: {e}"),
        })?;
    let raw = RawMetricsStore::from_batches(merged);
    let store = Metrics::try_from(raw).map_err(|e| QueryError::ExecutionError {
        cause: format!("invalid concatenated metrics batch: {e}"),
    })?;
    Ok(OtapArrowRecords::from(store))
}

/// Configuration for [`WasmStringEditStage`].
#[derive(Debug, Clone)]
pub struct WasmStringEditConfig {
    pub wasm_path: PathBuf,
    /// Node-level host gate; plugin configuration cannot enable this.
    pub allow_log_value_access: bool,
    pub value_patterns: Vec<String>,
    pub targets: Vec<ValueTarget>,
    pub config_json: String,
    pub guard: OperatorGuard,
    pub max_memory_bytes: usize,
    pub max_hostcall_bytes: usize,
    pub fuel_per_call: u64,
    pub call_timeout: Duration,
}

impl WasmStringEditConfig {
    #[must_use]
    pub fn new(wasm_path: PathBuf, value_patterns: Vec<String>) -> Self {
        Self {
            wasm_path,
            allow_log_value_access: false,
            value_patterns,
            targets: vec![ValueTarget::Body, ValueTarget::RecordAttribute],
            config_json: "null".into(),
            guard: OperatorGuard::Epoch,
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            max_hostcall_bytes: DEFAULT_MAX_HOSTCALL_BYTES,
            fuel_per_call: DEFAULT_FUEL_PER_CALL,
            call_timeout: DEFAULT_CALL_TIMEOUT,
        }
    }
}

/// Synchronous WASI P2 log string-editing operator implementing [`PipelineStage`].
pub struct WasmStringEditStage {
    store: Store<OperatorHostState>,
    instance: string_bindings::StringEditUdo,
    prefilter: RegexSet,
    targets: Vec<ValueTarget>,
    guard: OperatorGuard,
    fuel_per_call: u64,
    epoch_ticks: u64,
    wasm_calls: u64,
    poisoned: bool,
    _ticker: Option<EpochTickerGuard>,
}

impl WasmStringEditStage {
    pub fn try_new(cfg: WasmStringEditConfig) -> QueryResult<Self> {
        if !cfg.allow_log_value_access {
            return Err(QueryError::ExecutionError {
                cause: "log value access is disabled by node configuration".into(),
            });
        }
        let prefilter = RegexSetBuilder::new(&cfg.value_patterns)
            .size_limit(PREFILTER_PROGRAM_LIMIT)
            .build()
            .map_err(|e| QueryError::ExecutionError {
                cause: format!("invalid prefilter regex set: {e}"),
            })?;

        let (component, linker, mut store, ticker, epoch_ticks) = build_sync_engine_and_store(
            &cfg.wasm_path,
            cfg.guard,
            cfg.max_memory_bytes,
            cfg.max_hostcall_bytes,
            cfg.call_timeout,
        )?;
        arm_guard(&mut store, cfg.guard, cfg.fuel_per_call, epoch_ticks)?;
        let instance = string_bindings::StringEditUdo::instantiate(&mut store, &component, &linker)
            .map_err(|e| QueryError::ExecutionError {
                cause: format!("failed to instantiate string-edit operator: {e}"),
            })?;
        arm_guard(&mut store, cfg.guard, cfg.fuel_per_call, epoch_ticks)?;
        instance
            .otel_otap_dataflow_operator_string_edit_operator()
            .call_initialize(&mut store, &cfg.config_json)
            .map_err(|e| QueryError::ExecutionError {
                cause: format!("string-edit operator initialize trapped: {e}"),
            })?
            .map_err(|e| QueryError::ExecutionError {
                cause: format!("string-edit operator initialize failed: {e:?}"),
            })?;

        Ok(Self {
            store,
            instance,
            prefilter,
            targets: cfg.targets,
            guard: cfg.guard,
            fuel_per_call: cfg.fuel_per_call,
            epoch_ticks,
            wasm_calls: 0,
            poisoned: false,
            _ticker: ticker,
        })
    }

    #[must_use]
    pub const fn wasm_calls(&self) -> u64 {
        self.wasm_calls
    }

    /// Prefilter, scan inside WASM, validate edits, and rewrite atomically.
    /// Returns an error and drops `otap_batch` on any trap or operator error.
    pub fn apply_batch(&mut self, otap_batch: OtapArrowRecords) -> QueryResult<OtapArrowRecords> {
        if self.poisoned {
            return Err(QueryError::ExecutionError {
                cause: "string-edit operator instance is poisoned".into(),
            });
        }
        let sel = log_strings::select_log_strings(&otap_batch, &self.prefilter, &self.targets)
            .map_err(|cause| QueryError::ExecutionError { cause })?;
        if sel.values.is_empty() {
            return Ok(otap_batch);
        }

        arm_guard(
            &mut self.store,
            self.guard,
            self.fuel_per_call,
            self.epoch_ticks,
        )?;
        self.poisoned = true;
        self.wasm_calls += 1;
        let edits = self
            .instance
            .otel_otap_dataflow_operator_string_edit_operator()
            .call_apply_strings(&mut self.store, &sel.values)
            .map_err(|e| QueryError::ExecutionError {
                cause: format!("string-edit operator trapped: {e}"),
            })?
            .map_err(|e| {
                self.poisoned = false;
                QueryError::ExecutionError {
                    cause: format!("string-edit operator failed: {e:?}"),
                }
            })?;
        self.poisoned = false;

        if edits.is_empty() {
            return Ok(otap_batch);
        }
        log_strings::validate_edits(&sel, &edits)
            .map_err(|cause| QueryError::ExecutionError { cause })?;
        log_strings::apply_log_edits(otap_batch, &sel, &edits)
            .map_err(|cause| QueryError::ExecutionError { cause })
    }
}

#[async_trait(?Send)]
impl PipelineStage for WasmStringEditStage {
    async fn execute(
        &mut self,
        otap_batch: OtapArrowRecords,
        _session_context: &SessionContext,
        _config_options: &ConfigOptions,
        _task_context: Arc<TaskContext>,
        _exec_state: &mut ExecutionState,
    ) -> QueryResult<OtapArrowRecords> {
        self.apply_batch(otap_batch)
    }

    fn parent_behavior(&self) -> ParentBehavior {
        ParentBehavior::Preserves
    }
}
