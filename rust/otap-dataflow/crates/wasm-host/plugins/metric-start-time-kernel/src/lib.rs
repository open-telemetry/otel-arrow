// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Track A WASM prototype: `metric_start_time` (`subtract_initial_point` for cumulative Sum)
//! using host-side attribute hashing and flat typed column extraction/writeback.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use hashbrown::HashMap;
use serde::Deserialize;
use wasm_guest_sdk::{
    CumulativeSumEdits, InitError, Lifecycle, Output, Pdata, Plugin, apply_cumulative_sum_edits,
    export_plugin, extract_cumulative_sum_points, get_config,
};

const MARK_BIT: u64 = 1 << 63;
const ONE_MS_NS: i64 = 1_000_000;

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

#[derive(Debug, Clone, Copy)]
enum NumberState {
    Int { ref_val: i64, prev_val: i64 },
    Double { ref_val: f64, prev_val: f64 },
}

#[derive(Debug, Clone, Copy)]
struct SeriesEntry {
    marked_start_ns: u64,
    state: NumberState,
}

impl SeriesEntry {
    #[inline]
    fn new(start_ns: i64, state: NumberState) -> Self {
        Self {
            marked_start_ns: (start_ns.max(0) as u64) | MARK_BIT,
            state,
        }
    }

    #[inline]
    fn mark(&mut self) {
        self.marked_start_ns |= MARK_BIT;
    }

    #[inline]
    fn take_mark(&mut self) -> bool {
        let m = (self.marked_start_ns & MARK_BIT) != 0;
        self.marked_start_ns &= !MARK_BIT;
        m
    }

    #[inline]
    fn start_ns(&self) -> i64 {
        (self.marked_start_ns & !MARK_BIT) as i64
    }

    #[inline]
    fn set_start_ns(&mut self, start_ns: i64) {
        self.marked_start_ns = (start_ns.max(0) as u64) | MARK_BIT;
    }
}

struct SumCache {
    series: HashMap<[u64; 2], SeriesEntry>,
    gc_interval: Duration,
    last_gc: Instant,
    max_series: usize,
}

impl SumCache {
    fn new(gc_interval: Duration, max_series: usize) -> Self {
        Self {
            series: HashMap::new(),
            gc_interval,
            last_gc: Instant::now(),
            max_series,
        }
    }

    fn maybe_gc(&mut self, now: Instant) {
        if now.duration_since(self.last_gc) < self.gc_interval {
            return;
        }
        self.last_gc = now;
        self.series.retain(|_, entry| entry.take_mark());
    }

    #[inline]
    fn process_point(
        &mut self,
        key: [u64; 2],
        time_ns: i64,
        kind: u8,
        bits: u64,
    ) -> (u8, i64, u64) {
        if let Some(entry) = self.series.get_mut(&key) {
            entry.mark();
            if kind == 1 {
                let cd = f64::from_bits(bits);
                let (out, reset) = if cd.is_nan() {
                    (cd, false)
                } else if let NumberState::Double { ref_val, prev_val } = &mut entry.state
                    && !prev_val.is_nan()
                    && !ref_val.is_nan()
                    && cd >= *prev_val
                {
                    *prev_val = cd;
                    (cd - *ref_val, false)
                } else {
                    entry.state = NumberState::Double {
                        ref_val: 0.0,
                        prev_val: cd,
                    };
                    (cd, true)
                };
                if reset {
                    entry.set_start_ns(time_ns.saturating_sub(ONE_MS_NS).max(0));
                }
                (1, entry.start_ns(), out.to_bits())
            } else {
                let ci = bits as i64;
                let (out, reset) = if let NumberState::Int { ref_val, prev_val } = &mut entry.state
                    && ci >= *prev_val
                {
                    *prev_val = ci;
                    (ci.wrapping_sub(*ref_val), false)
                } else {
                    entry.state = NumberState::Int {
                        ref_val: 0,
                        prev_val: ci,
                    };
                    (ci, true)
                };
                if reset {
                    entry.set_start_ns(time_ns.saturating_sub(ONE_MS_NS).max(0));
                }
                (1, entry.start_ns(), out as u64)
            }
        } else {
            // Bound guest heap before hitting Wasmtime's linear memory cap.
            if self.series.len() >= self.max_series {
                self.series.retain(|_, e| e.take_mark());
                if self.series.len() >= self.max_series {
                    self.series.clear();
                }
            }
            let state = if kind == 1 {
                let cd = f64::from_bits(bits);
                NumberState::Double {
                    ref_val: cd,
                    prev_val: cd,
                }
            } else {
                let ci = bits as i64;
                NumberState::Int {
                    ref_val: ci,
                    prev_val: ci,
                }
            };
            self.series.insert(key, SeriesEntry::new(time_ns, state));
            (0, 0, 0)
        }
    }
}

static CACHE: Mutex<Option<SumCache>> = Mutex::new(None);

fn with_cache<R>(f: impl FnOnce(&mut SumCache) -> R) -> R {
    let mut guard = CACHE.lock().expect("single-threaded wasm mutex");
    let cache = guard.get_or_insert_with(|| {
        SumCache::new(
            Duration::from_secs(default_gc_interval_secs()),
            default_max_series(),
        )
    });
    f(cache)
}

struct MetricStartTimeKernel;

impl Lifecycle for MetricStartTimeKernel {
    async fn initialize() -> Result<(), InitError> {
        let cfg = get_config::<Option<PluginConfig>>()
            .await
            .map_err(|e| InitError {
                message: e.to_string(),
            })?;
        if let Some(c) = cfg {
            with_cache(|cache| {
                cache.gc_interval = Duration::from_secs(c.gc_interval_secs);
                cache.max_series = c.max_series.max(1);
            });
        }
        Ok(())
    }
}

impl Plugin for MetricStartTimeKernel {
    async fn process(data: Pdata) -> Vec<Output> {
        let view = extract_cumulative_sum_points(&data).await;
        if view.row_indices.is_empty() {
            return vec![Output { port: None, data }];
        }

        let n = view.row_indices.len();
        let mut keep_mask = Vec::with_capacity(n);
        let mut start_time_unix_nano = Vec::with_capacity(n);
        let mut value_bits = Vec::with_capacity(n);

        let now = Instant::now();
        let mut kept_any = false;
        with_cache(|cache| {
            cache.maybe_gc(now);
            for i in 0..n {
                let key = [view.series_hash_lo[i], view.series_hash_hi[i]];
                let (keep, start_ns, out_bits) = cache.process_point(
                    key,
                    view.time_unix_nano[i],
                    view.value_kind[i],
                    view.value_bits[i],
                );
                kept_any |= keep != 0;
                keep_mask.push(keep);
                start_time_unix_nano.push(start_ns);
                value_bits.push(out_bits);
            }
        });

        let edits = CumulativeSumEdits {
            row_indices: view.row_indices,
            keep_mask,
            start_time_unix_nano,
            value_bits,
        };
        let out = apply_cumulative_sum_edits(data, edits).await;
        if !kept_any && wasm_guest_sdk::pdata_num_rows(&out).await == 0 {
            return Vec::new();
        }
        vec![Output {
            port: None,
            data: out,
        }]
    }
}

export_plugin!(MetricStartTimeKernel);
