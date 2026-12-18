// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Position 1 (`WASM calling OPL`) `metric_start_time` guest plugin.
//!
//! Compiles OPL metric and datapoint predicates once during `initialize` via
//! `prepare-number-point-selection`, registers the compiled selection handle as
//! the host-side passthrough interest filter, and reuses `metric-start-time-core`
//! on the projected typed columnar slices.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use metric_start_time_core::{PluginConfig, SumCache};
use otel_arrow_dfe_wasm_guest_sdk::{
    InitError, Lifecycle, MetricType, NumberPointFields, NumberPointMutation,
    OplNumberPointSelection, Output, Pdata, Plugin, export_plugin, get_config,
    mutate_number_points, prepare_number_point_selection, register_opl_selection_interest,
    select_number_points,
};

static CACHE: Mutex<Option<SumCache>> = Mutex::new(None);
static SELECTION_HANDLE: AtomicU32 = AtomicU32::new(0);

struct MetricStartTimeWasmOpl;

impl Lifecycle for MetricStartTimeWasmOpl {
    async fn initialize() -> Result<(), InitError> {
        let cfg = get_config::<Option<PluginConfig>>()
            .await
            .map_err(|e| InitError {
                message: e.to_string(),
            })?
            .unwrap_or_default();
        if let Ok(mut guard) = CACHE.lock() {
            *guard = Some(SumCache::new(cfg));
        }

        let spec = OplNumberPointSelection {
            metric_type: Some(MetricType::Sum),
            metric_predicate: Some(
                "is_monotonic == true and aggregation_temporality == 2".to_string(),
            ),
            datapoint_predicate: Some(
                r#"start_time_unix_nano == null or start_time_unix_nano == timestamp"1970-01-01T00:00:00Z" or start_time_unix_nano == time_unix_nano"#
                    .to_string(),
            ),
            fields: NumberPointFields::SERIES_HASH
                | NumberPointFields::TIME_UNIX_NANO
                | NumberPointFields::VALUE,
        };
        let handle = prepare_number_point_selection(spec)
            .await
            .map_err(|message| InitError { message })?;
        SELECTION_HANDLE.store(handle, Ordering::Relaxed);
        register_opl_selection_interest(handle).await;
        Ok(())
    }
}

impl Plugin for MetricStartTimeWasmOpl {
    async fn process(data: Pdata) -> Vec<Output> {
        let handle = SELECTION_HANDLE.load(Ordering::Relaxed);
        let slice = select_number_points(&data, handle).await;
        if slice.row_indices.is_empty() {
            return vec![Output { port: None, data }];
        }

        let eval = {
            let mut guard = CACHE.lock().expect("cache mutex poisoned");
            let cache = guard.get_or_insert_with(|| SumCache::new(PluginConfig::default()));
            cache.evaluate_batch(
                &slice.series_hash_lo,
                &slice.series_hash_hi,
                &slice.time_unix_nano,
                &slice.value_kind,
                &slice.value_bits,
            )
        };

        let plan = NumberPointMutation {
            row_indices: slice.row_indices,
            keep: eval.keep,
            start_time_unix_nano: Some(eval.start_times),
            value_kind: Some(slice.value_kind),
            value_bits: Some(eval.value_bits),
        };
        let out = mutate_number_points(data, plan).await;
        vec![Output {
            port: None,
            data: out,
        }]
    }
}

export_plugin!(MetricStartTimeWasmOpl);
