// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! RFC #5243 prototype benchmarks comparing:
//! 1. `metric_start_time` WASM subtraction (`wasm_sub`) vs native indexed loop
//!    (`native_sub`) vs native Arrow kernel (`native_sub_arrow`).
//! 2. Single-call (`16 MiB` lift budget) vs chunked (`16 KiB` lift budget, 200 rows).
//! 3. In-place selection mask (`in_place_mask`) vs conditional split + concat
//!    (`conditional_split`) on a 50/50 mixed Sum/Gauge batch (1,000 dp).
//! 4. Log string redaction (`passthrough_0pct`, `match_10pct`, `match_100pct`).
//!
//! Recommended CLI invocation (from `rust/otap-dataflow`):
//! ```sh
//! export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
//! rustup run stable cargo build --release --target wasm32-wasip2 \
//!   --manifest-path crates/wasm-host/plugins/metric-start-time-p2-udo/Cargo.toml
//! rustup run stable cargo build --release --target wasm32-wasip2 \
//!   --manifest-path crates/wasm-host/plugins/log-redact-p2-udo/Cargo.toml
//! : > "${bench:-proto_bench}.txt"
//! for i in $(seq 1 6); do
//!   cargo bench -p otel-arrow-dfe-wasm-host --features wasm \
//!     --bench operator_proto_bench -- --warm-up-time 1 --measurement-time 2 \
//!     --sample-size 30
//!   benchfmt criterion "$CARGO_TARGET_DIR/criterion" \
//!     --pkg otel_arrow_dfe::wasm_p2_proto --cpu 2 >> "${bench:-proto_bench}.txt"
//! done
//! ```

#![allow(missing_docs, clippy::unwrap_used)]

use std::hint::black_box;
use std::path::PathBuf;
use std::time::Instant;

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata::otap::filter::IdBitmapPool;
use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{
    AnyValue, InstrumentationScope, KeyValue,
};
use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::{
    LogRecord, LogsData, ResourceLogs, ScopeLogs,
};
use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
    AggregationTemporality, Gauge, Metric, MetricsData, NumberDataPoint, ResourceMetrics,
    ScopeMetrics, Sum,
};
use otel_arrow_dfe_pdata::proto::opentelemetry::resource::v1::Resource;
use otel_arrow_dfe_pdata::testing::round_trip::otlp_to_otap;

use otel_arrow_dfe_wasm_host::operator_proto::{
    OperatorGuard, ValueApplyMode, WasmNumberPointConfig, WasmNumberPointStage,
    WasmStringEditConfig, WasmStringEditStage, split_and_apply_conditional,
};

const CUM: AggregationTemporality = AggregationTemporality::Cumulative;

criterion_group!(benches, bench_operators);
criterion_main!(benches);

fn kv_str(k: &str, v: &str) -> KeyValue {
    KeyValue::new(k, AnyValue::new_string(v))
}

fn dp_attrs(series_idx: usize) -> Vec<KeyValue> {
    const METHODS: [&str; 4] = ["GET", "POST", "PUT", "DELETE"];
    vec![
        kv_str("http.method", METHODS[series_idx % METHODS.len()]),
        KeyValue::new(
            "http.status_code",
            AnyValue::new_int(200 + (series_idx % 5) as i64),
        ),
        kv_str("endpoint", &format!("/api/v1/item/{series_idx}")),
    ]
}

fn build_sum_batch(
    n_metrics: usize,
    n_series: usize,
    ts: u64,
    base: i64,
    start: u64,
) -> OtapArrowRecords {
    let metrics: Vec<_> = (0..n_metrics)
        .map(|m| {
            let dps: Vec<_> = (0..n_series)
                .map(|s| {
                    NumberDataPoint::build()
                        .start_time_unix_nano(start)
                        .time_unix_nano(ts)
                        .attributes(dp_attrs(s))
                        .value_int(base + s as i64)
                        .finish()
                })
                .collect();
            Metric::build()
                .name(format!("http_requests_total_{m}"))
                .data_sum(Sum::new(CUM, true, dps))
                .finish()
        })
        .collect();
    let md = MetricsData::new(vec![ResourceMetrics::new(
        Resource::build()
            .attributes(vec![
                kv_str("service.name", "frontend"),
                kv_str("host.name", "node-01"),
            ])
            .finish(),
        vec![ScopeMetrics::new(
            InstrumentationScope::build().name("http").finish(),
            metrics,
        )],
    )]);
    otlp_to_otap(&OtlpProtoMessage::Metrics(md))
}

fn build_mixed_batch(n_each: usize, n_series: usize, ts: u64, base: i64) -> OtapArrowRecords {
    let mut metrics = Vec::with_capacity(n_each * 2);
    for m in 0..n_each {
        let g_dps: Vec<_> = (0..n_series)
            .map(|s| {
                NumberDataPoint::build()
                    .time_unix_nano(ts)
                    .attributes(dp_attrs(s))
                    .value_int(100 + s as i64)
                    .finish()
            })
            .collect();
        metrics.push(
            Metric::build()
                .name(format!("inflight_gauge_{m}"))
                .data_gauge(Gauge::new(g_dps))
                .finish(),
        );
        let s_dps: Vec<_> = (0..n_series)
            .map(|s| {
                NumberDataPoint::build()
                    .start_time_unix_nano(0u64)
                    .time_unix_nano(ts)
                    .attributes(dp_attrs(s))
                    .value_int(base + s as i64)
                    .finish()
            })
            .collect();
        metrics.push(
            Metric::build()
                .name(format!("http_requests_total_{m}"))
                .data_sum(Sum::new(CUM, true, s_dps))
                .finish(),
        );
    }
    let md = MetricsData::new(vec![ResourceMetrics::new(
        Resource::build()
            .attributes(vec![kv_str("service.name", "frontend")])
            .finish(),
        vec![ScopeMetrics::new(
            InstrumentationScope::build().name("http").finish(),
            metrics,
        )],
    )]);
    otlp_to_otap(&OtlpProtoMessage::Metrics(md))
}

fn build_logs_batch(count: usize, match_every: Option<usize>) -> OtapArrowRecords {
    let records: Vec<_> = (0..count)
        .map(|i| {
            let matches = match_every.is_some_and(|step| i % step == 0);
            let body = if matches {
                format!("request {i} card=4111111111111111 token=tok_secret{i:06} done")
            } else {
                format!("request {i} status=200 latency_ms=12 path=/api/v1/health")
            };
            LogRecord::build()
                .body(AnyValue::new_string(body))
                .attributes(vec![kv_str("service.name", "frontend")])
                .finish()
        })
        .collect();
    let ld = LogsData::new(vec![ResourceLogs::new(
        Resource::default(),
        vec![ScopeLogs::new(InstrumentationScope::default(), records)],
    )]);
    otlp_to_otap(&OtlpProtoMessage::Logs(ld))
}

fn artifact(env_var: &str, plugin_dir: &str, file: &str) -> PathBuf {
    if let Ok(p) = std::env::var(env_var) {
        return PathBuf::from(p);
    }
    let rel = PathBuf::from("wasm32-wasip2").join("release").join(file);
    if let Ok(target) = std::env::var("CARGO_TARGET_DIR") {
        let p = PathBuf::from(target).join(&rel);
        if p.exists() {
            return p;
        }
    }
    let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("plugins")
        .join(plugin_dir);
    let local = crate_dir.join("target").join(&rel);
    if local.exists() {
        return local;
    }
    if let Ok(out) = std::process::Command::new("cargo")
        .current_dir(&crate_dir)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .output()
        && out.status.success()
        && let Ok(meta) = serde_json::from_slice::<serde_json::Value>(&out.stdout)
        && let Some(dir) = meta["target_directory"].as_str()
    {
        return PathBuf::from(dir).join(&rel);
    }
    local
}

fn log_meta(name: &str, path: &PathBuf) {
    let bytes = std::fs::metadata(path)
        .unwrap_or_else(|e| panic!("missing {path:?}: {e}"))
        .len();
    #[allow(clippy::print_stderr)]
    {
        eprintln!("[WASM_META] guest={name} wasm_bytes={bytes}");
    }
}

fn bench_operators(c: &mut Criterion) {
    let metric_path = artifact(
        "METRIC_START_TIME_P2_WASM",
        "metric-start-time-p2-udo",
        "metric_start_time_p2_udo_guest.wasm",
    );
    let redact_path = artifact(
        "LOG_REDACT_P2_WASM",
        "log-redact-p2-udo",
        "log_redact_p2_udo_guest.wasm",
    );
    log_meta("metric_start_time_p2", &metric_path);
    log_meta("log_redact_p2", &redact_path);

    let seed = build_sum_batch(10, 100, 10_000_000_000, 1_000, 0);
    let steady = build_sum_batch(10, 100, 20_000_000_000, 2_000, 0);
    let preset = build_sum_batch(10, 100, 20_000_000_000, 2_000, 5_000_000_000);

    let mut group = c.benchmark_group("MetricStartTime");
    let _ = group.throughput(Throughput::Elements(1_000));

    // Scope each stage to its own benchmark so its `EpochTickerGuard` thread is
    // joined before the next measurement starts.
    {
        let t0 = Instant::now();
        let mut cfg_wasm = WasmNumberPointConfig::new(metric_path.clone());
        cfg_wasm.apply_mode = ValueApplyMode::Replace;
        let mut stage_wasm = WasmNumberPointStage::try_new(cfg_wasm).expect("wasm_sub");
        #[allow(clippy::print_stderr)]
        {
            eprintln!(
                "[WASM_META] guest=metric_start_time_p2 guard=epoch startup_ms={:.2}",
                t0.elapsed().as_secs_f64() * 1000.0
            );
        }
        let _ = stage_wasm
            .apply_batch_with_masks(seed.clone(), None, None, None)
            .unwrap();
        let _ = group.bench_function("case=steady_1000dp_wasm_sub", |b| {
            b.iter_batched(
                || steady.clone(),
                |batch| {
                    black_box(
                        stage_wasm
                            .apply_batch_with_masks(batch, None, None, None)
                            .unwrap(),
                    )
                },
                BatchSize::SmallInput,
            )
        });
        let _ = group.bench_function("case=passthrough_1000dp", |b| {
            b.iter_batched(
                || preset.clone(),
                |batch| {
                    black_box(
                        stage_wasm
                            .apply_batch_with_masks(batch, None, None, None)
                            .unwrap(),
                    )
                },
                BatchSize::SmallInput,
            )
        });
    }

    {
        let t_fuel = Instant::now();
        let mut cfg_fuel = WasmNumberPointConfig::new(metric_path.clone());
        cfg_fuel.apply_mode = ValueApplyMode::Replace;
        cfg_fuel.guard = OperatorGuard::Fuel;
        let mut stage_fuel = WasmNumberPointStage::try_new(cfg_fuel).expect("fuel");
        #[allow(clippy::print_stderr)]
        {
            eprintln!(
                "[WASM_META] guest=metric_start_time_p2 guard=fuel startup_ms={:.2}",
                t_fuel.elapsed().as_secs_f64() * 1000.0
            );
        }
        let _ = stage_fuel
            .apply_batch_with_masks(seed.clone(), None, None, None)
            .unwrap();
        let _ = group.bench_function("case=steady_1000dp_wasm_sub_fuel", |b| {
            b.iter_batched(
                || steady.clone(),
                |batch| {
                    black_box(
                        stage_fuel
                            .apply_batch_with_masks(batch, None, None, None)
                            .unwrap(),
                    )
                },
                BatchSize::SmallInput,
            )
        });
    }

    {
        let mut cfg_native = WasmNumberPointConfig::new(metric_path.clone());
        cfg_native.apply_mode = ValueApplyMode::SubtractBaseline;
        let mut stage_native = WasmNumberPointStage::try_new(cfg_native).expect("native_sub");
        let _ = stage_native
            .apply_batch_with_masks(seed.clone(), None, None, None)
            .unwrap();
        let _ = group.bench_function("case=steady_1000dp_native_sub", |b| {
            b.iter_batched(
                || steady.clone(),
                |batch| {
                    black_box(
                        stage_native
                            .apply_batch_with_masks(batch, None, None, None)
                            .unwrap(),
                    )
                },
                BatchSize::SmallInput,
            )
        });
    }

    {
        let mut cfg_arrow = WasmNumberPointConfig::new(metric_path.clone());
        cfg_arrow.apply_mode = ValueApplyMode::SubtractBaselineArrow;
        let mut stage_arrow = WasmNumberPointStage::try_new(cfg_arrow).expect("native_sub_arrow");
        let _ = stage_arrow
            .apply_batch_with_masks(seed.clone(), None, None, None)
            .unwrap();
        let _ = group.bench_function("case=steady_1000dp_native_sub_arrow", |b| {
            b.iter_batched(
                || steady.clone(),
                |batch| {
                    black_box(
                        stage_arrow
                            .apply_batch_with_masks(batch, None, None, None)
                            .unwrap(),
                    )
                },
                BatchSize::SmallInput,
            )
        });
    }

    {
        let mut cfg_chunk = WasmNumberPointConfig::new(metric_path.clone());
        cfg_chunk.apply_mode = ValueApplyMode::SubtractBaseline;
        cfg_chunk.max_hostcall_bytes = 16 * 1024;
        cfg_chunk.max_chunk_rows = Some(200);
        let mut stage_chunk = WasmNumberPointStage::try_new(cfg_chunk).expect("chunked");
        let _ = stage_chunk
            .apply_batch_with_masks(seed, None, None, None)
            .unwrap();
        let _ = group.bench_function("case=steady_1000dp_native_sub_chunk200", |b| {
            b.iter_batched(
                || steady.clone(),
                |batch| {
                    black_box(
                        stage_chunk
                            .apply_batch_with_masks(batch, None, None, None)
                            .unwrap(),
                    )
                },
                BatchSize::SmallInput,
            )
        });
    }

    // Mixed 50/50 batch: 5 Gauge + 5 Sum metrics, 100 dp each = 1,000 dp.
    // Both paths exclude input cloning from timing via `iter_batched`.
    {
        let mixed_seed = build_mixed_batch(5, 100, 10_000_000_000, 1_000);
        let mixed_steady = build_mixed_batch(5, 100, 20_000_000_000, 2_000);
        let mut cfg_mix = WasmNumberPointConfig::new(metric_path);
        cfg_mix.apply_mode = ValueApplyMode::SubtractBaseline;
        let mut stage_mix = WasmNumberPointStage::try_new(cfg_mix).expect("mix");
        let _ = stage_mix
            .apply_batch_with_masks(mixed_seed, None, None, None)
            .unwrap();
        let mut pool = IdBitmapPool::new();

        let _ = group.bench_function("case=mixed_1000dp_in_place_mask", |b| {
            b.iter_batched(
                || mixed_steady.clone(),
                |batch| {
                    black_box(
                        stage_mix
                            .apply_batch_with_masks(batch, None, None, None)
                            .unwrap(),
                    )
                },
                BatchSize::SmallInput,
            )
        });
        let _ = group.bench_function("case=mixed_1000dp_conditional_split", |b| {
            b.iter_batched(
                || &mixed_steady,
                |batch| {
                    black_box(
                        split_and_apply_conditional(&mut stage_mix, batch, &mut pool).unwrap(),
                    )
                },
                BatchSize::SmallInput,
            )
        });
    }
    group.finish();

    // Log redaction benchmark.
    let t_red = Instant::now();
    let mut red_cfg = WasmStringEditConfig::new(
        redact_path,
        vec![r"\d{16}".into(), r"tok_[A-Za-z0-9_]{6,}".into()],
    );
    red_cfg.allow_log_value_access = true;
    let mut stage_red = WasmStringEditStage::try_new(red_cfg).expect("redact");
    #[allow(clippy::print_stderr)]
    {
        eprintln!(
            "[WASM_META] guest=log_redact_p2 guard=epoch startup_ms={:.2}",
            t_red.elapsed().as_secs_f64() * 1000.0
        );
    }

    let logs_0 = build_logs_batch(1_000, None);
    let logs_10 = build_logs_batch(1_000, Some(10));
    let logs_100 = build_logs_batch(1_000, Some(1));

    let mut lgroup = c.benchmark_group("LogRedact");
    let _ = lgroup.throughput(Throughput::Elements(1_000));
    let _ = lgroup.bench_function("case=1000logs_passthrough_0pct", |b| {
        b.iter_batched(
            || logs_0.clone(),
            |batch| black_box(stage_red.apply_batch(batch).unwrap()),
            BatchSize::SmallInput,
        )
    });
    let _ = lgroup.bench_function("case=1000logs_match_10pct", |b| {
        b.iter_batched(
            || logs_10.clone(),
            |batch| black_box(stage_red.apply_batch(batch).unwrap()),
            BatchSize::SmallInput,
        )
    });
    let _ = lgroup.bench_function("case=1000logs_match_100pct", |b| {
        b.iter_batched(
            || logs_100.clone(),
            |batch| black_box(stage_red.apply_batch(batch).unwrap()),
            BatchSize::SmallInput,
        )
    });
    lgroup.finish();
}
