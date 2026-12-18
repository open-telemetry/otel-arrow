// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Pure `subtract_initial_point` state machine shared across Track C guest
//! plugins (specialized columnar WIT, WASM-calling-OPL, and OPL-calling-WASM).

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use serde::Deserialize;

/// Configuration shared by all `metric_start_time` WASM guest plugins.
#[derive(Debug, Deserialize)]
pub struct PluginConfig {
    #[serde(default = "default_gc_interval_secs")]
    pub gc_interval_secs: u64,
    #[serde(default = "default_max_series")]
    pub max_series: usize,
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
pub struct PrehashedKeyHasher(u64);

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

/// Per-series cache for cumulative monotonic `Sum` `subtract_initial_point`.
pub struct SumCache {
    gc_interval_ns: i64,
    max_series: usize,
    last_gc_ns: i64,
    entries: FastSeriesMap<InitialPoint>,
}

/// Output of evaluating a projected columnar slice against [`SumCache`].
pub struct BatchEvaluation {
    pub keep: Option<Vec<bool>>,
    pub start_times: Vec<i64>,
    pub value_bits: Vec<u64>,
}

impl SumCache {
    #[must_use]
    pub fn new(cfg: PluginConfig) -> Self {
        Self {
            gc_interval_ns: (cfg.gc_interval_secs as i64).saturating_mul(1_000_000_000),
            max_series: cfg.max_series,
            last_gc_ns: 0,
            entries: FastSeriesMap::default(),
        }
    }

    #[inline]
    pub fn maybe_gc(&mut self, now_ns: i64) {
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
    pub fn process_point(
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

    /// Evaluate a full projected batch of datapoints and produce mutation columns.
    pub fn evaluate_batch(
        &mut self,
        series_hash_lo: &[u64],
        series_hash_hi: &[u64],
        time_unix_nano: &[i64],
        value_kind: &[u8],
        value_bits: &[u64],
    ) -> BatchEvaluation {
        let n = time_unix_nano.len();
        let mut keep = Vec::with_capacity(n);
        let mut start_times = Vec::with_capacity(n);
        let mut out_bits = Vec::with_capacity(n);
        let mut any_dropped = false;

        let max_ts = time_unix_nano.iter().copied().max().unwrap_or(0);
        self.maybe_gc(max_ts);

        for i in 0..n {
            let key = (series_hash_lo[i], series_hash_hi[i]);
            if let Some((start_ts, adj_bits)) =
                self.process_point(key, time_unix_nano[i], value_kind[i], value_bits[i])
            {
                keep.push(true);
                start_times.push(start_ts);
                out_bits.push(adj_bits);
            } else {
                any_dropped = true;
                keep.push(false);
                start_times.push(0);
                out_bits.push(0);
            }
        }

        BatchEvaluation {
            keep: any_dropped.then_some(keep),
            start_times,
            value_bits: out_bits,
        }
    }
}
