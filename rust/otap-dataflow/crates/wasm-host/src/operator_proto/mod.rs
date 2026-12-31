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
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use arrow::array::{Array, BooleanArray, Int32Array, TimestampNanosecondArray, UInt8Array};
use arrow::buffer::BooleanBuffer;
use arrow::datatypes::UInt16Type;
use async_trait::async_trait;
use datafusion::config::ConfigOptions;
use datafusion::execution::TaskContext;
use datafusion::execution::context::SessionContext;
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata::arrays::{MaybeDictArrayAccessor, NullableArrayAccessor};
use otel_arrow_dfe_pdata::otap::filter::{
    ChildBatchFilterIdHelper, IdBitmapPool, filter_otap_batch,
};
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

#[allow(dead_code)]
mod attr_hash;
mod log_strings;
#[cfg(test)]
#[allow(dead_code)]
#[path = "../../plugins/metric-start-time-p2-udo/core/src/lib.rs"]
mod metric_start_time_core_tests;
#[allow(dead_code)]
mod number_points;
mod wasi_sync;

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
const MAX_GUEST_MEMORIES: usize = 1;
const MAX_GUEST_TABLES: usize = 2;
const MAX_GUEST_CORE_TABLE_ELEMENTS: usize = 5_000;
const MAX_GUEST_INSTANCES: usize = 16;
const MAX_RESOURCE_TABLE_ENTRIES: usize = 128;
const MAX_COMPONENT_HANDLES: usize = 128;
const DEFAULT_MAX_HOSTCALL_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_FUEL_PER_CALL: u64 = 200_000_000;
const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(5);
const PREFILTER_PROGRAM_LIMIT: usize = 1024 * 1024;
const MAX_GUEST_ERROR_LEN: usize = 256;
const CUMULATIVE_TEMPORALITY: i32 = 2;

fn truncate_guest_msg(msg: &str) -> String {
    if msg.len() <= MAX_GUEST_ERROR_LEN {
        return msg.to_owned();
    }
    let end = msg.floor_char_boundary(MAX_GUEST_ERROR_LEN);
    format!("{}...[truncated]", &msg[..end])
}

fn format_number_point_error(
    err: &number_bindings::otel::otap_dataflow_operator::types::OperatorError,
) -> String {
    use number_bindings::otel::otap_dataflow_operator::types::OperatorError;
    match err {
        OperatorError::InvalidConfig(msg) => {
            format!("invalid-config: {}", truncate_guest_msg(msg))
        }
        OperatorError::InvalidInput(msg) => {
            format!("invalid-input: {}", truncate_guest_msg(msg))
        }
        OperatorError::StateLimitExceeded => "state-limit-exceeded".into(),
        OperatorError::Failed(msg) => format!("failed: {}", truncate_guest_msg(msg)),
    }
}

fn string_edit_error_kind(
    err: &string_bindings::otel::otap_dataflow_operator::types::OperatorError,
) -> &'static str {
    use string_bindings::otel::otap_dataflow_operator::types::OperatorError;
    // Never propagate raw guest error strings from log-value operators so a
    // buggy or untrusted guest cannot leak unredacted log payloads into host
    // errors or Nacks.
    match err {
        OperatorError::InvalidConfig(_) => "invalid-config",
        OperatorError::InvalidInput(_) => "invalid-input",
        OperatorError::StateLimitExceeded => "state-limit-exceeded",
        OperatorError::Failed(_) => "failed",
    }
}

/// Execution guard used to bound synchronous operator calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OperatorGuard {
    /// Cooperative wall-clock epoch interruption (no per-block fuel codegen).
    #[default]
    Epoch,
    /// Wasmtime deterministic instruction-fuel metering.
    Fuel,
}

/// RAII handle that wakes and joins the background epoch ticker when dropped.
struct EpochTickerGuard {
    state: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl EpochTickerGuard {
    fn spawn(engine: Engine) -> QueryResult<Self> {
        let state = Arc::new((Mutex::new(false), Condvar::new()));
        let state_bg = Arc::clone(&state);
        let handle = thread::Builder::new()
            .name("wasm-p2-epoch-ticker".into())
            .spawn(move || {
                let (lock, cvar) = &*state_bg;
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*stopped {
                    let (guard, _) = cvar
                        .wait_timeout(stopped, Duration::from_millis(EPOCH_TICK_MS))
                        .unwrap_or_else(|e| e.into_inner());
                    stopped = guard;
                    if !*stopped {
                        engine.increment_epoch();
                    }
                }
            })
            .map_err(|e| QueryError::ExecutionError {
                cause: format!("failed to spawn epoch ticker: {e}"),
            })?;
        Ok(Self {
            state,
            handle: Some(handle),
        })
    }
}

impl Drop for EpochTickerGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        {
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
        }
        cvar.notify_one();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Minimal sandboxed WASI P2 host state backed by pure-synchronous stubs
/// (no preopened directories, network, args, env, or Tokio `block_on`) plus a
/// linear-memory ceiling.
struct OperatorHostState {
    table: ResourceTable,
    limits: StoreLimits,
    monotonic_origin: Instant,
}

impl OperatorHostState {
    fn new(max_memory_bytes: usize) -> Self {
        let mut table = ResourceTable::new();
        table.set_max_capacity(MAX_RESOURCE_TABLE_ENTRIES);
        Self {
            table,
            limits: StoreLimitsBuilder::new()
                .memory_size(max_memory_bytes)
                .table_elements(MAX_GUEST_CORE_TABLE_ELEMENTS)
                .memories(MAX_GUEST_MEMORIES)
                .tables(MAX_GUEST_TABLES)
                .instances(MAX_GUEST_INSTANCES)
                .build(),
            monotonic_origin: Instant::now(),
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

    fn memories(&self) -> usize {
        self.limits.memories()
    }

    fn tables(&self) -> usize {
        self.limits.tables()
    }

    fn instances(&self) -> usize {
        self.limits.instances()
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
    let component =
        Component::from_file(&engine, wasm_path).map_err(|e| QueryError::ExecutionError {
            cause: format!("failed to load wasm component {wasm_path:?}: {e}"),
        })?;
    let mut linker = Linker::new(&engine);
    wasi_sync::add_sync_wasi_p2_stubs(&mut linker).map_err(|e| QueryError::ExecutionError {
        cause: format!("failed to link sync WASI P2 stubs: {e}"),
    })?;
    let ticker = match guard {
        OperatorGuard::Epoch => Some(EpochTickerGuard::spawn(engine.clone())?),
        OperatorGuard::Fuel => None,
    };

    let mut store = Store::new(&engine, OperatorHostState::new(max_memory_bytes));
    store.set_hostcall_fuel(max_hostcall_bytes);
    store.set_max_component_handles(MAX_COMPONENT_HANDLES);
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

/// Accumulates optional per-chunk operator outputs while preserving per-chunk
/// omission semantics and validating paired `value_kind`/`value_bits` presence.
struct ChunkMutationMerger {
    total: usize,
    keep: Option<Vec<bool>>,
    start_times: Option<Vec<i64>>,
    start_time_mask: Option<Vec<bool>>,
    saw_none_starts: bool,
    value_kind: Option<Vec<u8>>,
    value_bits: Option<Vec<u64>>,
    value_mask: Option<Vec<bool>>,
    saw_none_values: bool,
}

impl ChunkMutationMerger {
    fn new(total: usize) -> Self {
        Self {
            total,
            keep: None,
            start_times: None,
            start_time_mask: None,
            saw_none_starts: false,
            value_kind: None,
            value_bits: None,
            value_mask: None,
            saw_none_values: false,
        }
    }

    fn merge_chunk(
        &mut self,
        start: usize,
        chunk_len: usize,
        keep: Option<&[bool]>,
        start_time_unix_nano: Option<&[i64]>,
        value_kind: Option<&[u8]>,
        value_bits: Option<&[u64]>,
    ) -> QueryResult<()> {
        let end = start + chunk_len;
        if let Some(k) = keep {
            if k.len() != chunk_len {
                return Err(QueryError::ExecutionError {
                    cause: "mismatched keep mask length from operator".into(),
                });
            }
            let buf = self.keep.get_or_insert_with(|| vec![true; self.total]);
            buf[start..end].copy_from_slice(k);
        }

        if let Some(s) = start_time_unix_nano {
            if s.len() != chunk_len {
                return Err(QueryError::ExecutionError {
                    cause: "mismatched start_time length from operator".into(),
                });
            }
            if self.saw_none_starts && self.start_time_mask.is_none() {
                self.start_time_mask = Some(vec![false; self.total]);
            }
            let buf = self.start_times.get_or_insert_with(|| vec![0; self.total]);
            buf[start..end].copy_from_slice(s);
            if let Some(ref mut mask) = self.start_time_mask {
                mask[start..end].fill(true);
            }
        } else {
            self.saw_none_starts = true;
            if self.start_times.is_some() && self.start_time_mask.is_none() {
                let mut mask = vec![false; self.total];
                mask[..start].fill(true);
                self.start_time_mask = Some(mask);
            }
        }

        match (value_kind, value_bits) {
            (Some(vk), Some(vb)) => {
                if vk.len() != chunk_len {
                    return Err(QueryError::ExecutionError {
                        cause: "mismatched value_kind length from operator".into(),
                    });
                }
                if vb.len() != chunk_len {
                    return Err(QueryError::ExecutionError {
                        cause: "mismatched value_bits length from operator".into(),
                    });
                }
                if self.saw_none_values && self.value_mask.is_none() {
                    self.value_mask = Some(vec![false; self.total]);
                }
                let kbuf = self.value_kind.get_or_insert_with(|| vec![0; self.total]);
                let bbuf = self.value_bits.get_or_insert_with(|| vec![0; self.total]);
                kbuf[start..end].copy_from_slice(vk);
                bbuf[start..end].copy_from_slice(vb);
                if let Some(ref mut mask) = self.value_mask {
                    mask[start..end].fill(true);
                }
            }
            (None, None) => {
                self.saw_none_values = true;
                if self.value_bits.is_some() && self.value_mask.is_none() {
                    let mut mask = vec![false; self.total];
                    mask[..start].fill(true);
                    self.value_mask = Some(mask);
                }
            }
            _ => {
                return Err(QueryError::ExecutionError {
                    cause: "value_kind and value_bits must both be present or absent in chunk"
                        .into(),
                });
            }
        }

        Ok(())
    }

    fn into_mutation(self, row_indices: Vec<u32>) -> (usize, number_points::NumberPointMutation) {
        let dropped = self
            .keep
            .as_ref()
            .map_or(0, |k| k.iter().filter(|&&b| !b).count());
        let mutation = number_points::NumberPointMutation {
            row_indices,
            keep: self.keep,
            start_time_unix_nano: self.start_times,
            start_time_mask: self.start_time_mask,
            value_kind: self.value_kind,
            value_bits: self.value_bits,
            value_mask: self.value_mask,
        };
        (dropped, mutation)
    }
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
                cause: format!(
                    "number-point operator initialize failed: {}",
                    format_number_point_error(&e)
                ),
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
        let (dropped, mutation) = if chunk_size >= total {
            let wit_slice = number_bindings::exports::otel::otap_dataflow_operator::number_point_operator::NumberPointSlice {
                series_hash_lo: slice.series_hash_lo,
                series_hash_hi: slice.series_hash_hi,
                time_unix_nano: slice.time_unix_nano,
                value_kind: slice.value_kind,
                value_bits: slice.value_bits,
            };
            let out = self.call_number_point_guest(&wit_slice, true)?;
            validate_single_chunk_output(total, &out)?;
            let dropped = out
                .keep
                .as_ref()
                .map_or(0, |k| k.iter().filter(|&&b| !b).count());
            let mutation = number_points::NumberPointMutation {
                row_indices: slice.row_indices,
                keep: out.keep,
                start_time_unix_nano: out.start_time_unix_nano,
                start_time_mask: None,
                value_kind: out.value_kind,
                value_bits: out.value_bits,
                value_mask: None,
            };
            (dropped, mutation)
        } else {
            let mut merger = ChunkMutationMerger::new(total);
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
                let out = self.call_number_point_guest(&wit_slice, start == 0)?;
                merger.merge_chunk(
                    start,
                    chunk_len,
                    out.keep.as_deref(),
                    out.start_time_unix_nano.as_deref(),
                    out.value_kind.as_deref(),
                    out.value_bits.as_deref(),
                )?;
            }
            merger.into_mutation(slice.row_indices)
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
        self.poisoned = false;
        if dropped > 0
            && let Some(state) = exec_state
        {
            state.add_filtered(dropped);
        }
        Ok(out)
    }

    fn call_number_point_guest(
        &mut self,
        wit_slice: &number_bindings::exports::otel::otap_dataflow_operator::number_point_operator::NumberPointSlice,
        is_first_chunk: bool,
    ) -> QueryResult<
        number_bindings::exports::otel::otap_dataflow_operator::number_point_operator::NumberPointOutput,
    >{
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
            ValueApplyMode::Replace => guest.call_apply_direct(&mut self.store, wit_slice),
            ValueApplyMode::SubtractBaseline | ValueApplyMode::SubtractBaselineArrow => {
                guest.call_apply_baselines(&mut self.store, wit_slice)
            }
        };
        call_res
            .map_err(|e| QueryError::ExecutionError {
                cause: format!("number-point operator trapped: {e}"),
            })?
            .map_err(|e| {
                // Only the first chunk has not committed partial guest state;
                // mid-batch errors leave the stateful instance poisoned.
                if is_first_chunk {
                    self.poisoned = false;
                }
                QueryError::ExecutionError {
                    cause: format!(
                        "number-point operator returned error: {}",
                        format_number_point_error(&e)
                    ),
                }
            })
    }
}

fn validate_single_chunk_output(
    expected_len: usize,
    out: &number_bindings::exports::otel::otap_dataflow_operator::number_point_operator::NumberPointOutput,
) -> QueryResult<()> {
    if let Some(ref k) = out.keep
        && k.len() != expected_len
    {
        return Err(QueryError::ExecutionError {
            cause: "mismatched keep mask length from operator".into(),
        });
    }
    if let Some(ref s) = out.start_time_unix_nano
        && s.len() != expected_len
    {
        return Err(QueryError::ExecutionError {
            cause: "mismatched start_time length from operator".into(),
        });
    }
    match (&out.value_kind, &out.value_bits) {
        (Some(vk), Some(vb)) => {
            if vk.len() != expected_len {
                return Err(QueryError::ExecutionError {
                    cause: "mismatched value_kind length from operator".into(),
                });
            }
            if vb.len() != expected_len {
                return Err(QueryError::ExecutionError {
                    cause: "mismatched value_bits length from operator".into(),
                });
            }
        }
        (None, None) => {}
        _ => {
            return Err(QueryError::ExecutionError {
                cause: "value_kind and value_bits must both be present or absent in output".into(),
            });
        }
    }
    Ok(())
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
    // `filter_otap_batch` and `reindex: false` concatenation require plain IDs;
    // decode once before splitting so delta chains stay intact across branches.
    let decoded;
    let plain_batch = if number_points::all_number_point_ids_plain(otap_batch) {
        otap_batch
    } else {
        let mut cloned = otap_batch.clone();
        cloned
            .decode_transport_optimized_ids()
            .map_err(|e| QueryError::ExecutionError {
                cause: format!("failed to decode OTAP ids: {e}"),
            })?;
        decoded = cloned;
        &decoded
    };
    let inv = arrow::compute::not(&mask).map_err(|e| QueryError::ExecutionError {
        cause: format!("failed to invert metric mask: {e}"),
    })?;
    let matching = filter_otap_batch(&mask, plain_batch, bitmap_pool).map_err(|e| {
        QueryError::ExecutionError {
            cause: format!("failed to filter matching branch: {e}"),
        }
    })?;
    let rest = filter_otap_batch(&inv, plain_batch, bitmap_pool).map_err(|e| {
        QueryError::ExecutionError {
            cause: format!("failed to filter default branch: {e}"),
        }
    })?;
    let processed = stage.apply_batch_with_masks(matching, None, None, None)?;
    concatenate_two_metrics(plain_batch, processed, rest, bitmap_pool)
}

fn concatenate_two_metrics(
    original: &OtapArrowRecords,
    mut left: OtapArrowRecords,
    mut right: OtapArrowRecords,
    bitmap_pool: &mut IdBitmapPool,
) -> QueryResult<OtapArrowRecords> {
    // Match `ConditionalPipelineStage` (`conditional.rs:375-421`): shared
    // parent attribute tables are removed before `reindex: false` concatenation
    // and restored once from `original` so shared resource/scope IDs are not
    // duplicated across branches.
    for payload_type in [
        ArrowPayloadType::ScopeAttrs,
        ArrowPayloadType::ResourceAttrs,
    ] {
        let _ = left.remove(payload_type);
        let _ = right.remove(payload_type);
    }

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
    let mut result = OtapArrowRecords::from(store);

    for payload_type in [
        ArrowPayloadType::ScopeAttrs,
        ArrowPayloadType::ResourceAttrs,
    ] {
        restore_original_parent_payload(original, &mut result, payload_type, bitmap_pool)?;
    }

    Ok(result)
}

fn restore_original_parent_payload(
    original: &OtapArrowRecords,
    result: &mut OtapArrowRecords,
    payload_type: ArrowPayloadType,
    bitmap_pool: &mut IdBitmapPool,
) -> QueryResult<()> {
    let Some(attrs_batch) = original.get(payload_type) else {
        return Ok(());
    };
    let Some(root_batch) = result.root_record_batch() else {
        return Ok(());
    };
    let Some(id_column) =
        UInt16Type::get_id_col_from_parent(root_batch, payload_type).map_err(|e| {
            QueryError::ExecutionError {
                cause: format!("failed to read parent id column for {payload_type:?}: {e}"),
            }
        })?
    else {
        return Ok(());
    };
    let Some(parent_ids) = attrs_batch.column_by_name(consts::PARENT_ID) else {
        return Err(QueryError::ExecutionError {
            cause: format!("{payload_type:?} batch is missing parent_id"),
        });
    };

    let mut referenced_ids = bitmap_pool.acquire();
    referenced_ids.populate(id_column.iter().flatten().map(u32::from));
    let selection = UInt16Type::build_selection_vec(parent_ids, &referenced_ids);
    bitmap_pool.release(referenced_ids);
    let selection = selection.map_err(|e| QueryError::ExecutionError {
        cause: format!("failed to build selection for {payload_type:?}: {e}"),
    })?;

    let kept = selection.true_count();
    if kept == attrs_batch.num_rows() {
        result
            .set(payload_type, attrs_batch.clone())
            .map_err(|e| QueryError::ExecutionError {
                cause: format!("failed to restore {payload_type:?}: {e}"),
            })?;
    } else if kept > 0 {
        let filtered =
            arrow::compute::filter_record_batch(attrs_batch, &selection).map_err(|e| {
                QueryError::ExecutionError {
                    cause: format!("failed to filter {payload_type:?}: {e}"),
                }
            })?;
        result
            .set(payload_type, filtered)
            .map_err(|e| QueryError::ExecutionError {
                cause: format!("failed to set filtered {payload_type:?}: {e}"),
            })?;
    }
    Ok(())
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
                cause: format!(
                    "string-edit operator initialize failed: {}",
                    string_edit_error_kind(&e)
                ),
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
                    cause: format!(
                        "string-edit operator failed: {}",
                        string_edit_error_kind(&e)
                    ),
                }
            })?;

        if edits.is_empty() {
            self.poisoned = false;
            return Ok(otap_batch);
        }
        // Keep the instance poisoned until guest output passes contract
        // validation and atomic zero-overlap rewrite.
        log_strings::validate_edits(&sel, &edits)
            .map_err(|cause| QueryError::ExecutionError { cause })?;
        let out = log_strings::apply_log_edits(otap_batch, &sel, &edits)
            .map_err(|cause| QueryError::ExecutionError { cause })?;
        self.poisoned = false;
        Ok(out)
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

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::Int64Array;
    use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
    use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::InstrumentationScope;
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
        AggregationTemporality, Metric, MetricsData, NumberDataPoint, ResourceMetrics,
        ScopeMetrics, Sum,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::resource::v1::Resource;
    use otel_arrow_dfe_pdata::testing::round_trip::otlp_to_otap;

    fn make_two_point_batch() -> OtapArrowRecords {
        let md = MetricsData::new(vec![ResourceMetrics::new(
            Resource::default(),
            vec![ScopeMetrics::new(
                InstrumentationScope::default(),
                vec![
                    Metric::build()
                        .name("m")
                        .data_sum(Sum::new(
                            AggregationTemporality::Cumulative,
                            true,
                            vec![
                                NumberDataPoint::build()
                                    .start_time_unix_nano(55u64)
                                    .time_unix_nano(1_000u64)
                                    .value_int(100)
                                    .finish(),
                                NumberDataPoint::build()
                                    .start_time_unix_nano(66u64)
                                    .time_unix_nano(2_000u64)
                                    .value_int(250)
                                    .finish(),
                            ],
                        ))
                        .finish(),
                ],
            )],
        )]);
        otlp_to_otap(&OtlpProtoMessage::Metrics(md))
    }

    /// Scenario: One chunk omits optional start_time and value outputs while another chunk
    /// provides them (in both chunk orders), and the merged mutation is applied across all
    /// `ValueApplyMode` variants.
    /// Guarantees: Omitted chunks retain their original start times and values instead of
    /// being zero-filled.
    #[test]
    fn chunk_merger_preserves_omitted_chunk_outputs() {
        for mode in [
            ValueApplyMode::Replace,
            ValueApplyMode::SubtractBaseline,
            ValueApplyMode::SubtractBaselineArrow,
        ] {
            // Chunk 0 omits outputs; chunk 1 supplies them.
            let mut m1 = ChunkMutationMerger::new(2);
            m1.merge_chunk(0, 1, None, None, None, None).expect("c0");
            let v1 = if mode == ValueApplyMode::Replace {
                999u64
            } else {
                50u64
            };
            m1.merge_chunk(1, 1, None, Some(&[777]), Some(&[0]), Some(&[v1]))
                .expect("c1");
            let (_, plan1) = m1.into_mutation(vec![0, 1]);
            let mut pool = IdBitmapPool::new();
            let out1 = number_points::mutate_number_points_with_mode(
                make_two_point_batch(),
                &plan1,
                mode,
                &mut pool,
            )
            .expect("apply 1");
            let dp1 = out1.get(ArrowPayloadType::NumberDataPoints).expect("dp");
            let starts1 = dp1
                .column_by_name(consts::START_TIME_UNIX_NANO)
                .expect("start")
                .as_any()
                .downcast_ref::<TimestampNanosecondArray>()
                .expect("ts");
            let ints1 = dp1
                .column_by_name(consts::INT_VALUE)
                .expect("int")
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64");
            assert_eq!(starts1.value(0), 55, "mode={mode:?}");
            assert_eq!(starts1.value(1), 777, "mode={mode:?}");
            assert_eq!(ints1.value(0), 100, "mode={mode:?}");
            let expected_v1 = if mode == ValueApplyMode::Replace {
                999
            } else {
                200
            };
            assert_eq!(ints1.value(1), expected_v1, "mode={mode:?}");

            // Chunk 0 supplies outputs; chunk 1 omits them.
            let mut m2 = ChunkMutationMerger::new(2);
            let v0 = if mode == ValueApplyMode::Replace {
                888u64
            } else {
                25u64
            };
            m2.merge_chunk(0, 1, None, Some(&[444]), Some(&[0]), Some(&[v0]))
                .expect("c0");
            m2.merge_chunk(1, 1, None, None, None, None).expect("c1");
            let (_, plan2) = m2.into_mutation(vec![0, 1]);
            let out2 = number_points::mutate_number_points_with_mode(
                make_two_point_batch(),
                &plan2,
                mode,
                &mut pool,
            )
            .expect("apply 2");
            let dp2 = out2.get(ArrowPayloadType::NumberDataPoints).expect("dp");
            let starts2 = dp2
                .column_by_name(consts::START_TIME_UNIX_NANO)
                .expect("start")
                .as_any()
                .downcast_ref::<TimestampNanosecondArray>()
                .expect("ts");
            let ints2 = dp2
                .column_by_name(consts::INT_VALUE)
                .expect("int")
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64");
            assert_eq!(starts2.value(0), 444, "mode={mode:?}");
            assert_eq!(starts2.value(1), 66, "mode={mode:?}");
            let expected_v0 = if mode == ValueApplyMode::Replace {
                888
            } else {
                75
            };
            assert_eq!(ints2.value(0), expected_v0, "mode={mode:?}");
            assert_eq!(ints2.value(1), 250, "mode={mode:?}");
        }
    }

    /// Scenario: A chunk supplies `value_kind` without `value_bits` (or vice versa).
    /// Guarantees: `ChunkMutationMerger::merge_chunk` rejects the mismatch immediately instead
    /// of hiding it across chunks.
    #[test]
    fn chunk_merger_rejects_mismatched_value_kind_and_bits_per_chunk() {
        let mut merger = ChunkMutationMerger::new(2);
        assert!(
            merger
                .merge_chunk(0, 1, None, None, Some(&[0]), None)
                .is_err()
        );
        assert!(
            merger
                .merge_chunk(1, 1, None, None, None, Some(&[42]))
                .is_err()
        );
    }

    /// Scenario: A mixed Sum/Gauge metrics batch shares `ResourceAttrs` and `ScopeAttrs`, is
    /// split into two branches with `filter_otap_batch`, and recombined with
    /// `concatenate_two_metrics`.
    /// Guarantees: Shared resource and scope attributes appear once rather than being duplicated
    /// across the concatenated branches.
    #[test]
    fn concatenate_two_metrics_deduplicates_shared_resource_and_scope_attrs() {
        use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{AnyValue, KeyValue};
        use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::Gauge;

        let md = MetricsData::new(vec![ResourceMetrics::new(
            Resource::build()
                .attributes(vec![KeyValue::new(
                    "service.name",
                    AnyValue::new_string("frontend"),
                )])
                .finish(),
            vec![ScopeMetrics::new(
                InstrumentationScope::build()
                    .name("http")
                    .attributes(vec![KeyValue::new(
                        "scope.env",
                        AnyValue::new_string("prod"),
                    )])
                    .finish(),
                vec![
                    Metric::build()
                        .name("g")
                        .data_gauge(Gauge::new(vec![
                            NumberDataPoint::build()
                                .time_unix_nano(1_000u64)
                                .value_int(10)
                                .finish(),
                        ]))
                        .finish(),
                    Metric::build()
                        .name("s")
                        .data_sum(Sum::new(
                            AggregationTemporality::Cumulative,
                            true,
                            vec![
                                NumberDataPoint::build()
                                    .time_unix_nano(1_000u64)
                                    .value_int(20)
                                    .finish(),
                            ],
                        ))
                        .finish(),
                ],
            )],
        )]);
        let batch = otlp_to_otap(&OtlpProtoMessage::Metrics(md));
        let orig_res_rows = batch
            .get(ArrowPayloadType::ResourceAttrs)
            .expect("ResourceAttrs")
            .num_rows();
        let orig_scope_rows = batch
            .get(ArrowPayloadType::ScopeAttrs)
            .expect("ScopeAttrs")
            .num_rows();

        let mask = cumulative_monotonic_sum_metric_mask(&batch).expect("sum mask");
        let inv = arrow::compute::not(&mask).expect("inv");
        let mut pool = IdBitmapPool::new();
        let left = filter_otap_batch(&mask, &batch, &mut pool).expect("left");
        let right = filter_otap_batch(&inv, &batch, &mut pool).expect("right");

        let merged = concatenate_two_metrics(&batch, left, right, &mut pool).expect("merged");
        assert_eq!(
            merged
                .get(ArrowPayloadType::ResourceAttrs)
                .expect("ResourceAttrs")
                .num_rows(),
            orig_res_rows
        );
        assert_eq!(
            merged
                .get(ArrowPayloadType::ScopeAttrs)
                .expect("ScopeAttrs")
                .num_rows(),
            orig_scope_rows
        );
    }

    /// Scenario: `cumulative_missing_start_masks` evaluates delta Sums, non-monotonic cumulative
    /// Sums, and cumulative monotonic Sums with `start == time`, null `start_time`, and an absent
    /// `start_time_unix_nano` column.
    /// Guarantees: Only cumulative monotonic Sums match, and missing-start selection includes
    /// `start == 0`, `start == time`, null start times, and absent start columns while excluding
    /// valid non-zero start times.
    #[test]
    fn cumulative_missing_start_masks_handles_temporality_monotonicity_and_start_states() {
        use arrow::array::RecordBatch;
        use arrow::buffer::NullBuffer;
        use arrow::datatypes::Schema;

        // Delta monotonic Sum and cumulative non-monotonic Sum must not match.
        let excluded = MetricsData::new(vec![ResourceMetrics::new(
            Resource::default(),
            vec![ScopeMetrics::new(
                InstrumentationScope::default(),
                vec![
                    Metric::build()
                        .name("delta_sum")
                        .data_sum(Sum::new(
                            AggregationTemporality::Delta,
                            true,
                            vec![
                                NumberDataPoint::build()
                                    .start_time_unix_nano(0u64)
                                    .time_unix_nano(1_000u64)
                                    .value_int(1)
                                    .finish(),
                            ],
                        ))
                        .finish(),
                    Metric::build()
                        .name("non_mono_sum")
                        .data_sum(Sum::new(
                            AggregationTemporality::Cumulative,
                            false,
                            vec![
                                NumberDataPoint::build()
                                    .start_time_unix_nano(0u64)
                                    .time_unix_nano(1_000u64)
                                    .value_int(2)
                                    .finish(),
                            ],
                        ))
                        .finish(),
                ],
            )],
        )]);
        let excluded_batch = otlp_to_otap(&OtlpProtoMessage::Metrics(excluded));
        assert!(cumulative_missing_start_masks(&excluded_batch).is_none());

        // Cumulative monotonic Sum with start == time (row 0) and valid preset start (row 1).
        let eq_md = MetricsData::new(vec![ResourceMetrics::new(
            Resource::default(),
            vec![ScopeMetrics::new(
                InstrumentationScope::default(),
                vec![
                    Metric::build()
                        .name("cum_sum")
                        .data_sum(Sum::new(
                            AggregationTemporality::Cumulative,
                            true,
                            vec![
                                NumberDataPoint::build()
                                    .start_time_unix_nano(1_000u64)
                                    .time_unix_nano(1_000u64)
                                    .value_int(10)
                                    .finish(),
                                NumberDataPoint::build()
                                    .start_time_unix_nano(500u64)
                                    .time_unix_nano(1_000u64)
                                    .value_int(20)
                                    .finish(),
                            ],
                        ))
                        .finish(),
                ],
            )],
        )]);
        let mut batch = otlp_to_otap(&OtlpProtoMessage::Metrics(eq_md));
        let (_, dp_mask) = cumulative_missing_start_masks(&batch).expect("start == time selected");
        assert!(dp_mask.value(0));
        assert!(!dp_mask.value(1));

        // Null start_time on row 1 selects both rows.
        let dp_rb = batch
            .get(ArrowPayloadType::NumberDataPoints)
            .expect("dp")
            .clone();
        let schema = dp_rb.schema();
        let start_idx = schema.index_of(consts::START_TIME_UNIX_NANO).expect("idx");
        let tz = dp_rb
            .column(start_idx)
            .as_any()
            .downcast_ref::<TimestampNanosecondArray>()
            .and_then(|c| c.timezone().map(Arc::<str>::from));
        let null_starts = TimestampNanosecondArray::new(
            arrow::buffer::ScalarBuffer::from(vec![500i64, 500i64]),
            Some(NullBuffer::from(vec![true, false])),
        )
        .with_timezone_opt(tz);
        let mut cols = dp_rb.columns().to_vec();
        cols[start_idx] = Arc::new(null_starts);
        batch
            .set(
                ArrowPayloadType::NumberDataPoints,
                RecordBatch::try_new(schema.clone(), cols).expect("rb"),
            )
            .expect("set");
        let (_, null_mask) = cumulative_missing_start_masks(&batch).expect("null start selected");
        assert!(!null_mask.value(0));
        assert!(null_mask.value(1));

        // Absent start_time_unix_nano column selects all rows.
        let mut fields: Vec<_> = schema.fields().iter().cloned().collect();
        let _ = fields.remove(start_idx);
        let mut cols_no_start = dp_rb.columns().to_vec();
        let _ = cols_no_start.remove(start_idx);
        batch
            .set(
                ArrowPayloadType::NumberDataPoints,
                RecordBatch::try_new(
                    Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone())),
                    cols_no_start,
                )
                .expect("rb no start"),
            )
            .expect("set");
        let (_, absent_mask) =
            cumulative_missing_start_masks(&batch).expect("absent start selects all");
        assert!(absent_mask.value(0));
        assert!(absent_mask.value(1));
    }
}
