// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for the RFC #5243 synchronous WASI P2 `PipelineStage`
//! prototype: `metric_start_time` (direct vs native subtraction, chunking,
//! passthrough, mixed batches, counter resets) and `log-redact-p2-udo`
//! (capability gate, Luhn masking, token replacement, UTF-8 boundaries,
//! fail-closed errors).

#![allow(missing_docs, clippy::unwrap_used)]

use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, OnceLock};

use arrow::array::{Array, AsArray, Float64Array, Int64Array, TimestampNanosecondArray};
use datafusion::config::ConfigOptions;
use datafusion::execution::TaskContext;
use datafusion::execution::context::SessionContext;
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata::arrays::StringArrayAccessor;
use otel_arrow_dfe_pdata::otap::filter::IdBitmapPool;
use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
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
use otel_arrow_dfe_pdata::schema::consts;
use otel_arrow_dfe_pdata::testing::round_trip::otlp_to_otap;
use otel_arrow_dfe_query_engine::pipeline::PipelineStage;
use otel_arrow_dfe_query_engine::pipeline::state::ExecutionState;

use otel_arrow_dfe_wasm_host::operator_proto::{
    OperatorGuard, ValueApplyMode, WasmNumberPointConfig, WasmNumberPointStage,
    WasmStringEditConfig, WasmStringEditStage, split_and_apply_conditional,
};

const CUM: AggregationTemporality = AggregationTemporality::Cumulative;

fn guest_target_dir(toolchain: &str, crate_dir: &std::path::Path) -> PathBuf {
    let out = Command::new("rustup")
        .current_dir(crate_dir)
        // Clear host coverage `CARGO_TARGET_DIR` overrides so artifact lookup
        // matches the uninstrumented guest build location.
        .env_remove("CARGO_TARGET_DIR")
        .args([
            "run",
            toolchain,
            "cargo",
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
        ])
        .output()
        .expect("invoke cargo metadata for wasm32-wasip2 guest");
    assert!(
        out.status.success(),
        "cargo metadata failed for {crate_dir:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let meta: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse cargo metadata JSON");
    PathBuf::from(
        meta["target_directory"]
            .as_str()
            .expect("cargo metadata missing target_directory"),
    )
}

fn build_wasip2_guest(env_var: &str, plugin_dir: &str, artifact_name: &str) -> PathBuf {
    if let Ok(p) = std::env::var(env_var) {
        return PathBuf::from(p);
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let crate_dir = manifest_dir.join("plugins").join(plugin_dir);
    let toolchain = std::env::var("WASIP2_TOOLCHAIN").unwrap_or_else(|_| "stable".into());
    let status = Command::new("rustup")
        .current_dir(&crate_dir)
        // Host coverage flags, target-dir overrides, and wrappers must not
        // instrument or relocate the WASM guest build away from CI prebuilds.
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .args([
            "run",
            &toolchain,
            "cargo",
            "build",
            "--locked",
            "--release",
            "--target",
            "wasm32-wasip2",
        ])
        .status()
        .expect("invoke rustup cargo build for wasm32-wasip2");
    assert!(
        status.success(),
        "building {plugin_dir} failed; ensure the `{toolchain}` toolchain and \
         wasm32-wasip2 target are installed \
         (`rustup toolchain install {toolchain} --profile minimal --target wasm32-wasip2`)"
    );
    let wasm = guest_target_dir(&toolchain, &crate_dir)
        .join("wasm32-wasip2")
        .join("release")
        .join(artifact_name);
    assert!(wasm.exists(), "guest wasm not found at {wasm:?}");
    wasm
}

fn metric_wasm() -> &'static PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        build_wasip2_guest(
            "METRIC_START_TIME_P2_WASM",
            "metric-start-time-p2-udo",
            "metric_start_time_p2_udo_guest.wasm",
        )
    })
}

fn redact_wasm() -> &'static PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        build_wasip2_guest(
            "LOG_REDACT_P2_WASM",
            "log-redact-p2-udo",
            "log_redact_p2_udo_guest.wasm",
        )
    })
}

fn kv_str(k: &str, v: &str) -> KeyValue {
    KeyValue::new(k, AnyValue::new_string(v))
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
                        .attributes(vec![kv_str("series", &format!("s{s}"))])
                        .value_int(base + s as i64)
                        .finish()
                })
                .collect();
            Metric::build()
                .name(format!("req_total_{m}"))
                .data_sum(Sum::new(CUM, true, dps))
                .finish()
        })
        .collect();
    let md = MetricsData::new(vec![ResourceMetrics::new(
        Resource::build()
            .attributes(vec![kv_str("service.name", "svc")])
            .finish(),
        vec![ScopeMetrics::new(
            InstrumentationScope::build().name("http").finish(),
            metrics,
        )],
    )]);
    otlp_to_otap(&OtlpProtoMessage::Metrics(md))
}

fn read_int_and_start(records: &OtapArrowRecords) -> (Vec<i64>, Vec<i64>) {
    let dp = records
        .get(ArrowPayloadType::NumberDataPoints)
        .expect("NumberDataPoints");
    let starts = dp
        .column_by_name(consts::START_TIME_UNIX_NANO)
        .expect("start_time")
        .as_any()
        .downcast_ref::<TimestampNanosecondArray>()
        .expect("ts")
        .values()
        .to_vec();
    let ints = dp
        .column_by_name(consts::INT_VALUE)
        .expect("int_value")
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .values()
        .to_vec();
    (starts, ints)
}

/// Scenario: Cumulative monotonic `Sum` batches pass through `WasmNumberPointStage::execute`
/// across seed, steady-state, counter reset, post-reset, and preset-`start_time` passthrough
/// phases for all three `ValueApplyMode` variants.
/// Guarantees: Direct WASM subtraction, native indexed subtraction, and Arrow kernel subtraction
/// produce identical outputs, track filtered row counts, and skip WASM on passthrough batches.
#[test]
fn metric_start_time_direct_and_native_subtract_match_across_modes() {
    let seed = build_sum_batch(2, 5, 100, 1_000, 0);
    let steady = build_sum_batch(2, 5, 200, 1_250, 0);
    let reset = build_sum_batch(2, 5, 300, 50, 0);
    let after_reset = build_sum_batch(2, 5, 400, 120, 0);
    let preset = build_sum_batch(2, 5, 500, 9_999, 77);

    let rt = tokio::runtime::Builder::new_current_thread()
        .build_local(Default::default())
        .expect("rt");
    let session = SessionContext::new();
    let opts = ConfigOptions::default();
    let task_ctx = Arc::new(TaskContext::default());

    for mode in [
        ValueApplyMode::Replace,
        ValueApplyMode::SubtractBaseline,
        ValueApplyMode::SubtractBaselineArrow,
    ] {
        let mut cfg = WasmNumberPointConfig::new(metric_wasm().clone());
        cfg.apply_mode = mode;
        cfg.guard = OperatorGuard::Epoch;
        let mut stage = WasmNumberPointStage::try_new(cfg).expect("stage");
        let mut exec_state = ExecutionState::new();

        // Seed points are all dropped and counted in ExecutionCounters::filtered.
        let out_seed = rt
            .block_on(stage.execute(
                seed.clone(),
                &session,
                &opts,
                Arc::clone(&task_ctx),
                &mut exec_state,
            ))
            .expect("seed");
        assert!(out_seed.get(ArrowPayloadType::NumberDataPoints).is_none());
        assert_eq!(exec_state.counters().filtered, 10);

        // Steady-state subtracts initial 1_000+s from 1_250+s = 250.
        let out_steady = rt
            .block_on(stage.execute(
                steady.clone(),
                &session,
                &opts,
                Arc::clone(&task_ctx),
                &mut exec_state,
            ))
            .expect("steady");
        let (starts, ints) = read_int_and_start(&out_steady);
        assert_eq!(starts, vec![100; 10], "mode={mode:?}");
        assert_eq!(ints, vec![250; 10], "mode={mode:?}");

        // Counter reset drops and re-seeds at 50+s, ts=300.
        let out_reset = rt
            .block_on(stage.execute(
                reset.clone(),
                &session,
                &opts,
                Arc::clone(&task_ctx),
                &mut exec_state,
            ))
            .expect("reset");
        assert!(out_reset.get(ArrowPayloadType::NumberDataPoints).is_none());
        assert_eq!(exec_state.counters().filtered, 20, "mode={mode:?}");

        let out_after = rt
            .block_on(stage.execute(
                after_reset.clone(),
                &session,
                &opts,
                Arc::clone(&task_ctx),
                &mut exec_state,
            ))
            .expect("after_reset");
        let (starts, ints) = read_int_and_start(&out_after);
        assert_eq!(starts, vec![300; 10], "mode={mode:?}");
        assert_eq!(ints, vec![70; 10], "mode={mode:?}");

        // Passthrough with preset start_time must not invoke WASM.
        let calls_before = stage.wasm_calls();
        let out_preset = rt
            .block_on(stage.execute(
                preset.clone(),
                &session,
                &opts,
                Arc::clone(&task_ctx),
                &mut exec_state,
            ))
            .expect("preset");
        assert_eq!(stage.wasm_calls(), calls_before, "passthrough crossed WASM");
        let (starts, ints) = read_int_and_start(&out_preset);
        assert_eq!(starts, vec![77; 10]);
        assert_eq!(ints[0], 9_999);
    }
}

/// Scenario: A mixed double-valued Gauge + cumulative monotonic Sum batch is processed via
/// in-place selection masks (`WasmNumberPointStage`) and via `split_and_apply_conditional`.
/// Guarantees: In-place masks keep the Gauge row before the adjusted Sum row in original order,
/// while conditional split produces the same two adjusted/untouched values.
#[test]
fn metric_start_time_handles_double_values_and_mixed_batch_order() {
    let gauge_dp = NumberDataPoint::build()
        .start_time_unix_nano(0u64)
        .time_unix_nano(100u64)
        .value_double(42.5)
        .finish();
    let sum_dp = |ts: u64, v: f64| {
        NumberDataPoint::build()
            .start_time_unix_nano(0u64)
            .time_unix_nano(ts)
            .value_double(v)
            .finish()
    };
    let make_mixed = |ts: u64, v: f64| {
        // Put Gauge BEFORE Sum to prove in-place mask keeps original row order.
        let md = MetricsData::new(vec![ResourceMetrics::new(
            Resource::default(),
            vec![ScopeMetrics::new(
                InstrumentationScope::default(),
                vec![
                    Metric::build()
                        .name("cpu_util")
                        .data_gauge(Gauge::new(vec![gauge_dp.clone()]))
                        .finish(),
                    Metric::build()
                        .name("bytes_total")
                        .data_sum(Sum::new(CUM, true, vec![sum_dp(ts, v)]))
                        .finish(),
                ],
            )],
        )]);
        otlp_to_otap(&OtlpProtoMessage::Metrics(md))
    };

    let mut cfg = WasmNumberPointConfig::new(metric_wasm().clone());
    cfg.apply_mode = ValueApplyMode::SubtractBaselineArrow;
    let mut stage = WasmNumberPointStage::try_new(cfg).expect("stage");

    let out1 = stage
        .apply_batch_with_masks(make_mixed(100, 10.5), None, None, None)
        .expect("seed");
    let dp1 = out1
        .get(ArrowPayloadType::NumberDataPoints)
        .expect("gauge kept");
    assert_eq!(dp1.num_rows(), 1);
    let dbls1 = dp1
        .column_by_name(consts::DOUBLE_VALUE)
        .unwrap()
        .as_any()
        .downcast_ref::<Float64Array>()
        .unwrap();
    assert!((dbls1.value(0) - 42.5).abs() < f64::EPSILON);

    let starts1 = dp1
        .column_by_name(consts::START_TIME_UNIX_NANO)
        .unwrap()
        .as_any()
        .downcast_ref::<TimestampNanosecondArray>()
        .unwrap();
    assert_eq!(starts1.value(0), 0);

    let out2 = stage
        .apply_batch_with_masks(make_mixed(200, 15.0), None, None, None)
        .expect("steady");
    let dp2 = out2
        .get(ArrowPayloadType::NumberDataPoints)
        .expect("both kept");
    assert_eq!(dp2.num_rows(), 2);
    let dbls2 = dp2
        .column_by_name(consts::DOUBLE_VALUE)
        .unwrap()
        .as_any()
        .downcast_ref::<Float64Array>()
        .unwrap();
    let starts2 = dp2
        .column_by_name(consts::START_TIME_UNIX_NANO)
        .unwrap()
        .as_any()
        .downcast_ref::<TimestampNanosecondArray>()
        .unwrap();
    // Row 0 remains Gauge (42.5, start=0); Row 1 is adjusted Sum (15.0 - 10.5 = 4.5, start=100).
    assert!((dbls2.value(0) - 42.5).abs() < f64::EPSILON);
    assert_eq!(starts2.value(0), 0);
    assert!((dbls2.value(1) - 4.5).abs() < f64::EPSILON);
    assert_eq!(starts2.value(1), 100);

    // Also verify conditional split (including transport-encoded input) produces the same values.
    let mut cfg_split = WasmNumberPointConfig::new(metric_wasm().clone());
    cfg_split.apply_mode = ValueApplyMode::SubtractBaseline;
    let mut split_stage = WasmNumberPointStage::try_new(cfg_split).expect("split stage");
    let mut pool = IdBitmapPool::new();
    let mut encoded_seed = make_mixed(100, 10.5);
    encoded_seed.encode_transport_optimized().expect("encode");
    let out_split_seed = split_and_apply_conditional(&mut split_stage, &encoded_seed, &mut pool)
        .expect("split seed");
    assert_eq!(
        out_split_seed
            .get(ArrowPayloadType::NumberDataPoints)
            .expect("gauge kept on split seed")
            .num_rows(),
        1
    );
    let mut encoded_steady = make_mixed(200, 15.0);
    encoded_steady.encode_transport_optimized().expect("encode");
    let out_split = split_and_apply_conditional(&mut split_stage, &encoded_steady, &mut pool)
        .expect("split steady");
    let dp_s = out_split.get(ArrowPayloadType::NumberDataPoints).unwrap();
    let dbls_s = dp_s
        .column_by_name(consts::DOUBLE_VALUE)
        .unwrap()
        .as_any()
        .downcast_ref::<Float64Array>()
        .unwrap();
    let starts_s = dp_s
        .column_by_name(consts::START_TIME_UNIX_NANO)
        .unwrap()
        .as_any()
        .downcast_ref::<TimestampNanosecondArray>()
        .unwrap();
    let mut pairs: Vec<(f64, i64)> = dbls_s
        .values()
        .iter()
        .copied()
        .zip(starts_s.values().iter().copied())
        .collect();
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    assert!((pairs[0].0 - 4.5).abs() < f64::EPSILON);
    assert_eq!(pairs[0].1, 100);
    assert!((pairs[1].0 - 42.5).abs() < f64::EPSILON);
    assert_eq!(pairs[1].1, 0);
}

/// Scenario: A 1,000-point Sum batch runs under a 16 KiB canonical lift budget both unchunked
/// and chunked into 200-row calls, and a 1-second GC batch runs both unchunked and in 1-row chunks.
/// Guarantees: Unchunked calls fail on the first call with hostcall-fuel exhaustion and poison the
/// stage, 200-row chunking matches single-call results, and GC eviction is chunk-independent.
#[test]
fn metric_start_time_chunking_matches_single_call_under_16k_budget() {
    let seed = build_sum_batch(10, 100, 1_000, 500, 0);
    let steady = build_sum_batch(10, 100, 2_000, 900, 0);

    // 1,000 rows exceed 16 KiB per canonical lift (each output row is >= 17 bytes),
    // so the very first unchunked call must fail with hostcall-fuel exhaustion.
    let mut tight_unchunked = WasmNumberPointConfig::new(metric_wasm().clone());
    tight_unchunked.max_hostcall_bytes = 16 * 1024;
    let mut stage_fail = WasmNumberPointStage::try_new(tight_unchunked).expect("stage");
    let first_err = stage_fail
        .apply_batch_with_masks(seed.clone(), None, None, None)
        .expect_err("expected 1,000 rows to exceed 16 KiB canonical lift budget without chunking")
        .to_string();
    assert!(
        first_err.contains("fuel allocated for hostcalls has been exhausted"),
        "expected canonical-lift hostcall fuel error, got: {first_err}"
    );
    let poisoned_err = stage_fail
        .apply_batch_with_masks(steady.clone(), None, None, None)
        .expect_err("trapped instance must stay poisoned")
        .to_string();
    assert!(
        poisoned_err.contains("poisoned"),
        "expected poisoned instance error after trap, got: {poisoned_err}"
    );

    // Chunking into 200 rows keeps each lift well under 16 KiB and matches single call.
    let mut chunked_cfg = WasmNumberPointConfig::new(metric_wasm().clone());
    chunked_cfg.apply_mode = ValueApplyMode::SubtractBaseline;
    chunked_cfg.max_hostcall_bytes = 16 * 1024;
    chunked_cfg.max_chunk_rows = Some(200);
    let mut stage_chunked = WasmNumberPointStage::try_new(chunked_cfg).expect("chunked");
    let _ = stage_chunked
        .apply_batch_with_masks(seed, None, None, None)
        .expect("chunked seed");
    let out = stage_chunked
        .apply_batch_with_masks(steady, None, None, None)
        .expect("chunked steady");
    assert_eq!(stage_chunked.wasm_calls(), 10);
    let (starts, ints) = read_int_and_start(&out);
    assert_eq!(starts.len(), 1_000);
    assert!(starts.iter().all(|&s| s == 1_000));
    assert!(ints.iter().all(|&v| v == 400));

    // GC boundaries must produce identical results whether evaluated in one call or 1-row chunks:
    // with a 1s interval and series A seeded at t=0, a batch with A at t=0.9s and B at t=1.5s
    // must keep A in both modes.
    let make_gc_batch = |points: &[(&str, u64, i64)]| {
        let dps: Vec<_> = points
            .iter()
            .map(|(series, ts, val)| {
                NumberDataPoint::build()
                    .start_time_unix_nano(0u64)
                    .time_unix_nano(*ts)
                    .attributes(vec![kv_str("series", series)])
                    .value_int(*val)
                    .finish()
            })
            .collect();
        let md = MetricsData::new(vec![ResourceMetrics::new(
            Resource::default(),
            vec![ScopeMetrics::new(
                InstrumentationScope::default(),
                vec![
                    Metric::build()
                        .name("gc_test_total")
                        .data_sum(Sum::new(CUM, true, dps))
                        .finish(),
                ],
            )],
        )]);
        otlp_to_otap(&OtlpProtoMessage::Metrics(md))
    };
    let gc_seed = make_gc_batch(&[("A", 0, 100), ("C", 0, 100)]);
    let gc_next = make_gc_batch(&[("A", 900_000_000, 140), ("B", 1_500_000_000, 50)]);
    let gc_stale = make_gc_batch(&[("C", 1_600_000_000, 200)]);

    let mut gc_single_cfg = WasmNumberPointConfig::new(metric_wasm().clone());
    gc_single_cfg.config_json = r#"{"gc_interval_secs": 1}"#.into();
    let mut gc_single = WasmNumberPointStage::try_new(gc_single_cfg).expect("gc single");
    let _ = gc_single
        .apply_batch_with_masks(gc_seed.clone(), None, None, None)
        .expect("gc single seed");
    let out_single = gc_single
        .apply_batch_with_masks(gc_next.clone(), None, None, None)
        .expect("gc single next");
    let ev_single = gc_single
        .apply_batch_with_masks(gc_stale.clone(), None, None, None)
        .expect("gc single stale");

    let mut gc_chunk1_cfg = WasmNumberPointConfig::new(metric_wasm().clone());
    gc_chunk1_cfg.config_json = r#"{"gc_interval_secs": 1}"#.into();
    gc_chunk1_cfg.max_chunk_rows = Some(1);
    let mut gc_chunk1 = WasmNumberPointStage::try_new(gc_chunk1_cfg).expect("gc chunk1");
    let _ = gc_chunk1
        .apply_batch_with_masks(gc_seed, None, None, None)
        .expect("gc chunk1 seed");
    let out_chunk1 = gc_chunk1
        .apply_batch_with_masks(gc_next, None, None, None)
        .expect("gc chunk1 next");
    let ev_chunk1 = gc_chunk1
        .apply_batch_with_masks(gc_stale, None, None, None)
        .expect("gc chunk1 stale");

    assert_eq!(read_int_and_start(&out_single), (vec![0], vec![40]));
    assert_eq!(read_int_and_start(&out_chunk1), (vec![0], vec![40]));
    // Stale series C was evicted by GC at t=1.5s and must be dropped/reseeded at t=1.6s.
    assert!(ev_single.get(ArrowPayloadType::NumberDataPoints).is_none());
    assert!(ev_chunk1.get(ArrowPayloadType::NumberDataPoints).is_none());
}

fn build_logs_batch(entries: &[(&str, Option<(&str, &str)>)]) -> OtapArrowRecords {
    let records: Vec<_> = entries
        .iter()
        .map(|(body, attr)| {
            let mut b = LogRecord::build().body(AnyValue::new_string(*body));
            if let Some((k, v)) = attr {
                b = b.attributes(vec![kv_str(k, v)]);
            }
            b.finish()
        })
        .collect();
    let ld = LogsData::new(vec![ResourceLogs::new(
        Resource::default(),
        vec![ScopeLogs::new(InstrumentationScope::default(), records)],
    )]);
    otlp_to_otap(&OtlpProtoMessage::Logs(ld))
}

fn read_log_bodies(records: &OtapArrowRecords) -> Vec<String> {
    let root = records.root_record_batch().expect("root logs");
    let body = root.column_by_name(consts::BODY).unwrap().as_struct();
    let acc =
        StringArrayAccessor::try_new(body.column_by_name(consts::ATTRIBUTE_STR).unwrap()).unwrap();
    (0..acc.len())
        .map(|i| acc.str_at(i).unwrap_or_default().to_owned())
        .collect()
}

/// Scenario: `WasmStringEditStage` is initialized with `allow_log_value_access = false` and
/// `true`, then fed clean logs, logs with Luhn-valid/invalid card numbers, UTF-8 prefixes, and
/// `tok_` secrets in bodies/attributes, and finally a fail-closed sentinel batch followed by a valid batch.
/// Guarantees: The node gate rejects disabled initialization, clean batches bypass WASM, matching
/// secrets are redacted atomically without breaking UTF-8, and fail-closed errors drop only the
/// bad batch without poisoning the stage.
#[test]
fn log_redact_operator_enforces_gate_redacts_and_fails_closed() {
    let patterns = vec![
        r"\d{16}".to_string(),
        r"tok_[A-Za-z0-9_]{6,}".to_string(),
        r"FAIL_CLOSED_SENTINEL".to_string(),
    ];

    // Disabled node gate must reject initialization even if plugin config tries to opt in.
    let mut denied_cfg = WasmStringEditConfig::new(redact_wasm().clone(), patterns.clone());
    denied_cfg.config_json = r#"{"allow_log_value_access": true}"#.into();
    let denied_err = WasmStringEditStage::try_new(denied_cfg)
        .err()
        .expect("disabled gate must fail")
        .to_string();
    assert!(
        denied_err.contains("disabled by node configuration"),
        "unexpected gate error: {denied_err}"
    );

    let mut cfg = WasmStringEditConfig::new(redact_wasm().clone(), patterns);
    cfg.allow_log_value_access = true;
    let mut stage = WasmStringEditStage::try_new(cfg).expect("redact stage");

    // Non-matching batch skips WASM completely.
    let clean = build_logs_batch(&[("hello world", Some(("env", "prod")))]);
    let out_clean = stage.apply_batch(clean).expect("clean");
    assert_eq!(stage.wasm_calls(), 0);
    assert_eq!(read_log_bodies(&out_clean), vec!["hello world"]);

    // 4111111111111111 is Luhn-valid; 4111111111111112 is not. Include UTF-8 prefix.
    let batch = build_logs_batch(&[
        (
            "caf\u{00e9} card=4111111111111111 ok",
            Some(("auth", "tok_secret123")),
        ),
        ("id=4111111111111112 unchanged", None),
        ("key=tok_abcdef99 and 4111111111111111", None),
    ]);
    let out = stage.apply_batch(batch).expect("redacted");
    assert_eq!(stage.wasm_calls(), 1);
    assert_eq!(
        read_log_bodies(&out),
        vec![
            "caf\u{00e9} card=************1111 ok",
            "id=4111111111111112 unchanged",
            "key=[REDACTED] and ************1111",
        ]
    );
    let attrs = out.get(ArrowPayloadType::LogAttrs).expect("LogAttrs");
    let attr_str =
        StringArrayAccessor::try_new(attrs.column_by_name(consts::ATTRIBUTE_STR).unwrap()).unwrap();
    assert_eq!(attr_str.str_at(0), Some("[REDACTED]"));

    // Fail-closed sentinel returns Err without echoing raw guest text and leaves instance usable.
    let bad = build_logs_batch(&[("before FAIL_CLOSED_SENTINEL 4111111111111111", None)]);
    let bad_err = stage
        .apply_batch(bad)
        .expect_err("sentinel must fail closed")
        .to_string();
    assert!(
        bad_err.contains("string-edit operator failed: failed"),
        "unexpected sentinel error: {bad_err}"
    );
    assert!(
        !bad_err.contains("sentinel triggered") && !bad_err.contains("4111111111111111"),
        "host error must not echo raw guest error payload: {bad_err}"
    );
    let after = build_logs_batch(&[("ok tok_after999", None)]);
    let out_after = stage.apply_batch(after).expect("recovered after error");
    assert_eq!(read_log_bodies(&out_after), vec!["ok [REDACTED]"]);
}

/// Scenario: A dense all-double cumulative Sum batch runs through `WasmNumberPointStage` with
/// partial drops across all `ValueApplyMode` variants (hitting Arrow `numeric::sub` and filtered
/// Arrow outputs), and both stages run under `OperatorGuard::Fuel`, `PipelineStage::execute`,
/// prefilter false-positives, and invalid config/regex inputs.
/// Guarantees: Dense float Arrow subtraction and partial-drop filtering match direct WASM
/// subtraction, Fuel metering traps and poisons on exhaustion, `WasmStringEditStage::execute`
/// redacts via `PipelineStage`, and invalid configs are rejected cleanly.
#[test]
fn dense_float_arrow_fuel_guard_and_pipeline_stage_paths() {
    let make_dbl_batch = |points: &[(&str, u64, f64)]| {
        let dps: Vec<_> = points
            .iter()
            .map(|(s, ts, v)| {
                NumberDataPoint::build()
                    .start_time_unix_nano(0u64)
                    .time_unix_nano(*ts)
                    .attributes(vec![kv_str("series", s)])
                    .value_double(*v)
                    .finish()
            })
            .collect();
        let md = MetricsData::new(vec![ResourceMetrics::new(
            Resource::default(),
            vec![ScopeMetrics::new(
                InstrumentationScope::default(),
                vec![
                    Metric::build()
                        .name("dbl_total")
                        .data_sum(Sum::new(CUM, true, dps))
                        .finish(),
                ],
            )],
        )]);
        otlp_to_otap(&OtlpProtoMessage::Metrics(md))
    };

    // Dense all-double batch with partial drop (series "a" steady, series "b" newly seeded/dropped).
    let seed = make_dbl_batch(&[("a", 100, 10.5)]);
    let partial = make_dbl_batch(&[("a", 200, 15.25), ("b", 200, 5.0)]);
    let dense_steady = make_dbl_batch(&[("a", 300, 20.5), ("b", 300, 9.5)]);

    for mode in [
        ValueApplyMode::Replace,
        ValueApplyMode::SubtractBaseline,
        ValueApplyMode::SubtractBaselineArrow,
    ] {
        let mut cfg = WasmNumberPointConfig::new(metric_wasm().clone());
        cfg.apply_mode = mode;
        cfg.guard = OperatorGuard::Fuel;
        let mut stage = WasmNumberPointStage::try_new(cfg).expect("fuel stage");
        assert_eq!(
            stage.parent_behavior(),
            otel_arrow_dfe_query_engine::pipeline::ParentBehavior::Preserves
        );
        let _ = stage
            .apply_batch_with_masks(seed.clone(), None, None, None)
            .expect("seed");
        // Partial drop exercises `arrow_dbl_sub` + `keep_filter` in SubtractBaselineArrow mode.
        let out_partial = stage
            .apply_batch_with_masks(partial.clone(), None, None, None)
            .expect("partial");
        let dp_p = out_partial
            .get(ArrowPayloadType::NumberDataPoints)
            .expect("a kept");
        assert_eq!(dp_p.num_rows(), 1, "mode={mode:?}");
        let dbls_p = dp_p
            .column_by_name(consts::DOUBLE_VALUE)
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        assert!(
            (dbls_p.value(0) - 4.75).abs() < f64::EPSILON,
            "mode={mode:?}"
        );

        // Full dense steady batch exercises unfiltered `arrow_dbl_sub`.
        let out_dense = stage
            .apply_batch_with_masks(dense_steady.clone(), None, None, None)
            .expect("dense");
        let dp_d = out_dense
            .get(ArrowPayloadType::NumberDataPoints)
            .expect("both kept");
        let dbls_d = dp_d
            .column_by_name(consts::DOUBLE_VALUE)
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        assert!(
            (dbls_d.value(0) - 10.0).abs() < f64::EPSILON,
            "mode={mode:?}"
        );
        assert!(
            (dbls_d.value(1) - 4.5).abs() < f64::EPSILON,
            "mode={mode:?}"
        );
    }

    // Invalid config JSON rejected at initialize.
    let mut bad_json_cfg = WasmNumberPointConfig::new(metric_wasm().clone());
    bad_json_cfg.config_json = "{not valid json".into();
    assert!(WasmNumberPointStage::try_new(bad_json_cfg).is_err());

    // Low fuel budget traps and poisons WasmNumberPointStage deterministically.
    let mut low_fuel_cfg = WasmNumberPointConfig::new(metric_wasm().clone());
    low_fuel_cfg.guard = OperatorGuard::Fuel;
    low_fuel_cfg.fuel_per_call = 50;
    // Give initialize enough fuel? With 50 fuel, instantiation or initialize traps cleanly.
    assert!(WasmNumberPointStage::try_new(low_fuel_cfg).is_err());

    // Invalid prefilter regex rejected at WasmStringEditStage::try_new.
    let mut bad_re_cfg = WasmStringEditConfig::new(redact_wasm().clone(), vec!["[unclosed".into()]);
    bad_re_cfg.allow_log_value_access = true;
    assert!(WasmStringEditStage::try_new(bad_re_cfg).is_err());

    // WasmStringEditStage::execute via PipelineStage + prefilter false-positive (0 edits).
    let rt = tokio::runtime::Builder::new_current_thread()
        .build_local(Default::default())
        .expect("rt");
    let session = SessionContext::new();
    let opts = ConfigOptions::default();
    let task_ctx = Arc::new(TaskContext::default());
    let mut exec_state = ExecutionState::new();

    let mut red_cfg = WasmStringEditConfig::new(
        redact_wasm().clone(),
        vec![r"\d{16}".into(), r"tok_[A-Za-z0-9_]{6,}".into()],
    );
    red_cfg.allow_log_value_access = true;
    red_cfg.guard = OperatorGuard::Fuel;
    let mut red_stage = WasmStringEditStage::try_new(red_cfg).expect("fuel redact");
    assert_eq!(
        red_stage.parent_behavior(),
        otel_arrow_dfe_query_engine::pipeline::ParentBehavior::Preserves
    );

    // Prefilter matches 16 digits (non-Luhn), crosses WASM, guest returns 0 edits.
    let false_pos = build_logs_batch(&[("order=4111111111111112", None)]);
    let out_fp = rt
        .block_on(red_stage.execute(
            false_pos,
            &session,
            &opts,
            Arc::clone(&task_ctx),
            &mut exec_state,
        ))
        .expect("false positive passes unchanged");
    assert_eq!(red_stage.wasm_calls(), 1);
    assert_eq!(read_log_bodies(&out_fp), vec!["order=4111111111111112"]);

    // Actual redaction through PipelineStage::execute.
    let match_batch = build_logs_batch(&[("token=tok_pipeline1", None)]);
    let out_red = rt
        .block_on(red_stage.execute(
            match_batch,
            &session,
            &opts,
            Arc::clone(&task_ctx),
            &mut exec_state,
        ))
        .expect("execute redacts");
    assert_eq!(read_log_bodies(&out_red), vec!["token=[REDACTED]"]);
}
