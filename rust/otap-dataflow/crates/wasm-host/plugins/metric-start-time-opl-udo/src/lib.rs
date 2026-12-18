// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Position 2 (`OPL calling WASM`) `metric_start_time` User-Defined Operator (UDO).
//!
//! Exports `world wasm-operator`: the OPL `PipelineStage` evaluates predicates,
//! skips passthrough batches, projects typed columnar slices, invokes `apply`
//! once per matching batch, and applies the returned mutation plan natively.
//! This guest never holds a `pdata` handle or issues read/mutate hostcalls.

use std::sync::Mutex;

use metric_start_time_core::{PluginConfig, SumCache};
use otel_arrow_dfe_wasm_guest_sdk::export_number_point_operator;
use otel_arrow_dfe_wasm_guest_sdk::operator::{
    InitError, NumberPointMutation, NumberPointOperator, NumberPointSlice, OperatorLifecycle,
    get_config,
};

static CACHE: Mutex<Option<SumCache>> = Mutex::new(None);

struct MetricStartTimeOplUdo;

impl OperatorLifecycle for MetricStartTimeOplUdo {
    async fn initialize() -> Result<(), InitError> {
        let cfg = get_config::<Option<PluginConfig>>()
            .await
            .map_err(|message| InitError { message })?
            .unwrap_or_default();
        if let Ok(mut guard) = CACHE.lock() {
            *guard = Some(SumCache::new(cfg));
        }
        Ok(())
    }
}

impl NumberPointOperator for MetricStartTimeOplUdo {
    async fn apply(batch: NumberPointSlice) -> NumberPointMutation {
        let eval = {
            let mut guard = CACHE.lock().expect("cache mutex poisoned");
            let cache = guard.get_or_insert_with(|| SumCache::new(PluginConfig::default()));
            cache.evaluate_batch(
                &batch.series_hash_lo,
                &batch.series_hash_hi,
                &batch.time_unix_nano,
                &batch.value_kind,
                &batch.value_bits,
            )
        };

        NumberPointMutation {
            row_indices: batch.row_indices,
            keep: eval.keep,
            start_time_unix_nano: Some(eval.start_times),
            value_kind: Some(batch.value_kind),
            value_bits: Some(eval.value_bits),
        }
    }
}

export_number_point_operator!(MetricStartTimeOplUdo);
