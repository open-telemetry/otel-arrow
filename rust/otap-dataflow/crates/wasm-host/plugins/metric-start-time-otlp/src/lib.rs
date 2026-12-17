// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Track B WASM prototype: `metric_start_time` (`subtract_initial_point` for cumulative Sum)
//! using OTLP protobuf copy-in (`otlp-processor` world).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use hashbrown::HashMap;
use prost::Message;
use serde::Deserialize;
use wasm_guest_sdk::export_otlp_plugin;
use wasm_guest_sdk::otlp::{
    InitError, OtlpLifecycle, OtlpOutput, OtlpPlugin, SignalType, get_config,
};
use xxhash_rust::xxh3::xxh3_128;

const MARK_BIT: u64 = 1 << 63;
const ONE_MS_NS: u64 = 1_000_000;
const TEMPORALITY_CUMULATIVE: i32 = 2;

// Minimal prost definitions matching opentelemetry/proto/metrics/v1/metrics.proto wire tags.
#[derive(Clone, PartialEq, Message)]
struct ExportMetricsServiceRequest {
    #[prost(message, repeated, tag = "1")]
    resource_metrics: Vec<ResourceMetrics>,
}

#[derive(Clone, PartialEq, Message)]
struct ResourceMetrics {
    #[prost(message, optional, tag = "1")]
    resource: Option<Resource>,
    #[prost(message, repeated, tag = "2")]
    scope_metrics: Vec<ScopeMetrics>,
    #[prost(string, tag = "3")]
    schema_url: String,
}

#[derive(Clone, PartialEq, Message)]
struct Resource {
    #[prost(message, repeated, tag = "1")]
    attributes: Vec<KeyValue>,
    #[prost(uint32, tag = "2")]
    dropped_attributes_count: u32,
}

#[derive(Clone, PartialEq, Message)]
struct ScopeMetrics {
    #[prost(message, optional, tag = "1")]
    scope: Option<InstrumentationScope>,
    #[prost(message, repeated, tag = "2")]
    metrics: Vec<Metric>,
    #[prost(string, tag = "3")]
    schema_url: String,
}

#[derive(Clone, PartialEq, Message)]
struct InstrumentationScope {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(string, tag = "2")]
    version: String,
    #[prost(message, repeated, tag = "3")]
    attributes: Vec<KeyValue>,
    #[prost(uint32, tag = "4")]
    dropped_attributes_count: u32,
}

#[derive(Clone, PartialEq, Message)]
struct Metric {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(string, tag = "2")]
    description: String,
    #[prost(string, tag = "3")]
    unit: String,
    #[prost(oneof = "MetricData", tags = "5, 7, 9, 10, 11")]
    data: Option<MetricData>,
    #[prost(message, repeated, tag = "12")]
    metadata: Vec<KeyValue>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum MetricData {
    #[prost(message, tag = "5")]
    Gauge(Gauge),
    #[prost(message, tag = "7")]
    Sum(Sum),
    #[prost(bytes, tag = "9")]
    HistogramRaw(Vec<u8>),
    #[prost(bytes, tag = "10")]
    ExpHistogramRaw(Vec<u8>),
    #[prost(bytes, tag = "11")]
    SummaryRaw(Vec<u8>),
}

#[derive(Clone, PartialEq, Message)]
struct Gauge {
    #[prost(message, repeated, tag = "1")]
    data_points: Vec<NumberDataPoint>,
}

#[derive(Clone, PartialEq, Message)]
struct Sum {
    #[prost(message, repeated, tag = "1")]
    data_points: Vec<NumberDataPoint>,
    #[prost(int32, tag = "2")]
    aggregation_temporality: i32,
    #[prost(bool, tag = "3")]
    is_monotonic: bool,
}

#[derive(Clone, PartialEq, Message)]
struct NumberDataPoint {
    #[prost(message, repeated, tag = "7")]
    attributes: Vec<KeyValue>,
    #[prost(fixed64, tag = "2")]
    start_time_unix_nano: u64,
    #[prost(fixed64, tag = "3")]
    time_unix_nano: u64,
    #[prost(oneof = "NumberValue", tags = "4, 6")]
    value: Option<NumberValue>,
    #[prost(bytes, repeated, tag = "5")]
    exemplars_raw: Vec<Vec<u8>>,
    #[prost(uint32, tag = "8")]
    flags: u32,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum NumberValue {
    #[prost(double, tag = "4")]
    AsDouble(f64),
    #[prost(sfixed64, tag = "6")]
    AsInt(i64),
}

#[derive(Clone, PartialEq, Message)]
struct KeyValue {
    #[prost(string, tag = "1")]
    key: String,
    #[prost(message, optional, tag = "2")]
    value: Option<AnyValue>,
}

#[derive(Clone, PartialEq, Message)]
struct AnyValue {
    #[prost(oneof = "AnyValueKind", tags = "1, 2, 3, 4, 5, 6, 7")]
    value: Option<AnyValueKind>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum AnyValueKind {
    #[prost(string, tag = "1")]
    StringValue(String),
    #[prost(bool, tag = "2")]
    BoolValue(bool),
    #[prost(int64, tag = "3")]
    IntValue(i64),
    #[prost(double, tag = "4")]
    DoubleValue(f64),
    #[prost(bytes, tag = "5")]
    ArrayValueRaw(Vec<u8>),
    #[prost(bytes, tag = "6")]
    KvlistValueRaw(Vec<u8>),
    #[prost(bytes, tag = "7")]
    BytesValue(Vec<u8>),
}

#[inline]
fn hash_kv_slice(attrs: &[KeyValue]) -> [u64; 2] {
    let mut acc = [0u64; 2];
    for kv in attrs {
        let kh = xxh3_128(kv.key.as_bytes());
        let (tag, vh): (u8, u128) = match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
            None => (0, 0),
            Some(AnyValueKind::StringValue(s)) => (1, xxh3_128(s.as_bytes())),
            Some(AnyValueKind::BoolValue(b)) => (2, u128::from(*b)),
            Some(AnyValueKind::IntValue(i)) => (3, *i as u64 as u128),
            Some(AnyValueKind::DoubleValue(d)) => (4, d.to_bits() as u128),
            Some(AnyValueKind::ArrayValueRaw(b)) => (5, xxh3_128(b)),
            Some(AnyValueKind::KvlistValueRaw(b)) => (6, xxh3_128(b)),
            Some(AnyValueKind::BytesValue(b)) => (7, xxh3_128(b)),
        };
        let mut buf = [0u8; 33];
        buf[0] = tag;
        buf[1..17].copy_from_slice(&kh.to_le_bytes());
        buf[17..33].copy_from_slice(&vh.to_le_bytes());
        let h = xxh3_128(&buf);
        acc[0] = acc[0].wrapping_add(h as u64);
        acc[1] = acc[1].wrapping_add((h >> 64) as u64);
    }
    acc
}

#[inline]
fn mix_series_hash(res: [u64; 2], name_hash: u128, dp: [u64; 2]) -> [u64; 2] {
    let mut buf = [0u8; 48];
    buf[0..8].copy_from_slice(&res[0].to_le_bytes());
    buf[8..16].copy_from_slice(&res[1].to_le_bytes());
    buf[16..32].copy_from_slice(&name_hash.to_le_bytes());
    buf[32..40].copy_from_slice(&dp[0].to_le_bytes());
    buf[40..48].copy_from_slice(&dp[1].to_le_bytes());
    let h = xxh3_128(&buf);
    [h as u64, (h >> 64) as u64]
}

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
    fn new(start_ns: u64, state: NumberState) -> Self {
        Self {
            marked_start_ns: (start_ns & !MARK_BIT) | MARK_BIT,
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
    fn start_ns(&self) -> u64 {
        self.marked_start_ns & !MARK_BIT
    }

    #[inline]
    fn set_start_ns(&mut self, start_ns: u64) {
        self.marked_start_ns = (start_ns & !MARK_BIT) | MARK_BIT;
    }
}

struct SumCache {
    series: HashMap<[u64; 2], SeriesEntry>,
    gc_interval: Duration,
    last_gc: Instant,
    max_series: usize,
    encode_buf: Vec<u8>,
}

impl SumCache {
    fn new(gc_interval: Duration, max_series: usize) -> Self {
        Self {
            series: HashMap::new(),
            gc_interval,
            last_gc: Instant::now(),
            max_series,
            encode_buf: Vec::with_capacity(64 * 1024),
        }
    }

    fn maybe_gc(&mut self, now: Instant) {
        if now.duration_since(self.last_gc) < self.gc_interval {
            return;
        }
        self.last_gc = now;
        self.series.retain(|_, e| e.take_mark());
    }

    fn adjust_dp(&mut self, key: [u64; 2], dp: &mut NumberDataPoint) -> bool {
        if dp.start_time_unix_nano != 0 && dp.start_time_unix_nano != dp.time_unix_nano {
            return true;
        }
        let val = dp.value.clone().unwrap_or(NumberValue::AsInt(0));
        if let Some(entry) = self.series.get_mut(&key) {
            entry.mark();
            let reset = match val {
                NumberValue::AsDouble(cd) => {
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
                    dp.value = Some(NumberValue::AsDouble(out));
                    reset
                }
                NumberValue::AsInt(ci) => {
                    let (out, reset) = if let NumberState::Int { ref_val, prev_val } =
                        &mut entry.state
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
                    dp.value = Some(NumberValue::AsInt(out));
                    reset
                }
            };
            if reset {
                entry.set_start_ns(dp.time_unix_nano.saturating_sub(ONE_MS_NS));
            }
            dp.start_time_unix_nano = entry.start_ns();
            true
        } else {
            if self.series.len() >= self.max_series {
                self.series.retain(|_, e| e.take_mark());
                if self.series.len() >= self.max_series {
                    self.series.clear();
                }
            }
            let state = match val {
                NumberValue::AsDouble(cd) => NumberState::Double {
                    ref_val: cd,
                    prev_val: cd,
                },
                NumberValue::AsInt(ci) => NumberState::Int {
                    ref_val: ci,
                    prev_val: ci,
                },
            };
            self.series
                .insert(key, SeriesEntry::new(dp.time_unix_nano, state));
            false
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

struct MetricStartTimeOtlp;

impl OtlpLifecycle for MetricStartTimeOtlp {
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

impl OtlpPlugin for MetricStartTimeOtlp {
    async fn process_otlp(signal: SignalType, payload: Vec<u8>) -> Vec<OtlpOutput> {
        if signal != SignalType::Metrics || payload.is_empty() {
            return vec![OtlpOutput {
                port: None,
                payload,
            }];
        }
        let Ok(mut req) = ExportMetricsServiceRequest::decode(payload.as_slice()) else {
            return vec![OtlpOutput {
                port: None,
                payload,
            }];
        };

        let now = Instant::now();
        let mut any_modified = false;
        with_cache(|cache| {
            cache.maybe_gc(now);
            for rm in &mut req.resource_metrics {
                let res_hash = rm
                    .resource
                    .as_ref()
                    .map_or([0, 0], |r| hash_kv_slice(&r.attributes));
                for sm in &mut rm.scope_metrics {
                    sm.metrics.retain_mut(|m| {
                        let Some(MetricData::Sum(sum)) = &mut m.data else {
                            return true;
                        };
                        if sum.aggregation_temporality != TEMPORALITY_CUMULATIVE
                            || !sum.is_monotonic
                        {
                            return true;
                        }
                        if sum.data_points.iter().all(|dp| {
                            dp.start_time_unix_nano != 0
                                && dp.start_time_unix_nano != dp.time_unix_nano
                        }) {
                            return true;
                        }
                        any_modified = true;
                        let name_hash = xxh3_128(m.name.as_bytes());
                        sum.data_points.retain_mut(|dp| {
                            let dp_hash = hash_kv_slice(&dp.attributes);
                            let key = mix_series_hash(res_hash, name_hash, dp_hash);
                            cache.adjust_dp(key, dp)
                        });
                        !sum.data_points.is_empty()
                    });
                }
                rm.scope_metrics.retain(|sm| !sm.metrics.is_empty());
            }
            req.resource_metrics
                .retain(|rm| !rm.scope_metrics.is_empty());
        });

        if !any_modified {
            return vec![OtlpOutput {
                port: None,
                payload,
            }];
        }
        if req.resource_metrics.is_empty() {
            return Vec::new();
        }
        let encoded = with_cache(|cache| {
            cache.encode_buf.clear();
            let _ = req.encode(&mut cache.encode_buf);
            cache.encode_buf.clone()
        });
        vec![OtlpOutput {
            port: None,
            payload: encoded,
        }]
    }
}

export_otlp_plugin!(MetricStartTimeOtlp);
