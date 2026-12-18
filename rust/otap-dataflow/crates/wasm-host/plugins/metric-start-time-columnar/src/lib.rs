// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Track C `metric_start_time` WASM guest plugin (`subtract_initial_point` for
//! cumulative monotonic `Sum`) built purely on composable OTel-semantic columnar
//! primitives (`read-number-points`, `mutate-number-points`, and
//! `register-number-point-interest`).
//!
//! Nothing in the host or WIT contract knows about `metric_start_time` or
//! `subtract_initial_point`.

use std::sync::Mutex;

use metric_start_time_core::{PluginConfig, SumCache};
use otel_arrow_dfe_wasm_guest_sdk::{
    AggregationTemporality, InitError, Lifecycle, MetricType, NumberPointFields, NumberPointFilter,
    NumberPointMutation, Output, Pdata, Plugin, export_plugin, get_config, mutate_number_points,
    read_number_points, register_number_point_interest,
};

/// Process-wide linear-memory cache. Under `wasm32-wasip3` async exports,
/// `thread_local!` storage is torn down across `process` calls, whereas a
/// `static Mutex` in linear memory persists for the instance's lifetime.
static CACHE: Mutex<Option<SumCache>> = Mutex::new(None);

const CUMULATIVE_SUM_MISSING_START: NumberPointFilter = NumberPointFilter {
    metric_type: Some(MetricType::Sum),
    temporality: Some(AggregationTemporality::Cumulative),
    is_monotonic: Some(true),
    missing_start_time: true,
};

struct MetricStartTimeColumnar;

impl Lifecycle for MetricStartTimeColumnar {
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
        // Register our OTel-semantic interest filter so the host forwards
        // passthrough batches without entering WASM.
        register_number_point_interest(CUMULATIVE_SUM_MISSING_START).await;
        Ok(())
    }
}

impl Plugin for MetricStartTimeColumnar {
    async fn process(data: Pdata) -> Vec<Output> {
        let fields = NumberPointFields::SERIES_HASH
            | NumberPointFields::TIME_UNIX_NANO
            | NumberPointFields::VALUE;
        let slice = read_number_points(&data, CUMULATIVE_SUM_MISSING_START, fields).await;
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

export_plugin!(MetricStartTimeColumnar);
