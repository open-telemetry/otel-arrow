// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Track C `metric_start_time` WASM guest plugin (`subtract_initial_point` for
//! cumulative monotonic `Sum`) built purely on composable OTel-semantic columnar
//! primitives (`read-number-points`, `mutate-number-points`, and
//! `register-number-point-interest`).
//!
//! Nothing in the host or WIT contract knows about `metric_start_time` or
//! `subtract_initial_point`.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Mutex;

use otel_arrow_dfe_wasm_guest_sdk::{
    AggregationTemporality, InitError, Lifecycle, MetricType, NumberPointFields, NumberPointFilter,
    NumberPointMutation, Output, Pdata, Plugin, export_plugin, get_config, mutate_number_points,
    read_number_points, register_number_point_interest,
};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct PluginConfig {
    #[serde(default = "default_gc_interval_secs")]
    gc_interval_secs: u64,
    #[serde(default = "default_max_series")]
    max_series: usize,
}

const fn default_gc_interval_secs() -> u64 {
    600
}

const fn default_max_series() -> usize {
    500_000
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            gc_interval_secs: default_gc_interval_secs(),
            max_series: default_max_series(),
        }
    }
}

/// Zero-overhead identity hasher for `(u64, u64)` keys that are already 128-bit
/// `xxh3_128` hashes computed on the host. Avoids redundant SipHash inside WASM.
#[derive(Default)]
struct PrehashedKeyHasher(u64);

impl Hasher for PrehashedKeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() >= 8 {
            self.0 ^= u64::from_ne_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 ^= i;
    }
}

type FastSeriesMap<V> = HashMap<(u64, u64), V, BuildHasherDefault<PrehashedKeyHasher>>;

#[derive(Clone, Copy)]
struct InitialPoint {
    start_time: i64,
    initial_bits: u64,
    last_bits: u64,
    last_seen_ns: i64,
}

struct SumCache {
    gc_interval_ns: i64,
    max_series: usize,
    last_gc_ns: i64,
    entries: FastSeriesMap<InitialPoint>,
}

impl SumCache {
    fn new(cfg: PluginConfig) -> Self {
        Self {
            gc_interval_ns: (cfg.gc_interval_secs as i64).saturating_mul(1_000_000_000),
            max_series: cfg.max_series,
            last_gc_ns: 0,
            entries: FastSeriesMap::default(),
        }
    }

    #[inline]
    fn maybe_gc(&mut self, now_ns: i64) {
        if self.gc_interval_ns > 0 && now_ns.saturating_sub(self.last_gc_ns) >= self.gc_interval_ns
        {
            let cutoff = now_ns.saturating_sub(self.gc_interval_ns);
            self.entries.retain(|_, v| v.last_seen_ns >= cutoff);
            self.last_gc_ns = now_ns;
        }
    }

    /// Evaluate one cumulative monotonic `Sum` datapoint under `subtract_initial_point`.
    /// Returns `Some((start_time, adjusted_bits))` to keep, or `None` to drop the initial point.
    #[inline]
    fn process_point(
        &mut self,
        key: (u64, u64),
        ts: i64,
        kind: u8,
        bits: u64,
    ) -> Option<(i64, u64)> {
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_seen_ns = ts;
            if kind == 1 {
                let val = f64::from_bits(bits);
                let prev = f64::from_bits(entry.last_bits);
                if val < prev {
                    // Counter reset: drop this point and re-seed from it.
                    entry.start_time = ts;
                    entry.initial_bits = bits;
                    entry.last_bits = bits;
                    return None;
                }
                entry.last_bits = bits;
                let init = f64::from_bits(entry.initial_bits);
                return Some((entry.start_time, (val - init).to_bits()));
            } else {
                let val = bits as i64;
                let prev = entry.last_bits as i64;
                if val < prev {
                    // Counter reset: drop this point and re-seed from it.
                    entry.start_time = ts;
                    entry.initial_bits = bits;
                    entry.last_bits = bits;
                    return None;
                }
                entry.last_bits = bits;
                let init = entry.initial_bits as i64;
                return Some((entry.start_time, val.wrapping_sub(init) as u64));
            }
        }

        if self.entries.len() < self.max_series {
            let _ = self.entries.insert(
                key,
                InitialPoint {
                    start_time: ts,
                    initial_bits: bits,
                    last_bits: bits,
                    last_seen_ns: ts,
                },
            );
        }
        None
    }
}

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
        let n = slice.row_indices.len();
        if n == 0 {
            return vec![Output { port: None, data }];
        }

        let mut keep = Vec::with_capacity(n);
        let mut start_times = Vec::with_capacity(n);
        let mut value_bits = Vec::with_capacity(n);
        let mut any_dropped = false;

        {
            let mut guard = CACHE.lock().expect("cache mutex poisoned");
            let cache = guard.get_or_insert_with(|| SumCache::new(PluginConfig::default()));
            let max_ts = slice.time_unix_nano.iter().copied().max().unwrap_or(0);
            cache.maybe_gc(max_ts);

            for i in 0..n {
                let key = (slice.series_hash_lo[i], slice.series_hash_hi[i]);
                let ts = slice.time_unix_nano[i];
                let kind = slice.value_kind[i];
                let bits = slice.value_bits[i];
                if let Some((start_ts, adj_bits)) = cache.process_point(key, ts, kind, bits) {
                    keep.push(true);
                    start_times.push(start_ts);
                    value_bits.push(adj_bits);
                } else {
                    any_dropped = true;
                    keep.push(false);
                    start_times.push(0);
                    value_bits.push(0);
                }
            }
        }

        let plan = NumberPointMutation {
            row_indices: slice.row_indices,
            keep: any_dropped.then_some(keep),
            start_time_unix_nano: Some(start_times),
            value_kind: Some(slice.value_kind),
            value_bits: Some(value_bits),
        };
        let out = mutate_number_points(data, plan).await;
        vec![Output {
            port: None,
            data: out,
        }]
    }
}

export_plugin!(MetricStartTimeColumnar);
