// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Synchronous WASI P2 `metric_start_time` operator for the RFC #5243 prototype.
//!
//! Exports both `apply-direct` (subtraction inside WASM) and `apply-baselines`
//! (returns baseline values so the host subtracts with native Arrow kernels).

use std::sync::Mutex;

use metric_start_time_core::{PluginConfig, SumCache};

wit_bindgen::generate!({
    world: "number-point-udo",
    path: "../../wit-proto",
});

use exports::otel::otap_dataflow_operator::number_point_operator::{
    Guest, NumberPointOutput, NumberPointSlice,
};
use otel::otap_dataflow_operator::types::OperatorError;

static CACHE: Mutex<Option<SumCache>> = Mutex::new(None);

struct MetricStartTimeP2;

fn run(batch: NumberPointSlice, subtract: bool) -> Result<NumberPointOutput, OperatorError> {
    let n = batch.time_unix_nano.len();
    if batch.series_hash_lo.len() != n
        || batch.series_hash_hi.len() != n
        || batch.value_kind.len() != n
        || batch.value_bits.len() != n
    {
        return Err(OperatorError::InvalidInput(
            "mismatched input column lengths".into(),
        ));
    }

    let mut guard = CACHE
        .lock()
        .map_err(|_| OperatorError::Failed("cache mutex poisoned".into()))?;
    let cache = guard.get_or_insert_with(|| SumCache::new(PluginConfig::default()));
    let eval = if subtract {
        cache.evaluate_batch(
            &batch.series_hash_lo,
            &batch.series_hash_hi,
            &batch.time_unix_nano,
            &batch.value_kind,
            &batch.value_bits,
        )
    } else {
        cache.evaluate_batch_baselines(
            &batch.series_hash_lo,
            &batch.series_hash_hi,
            &batch.time_unix_nano,
            &batch.value_kind,
            &batch.value_bits,
        )
    };

    Ok(NumberPointOutput {
        keep: eval.keep,
        start_time_unix_nano: Some(eval.start_times),
        value_kind: Some(batch.value_kind),
        value_bits: Some(eval.value_bits),
    })
}

impl Guest for MetricStartTimeP2 {
    fn initialize(config_json: String) -> Result<(), OperatorError> {
        let cfg: PluginConfig = serde_json::from_str::<Option<PluginConfig>>(&config_json)
            .map_err(|e| OperatorError::InvalidConfig(e.to_string()))?
            .unwrap_or_default();
        let mut guard = CACHE
            .lock()
            .map_err(|_| OperatorError::Failed("cache mutex poisoned".into()))?;
        *guard = Some(SumCache::new(cfg));
        Ok(())
    }

    fn apply_direct(batch: NumberPointSlice) -> Result<NumberPointOutput, OperatorError> {
        run(batch, true)
    }

    fn apply_baselines(batch: NumberPointSlice) -> Result<NumberPointOutput, OperatorError> {
        run(batch, false)
    }
}

export!(MetricStartTimeP2);
