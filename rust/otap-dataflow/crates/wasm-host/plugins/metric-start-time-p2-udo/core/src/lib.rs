// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Pure `subtract_initial_point` state machine shared across `metric_start_time`
//! WASM prototype guests.
//!
//! Supports both direct subtraction inside WASM (`evaluate_batch`) and emitting
//! baseline values for native Arrow subtraction on the host
//! (`evaluate_batch_baselines`).

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use serde::Deserialize;

/// Configuration shared by `metric_start_time` WASM guest plugins.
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

/// Identity hasher for `(u64, u64)` keys that are already 128-bit `xxh3_128`
/// hashes computed on the host. Avoids redundant SipHash inside WASM.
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
    value_kind: u8,
    initial_bits: u64,
    last_bits: u64,
    last_seen_ns: i64,
}

/// Per-series cache for cumulative monotonic `Sum` `subtract_initial_point`.
pub struct SumCache {
    gc_interval_ns: i64,
    max_series: usize,
    last_gc_ns: Option<i64>,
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
        let secs = i64::try_from(cfg.gc_interval_secs).unwrap_or(i64::MAX);
        Self {
            gc_interval_ns: secs.saturating_mul(1_000_000_000),
            max_series: cfg.max_series,
            last_gc_ns: None,
            entries: FastSeriesMap::default(),
        }
    }

    #[inline]
    pub fn maybe_gc(&mut self, now_ns: i64) {
        if self.gc_interval_ns <= 0 {
            return;
        }
        match self.last_gc_ns {
            None => self.last_gc_ns = Some(now_ns),
            Some(last) if now_ns.saturating_sub(last) >= self.gc_interval_ns => {
                let cutoff = now_ns.saturating_sub(self.gc_interval_ns);
                self.entries.retain(|_, v| v.last_seen_ns >= cutoff);
                self.last_gc_ns = Some(now_ns);
            }
            Some(_) => {}
        }
    }

    /// Update state for one cumulative monotonic `Sum` point and return
    /// `Some((start_time, initial_bits))` when kept, or `None` when the point
    /// seeds a new series or triggers a counter reset.
    #[inline]
    pub fn process_point_baseline(
        &mut self,
        key: (u64, u64),
        ts: i64,
        kind: u8,
        bits: u64,
    ) -> Option<(i64, u64)> {
        // Non-finite floats cannot establish a valid baseline or monotonic
        // comparison; drop them without mutating existing series state.
        if kind == 1 && !f64::from_bits(bits).is_finite() {
            return None;
        }
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_seen_ns = entry.last_seen_ns.max(ts);
            let is_reset = entry.value_kind != kind
                || if kind == 1 {
                    f64::from_bits(bits) < f64::from_bits(entry.last_bits)
                } else {
                    (bits as i64) < (entry.last_bits as i64)
                };
            if is_reset {
                entry.value_kind = kind;
                entry.start_time = ts;
                entry.initial_bits = bits;
                entry.last_bits = bits;
                return None;
            }
            entry.last_bits = bits;
            return Some((entry.start_time, entry.initial_bits));
        }

        if self.entries.len() < self.max_series {
            let _ = self.entries.insert(
                key,
                InitialPoint {
                    start_time: ts,
                    value_kind: kind,
                    initial_bits: bits,
                    last_bits: bits,
                    last_seen_ns: ts,
                },
            );
        }
        None
    }

    /// Evaluate a full projected batch and return adjusted values computed in place.
    pub fn evaluate_batch(
        &mut self,
        series_hash_lo: &[u64],
        series_hash_hi: &[u64],
        time_unix_nano: &[i64],
        value_kind: &[u8],
        value_bits: &[u64],
    ) -> BatchEvaluation {
        self.evaluate_inner(
            series_hash_lo,
            series_hash_hi,
            time_unix_nano,
            value_kind,
            value_bits,
            true,
        )
    }

    /// Evaluate a full projected batch and return raw baseline values so the
    /// host can perform subtraction with native Arrow kernels.
    pub fn evaluate_batch_baselines(
        &mut self,
        series_hash_lo: &[u64],
        series_hash_hi: &[u64],
        time_unix_nano: &[i64],
        value_kind: &[u8],
        value_bits: &[u64],
    ) -> BatchEvaluation {
        self.evaluate_inner(
            series_hash_lo,
            series_hash_hi,
            time_unix_nano,
            value_kind,
            value_bits,
            false,
        )
    }

    fn evaluate_inner(
        &mut self,
        series_hash_lo: &[u64],
        series_hash_hi: &[u64],
        time_unix_nano: &[i64],
        value_kind: &[u8],
        value_bits: &[u64],
        subtract: bool,
    ) -> BatchEvaluation {
        let n = time_unix_nano.len();
        let mut keep = Vec::with_capacity(n);
        let mut start_times = Vec::with_capacity(n);
        let mut out_bits = Vec::with_capacity(n);
        let mut any_dropped = false;

        // Run GC per point rather than against the call's max timestamp so
        // expiration cannot depend on how the host chunks a batch across calls.
        for i in 0..n {
            let ts = time_unix_nano[i];
            self.maybe_gc(ts);
            let key = (series_hash_lo[i], series_hash_hi[i]);
            let kind = value_kind[i];
            let bits = value_bits[i];
            if let Some((start_ts, init_bits)) = self.process_point_baseline(key, ts, kind, bits) {
                keep.push(true);
                start_times.push(start_ts);
                let out = if subtract {
                    if kind == 1 {
                        (f64::from_bits(bits) - f64::from_bits(init_bits)).to_bits()
                    } else {
                        (bits as i64).wrapping_sub(init_bits as i64) as u64
                    }
                } else {
                    init_bits
                };
                out_bits.push(out);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: A cached series transitions from an integer point to double points and later
    /// back to integer points.
    /// Guarantees: Each numeric kind transition reseeds the series instead of reinterpreting
    /// cached raw bits as the new numeric type.
    #[test]
    fn value_kind_transition_reseeds_instead_of_reinterpreting_bits() {
        let mut cache = SumCache::new(PluginConfig::default());
        let key = (1, 2);

        // Seed as int=100 at t=10.
        assert_eq!(cache.process_point_baseline(key, 10, 0, 100), None);
        // Steady int=140 at t=20 subtracts int baseline 100.
        assert_eq!(
            cache.process_point_baseline(key, 20, 0, 140),
            Some((10, 100))
        );

        // Transition to double=150.0 at t=30 must reseed (not reinterpret 100u64 as f64).
        let d150 = 150.0f64.to_bits();
        assert_eq!(cache.process_point_baseline(key, 30, 1, d150), None);
        // Subsequent double=175.5 at t=40 uses double baseline 150.0 with start_time=30.
        let d175 = 175.5f64.to_bits();
        assert_eq!(
            cache.process_point_baseline(key, 40, 1, d175),
            Some((30, d150))
        );

        // Transition back to int=50 at t=50 reseeds again.
        assert_eq!(cache.process_point_baseline(key, 50, 0, 50), None);
        assert_eq!(cache.process_point_baseline(key, 60, 0, 80), Some((50, 50)));
    }

    /// Scenario: With a 1-second GC interval and series A and C seeded at t=0, a follow-up batch
    /// contains A at t=0.9s and B at t=1.5s, followed by C at t=1.6s, evaluated both in one call
    /// and in 1-row chunks.
    /// Guarantees: Both evaluations keep refreshed series A, drop/seed B, and evict stale series C
    /// so C must reseed at t=1.6s.
    #[test]
    fn gc_expiration_is_independent_of_chunk_boundaries() {
        let cfg = || PluginConfig {
            gc_interval_secs: 1,
            max_series: 100,
        };
        let mut single = SumCache::new(cfg());
        let mut chunked = SumCache::new(cfg());

        // Seed series A (1) and stale series C (3) at t=0 with value 100.
        let _ = single.evaluate_batch(&[1, 3], &[0, 0], &[0, 0], &[0, 0], &[100, 100]);
        let _ = chunked.evaluate_batch(&[1, 3], &[0, 0], &[0, 0], &[0, 0], &[100, 100]);

        // Next batch: A at t=0.9s (value 140), B at t=1.5s (value 50).
        let lo = [1u64, 2u64];
        let hi = [0u64, 0u64];
        let ts = [900_000_000i64, 1_500_000_000i64];
        let kinds = [0u8, 0u8];
        let vals = [140u64, 50u64];

        let out_single = single.evaluate_batch(&lo, &hi, &ts, &kinds, &vals);
        let c0 = chunked.evaluate_batch(&lo[0..1], &hi[0..1], &ts[0..1], &kinds[0..1], &vals[0..1]);
        let c1 = chunked.evaluate_batch(&lo[1..2], &hi[1..2], &ts[1..2], &kinds[1..2], &vals[1..2]);

        assert_eq!(out_single.keep, Some(vec![true, false]));
        assert_eq!(out_single.start_times[0], 0);
        assert_eq!(out_single.value_bits[0], 40);
        assert_eq!(c0.keep, None);
        assert_eq!(c0.start_times, vec![0]);
        assert_eq!(c0.value_bits, vec![40]);
        assert_eq!(c1.keep, Some(vec![false]));

        // Stale series C was evicted by GC at t=1.5s (cutoff=0.5s), so arriving at t=1.6s reseeds.
        let ev_single = single.evaluate_batch(&[3], &[0], &[1_600_000_000], &[0], &[200]);
        let ev_chunked = chunked.evaluate_batch(&[3], &[0], &[1_600_000_000], &[0], &[200]);
        assert_eq!(ev_single.keep, Some(vec![false]));
        assert_eq!(ev_chunked.keep, Some(vec![false]));
    }

    /// Scenario: `SumCache` is configured with `u64::MAX` GC interval, or receives negative
    /// timestamps and baseline-mode evaluation.
    /// Guarantees: `gc_interval_secs` clamps to `i64::MAX` without sign wrap, negative timestamps
    /// still trigger stale-series GC, and `evaluate_batch_baselines` returns raw initial values.
    #[test]
    fn gc_handles_max_interval_negative_timestamps_and_baselines() {
        let clamped = SumCache::new(PluginConfig {
            gc_interval_secs: u64::MAX,
            max_series: 10,
        });
        assert_eq!(clamped.gc_interval_ns, i64::MAX);

        let mut neg = SumCache::new(PluginConfig {
            gc_interval_secs: 1,
            max_series: 10,
        });
        let _ = neg.evaluate_batch_baselines(&[1], &[0], &[-5_000_000_000], &[0], &[100]);
        // At -4.5s, series 1 is still alive; baseline mode returns raw baseline 100.
        let kept = neg.evaluate_batch_baselines(&[1], &[0], &[-4_500_000_000], &[0], &[175]);
        assert_eq!(kept.keep, None);
        assert_eq!(kept.start_times, vec![-5_000_000_000]);
        assert_eq!(kept.value_bits, vec![100]);
        // At -3.0s, GC advances (cutoff=-4.0s) and evicts series 1 (last_seen=-4.5s).
        let _ = neg.evaluate_batch_baselines(&[2], &[0], &[-3_000_000_000], &[0], &[50]);
        let evicted = neg.evaluate_batch_baselines(&[1], &[0], &[-2_900_000_000], &[0], &[200]);
        assert_eq!(evicted.keep, Some(vec![false]));
    }

    /// Scenario: A double series receives `NaN` and `+/-Inf` points both before seeding and
    /// after establishing a finite baseline, followed by steady increments and a counter reset.
    /// Guarantees: Non-finite points are dropped without poisoning cached baselines or breaking
    /// subsequent reset detection.
    #[test]
    fn non_finite_double_points_do_not_poison_series_state() {
        let mut cache = SumCache::new(PluginConfig::default());
        let key = (9, 9);

        // Non-finite points before seeding must not create a poisoned entry.
        assert_eq!(
            cache.process_point_baseline(key, 10, 1, f64::NAN.to_bits()),
            None
        );
        assert_eq!(
            cache.process_point_baseline(key, 15, 1, f64::INFINITY.to_bits()),
            None
        );

        // First finite point seeds cleanly.
        let d10 = 10.0f64.to_bits();
        let d50 = 50.0f64.to_bits();
        assert_eq!(cache.process_point_baseline(key, 20, 1, d10), None);
        assert_eq!(
            cache.process_point_baseline(key, 30, 1, d50),
            Some((20, d10))
        );

        // Mid-series NaN and -Inf drop without clobbering last_bits = 50.0.
        assert_eq!(
            cache.process_point_baseline(key, 35, 1, f64::NAN.to_bits()),
            None
        );
        assert_eq!(
            cache.process_point_baseline(key, 36, 1, f64::NEG_INFINITY.to_bits()),
            None
        );

        // A true counter reset to 5.0 < 50.0 is still detected and reseeds cleanly.
        let d5 = 5.0f64.to_bits();
        let d8 = 8.0f64.to_bits();
        assert_eq!(cache.process_point_baseline(key, 40, 1, d5), None);
        assert_eq!(cache.process_point_baseline(key, 50, 1, d8), Some((40, d5)));
    }
}
