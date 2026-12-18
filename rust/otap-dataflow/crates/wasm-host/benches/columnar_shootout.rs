// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Track C shootout benchmark: composable OTel-semantic columnar ABI
//! (`read-number-points` + `mutate-number-points` + `register-number-point-interest`)
//! with both `ExecutionGuard::Fuel` and `ExecutionGuard::Epoch`, compared against
//! native `#4690` and Track A (`#5171`).
//!
//! Recommended CLI invocation (produces Go `benchstat`-compatible output via `benchfmt`):
//! ```sh
//! WASM_GUARD=epoch cargo +1.100.1 bench -p otel-arrow-dfe-wasm-host --features wasm \
//!   --bench columnar_shootout
//! benchfmt criterion /tmp/cargo_targets/open-telemetry_otel-arrow/criterion \
//!   --pkg otel_arrow_dfe::metric_start_time --cpu 2 | tee track_c_epoch.txt
//! ```

#![allow(missing_docs)]

use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use otel_arrow_dfe_channel::mpsc;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_engine::Interests;
use otel_arrow_dfe_engine::context::ControllerContext;
use otel_arrow_dfe_engine::control::{RuntimeCtrlMsgReceiver, runtime_ctrl_msg_channel};
use otel_arrow_dfe_engine::local::processor as local;
use otel_arrow_dfe_engine::message::{Message, Receiver, Sender};
use otel_arrow_dfe_engine::node::{NodeWithPDataReceiver, NodeWithPDataSender};
use otel_arrow_dfe_engine::processor::{ProcessorWrapper, ProcessorWrapperRuntime};
use otel_arrow_dfe_engine::testing::node::test_node;
use otel_arrow_dfe_otap::pdata::OtapPdata;
use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{
    AnyValue, InstrumentationScope, KeyValue,
};
use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
    AggregationTemporality, Metric, MetricsData, NumberDataPoint, ResourceMetrics, ScopeMetrics,
    Sum,
};
use otel_arrow_dfe_pdata::proto::opentelemetry::resource::v1::Resource;
use otel_arrow_dfe_pdata::testing::round_trip::otlp_to_otap;
use otel_arrow_dfe_telemetry::InternalTelemetrySystem;
use serde_json::{Value, json};

use otel_arrow_dfe_wasm_host::{
    ExecutionGuard, WASM_PROCESSOR_FACTORY, WASM_PROCESSOR_URN, WasmNumberPointOperatorConfig,
    WasmNumberPointOperatorStage,
};

criterion_group!(benches, bench_process_batch);
criterion_main!(benches);

struct ProcessorHarness {
    processor: Box<dyn local::Processor<OtapPdata>>,
    effect_handler: local::EffectHandler<OtapPdata>,
    output_receiver: Receiver<OtapPdata>,
    _ctrl_rx: RuntimeCtrlMsgReceiver<OtapPdata>,
}

fn create_harness(rt: &tokio::runtime::LocalRuntime, cfg: Value) -> ProcessorHarness {
    let telemetry = InternalTelemetrySystem::default();
    let registry = telemetry.registry();
    let reporter = telemetry.reporter();

    let controller_ctx = ControllerContext::new(registry);
    let pipeline_ctx =
        controller_ctx.pipeline_context_with("bench_grp".into(), "bench_pipe".into(), 0, 1, 0);

    let mut node_config = NodeUserConfig::new_processor_config(WASM_PROCESSOR_URN);
    node_config.config = cfg;

    let proc_cfg = otel_arrow_dfe_engine::config::ProcessorConfig::new("wasm_track_c_bench");

    let mut wrapper: ProcessorWrapper<OtapPdata> = (WASM_PROCESSOR_FACTORY.create)(
        pipeline_ctx,
        test_node("wasm_track_c_bench"),
        Arc::new(node_config),
        &proc_cfg,
        &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
    )
    .expect("create wasm processor");

    let (out_tx, out_rx) = mpsc::Channel::new(64);
    let _ = wrapper.set_pdata_sender(
        test_node("wasm_track_c_bench"),
        "default".into(),
        Sender::new_local_mpsc_sender(out_tx),
    );
    let (_, dummy_rx) = mpsc::Channel::<OtapPdata>::new(1);
    let _ = wrapper.set_pdata_receiver(
        test_node("wasm_track_c_bench"),
        Receiver::new_local_mpsc_receiver(dummy_rx),
    );

    let runtime = rt
        .block_on(wrapper.prepare_runtime(
            reporter,
            Interests::empty(),
            otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
        ))
        .expect("prepare runtime");

    match runtime {
        ProcessorWrapperRuntime::Local {
            mut effect_handler,
            processor,
            ..
        } => {
            let (ctrl_tx, ctrl_rx) = runtime_ctrl_msg_channel(16);
            effect_handler.set_runtime_ctrl_msg_sender(ctrl_tx);
            ProcessorHarness {
                processor,
                effect_handler,
                output_receiver: Receiver::new_local_mpsc_receiver(out_rx),
                _ctrl_rx: ctrl_rx,
            }
        }
        ProcessorWrapperRuntime::Shared { .. } => unreachable!("always local"),
    }
}

#[inline]
fn run_one(
    rt: &tokio::runtime::LocalRuntime,
    harness: &mut ProcessorHarness,
    pdata: OtapPdata,
) -> Option<OtapPdata> {
    rt.block_on(async {
        harness
            .processor
            .process(Message::PData(pdata), &mut harness.effect_handler)
            .await
            .expect("process");
    });
    let mut last = None;
    while let Ok(out) = harness.output_receiver.try_recv() {
        last = Some(black_box(out));
    }
    last
}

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

const CUM: AggregationTemporality = AggregationTemporality::Cumulative;

fn build_sum_metrics_data(
    n_metrics: usize,
    n_series: usize,
    ts: u64,
    base_val: i64,
    start_ts: u64,
) -> MetricsData {
    let metrics: Vec<_> = (0..n_metrics)
        .map(|m_idx| {
            let dps: Vec<_> = (0..n_series)
                .map(|s| {
                    NumberDataPoint::build()
                        .start_time_unix_nano(start_ts)
                        .time_unix_nano(ts)
                        .attributes(dp_attrs(s))
                        .value_int(base_val + s as i64)
                        .finish()
                })
                .collect();
            Metric::build()
                .name(format!("http_requests_total_{m_idx}"))
                .data_sum(Sum::new(CUM, true, dps))
                .finish()
        })
        .collect();
    MetricsData::new(vec![ResourceMetrics::new(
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
    )])
}

fn make_otap_batch(md: &MetricsData) -> OtapPdata {
    OtapPdata::new_todo_context(otlp_to_otap(&OtlpProtoMessage::Metrics(md.clone())).into())
}

fn wasm_path() -> PathBuf {
    if let Ok(p) = std::env::var("WASM_PATH") {
        return PathBuf::from(p);
    }
    let target_dir = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/tmp/cargo_targets/open-telemetry_otel-arrow"));
    target_dir
        .join("wasm32-wasip3/release")
        .join("metric_start_time_columnar_guest.wasm")
}

fn cfg_for(wasm_path: &Path, guard: &str) -> Value {
    json!({
        "wasm_path": wasm_path.to_str().expect("utf8 path"),
        "max_memory_bytes": 128 * 1024 * 1024,
        "fuel_per_call": 200_000_000u64,
        "max_hostcall_bytes": 16 * 1024 * 1024,
        "execution_guard": guard,
        "config": {
            "gc_interval_secs": 600,
            "max_series": 500000
        }
    })
}

fn bench_opl_wasm_mode(c: &mut Criterion, rt: &tokio::runtime::LocalRuntime, guard_str: &str) {
    let guard = if guard_str == "fuel" {
        ExecutionGuard::Fuel
    } else {
        ExecutionGuard::Epoch
    };
    let path = if let Ok(p) = std::env::var("WASM_PATH") {
        PathBuf::from(p)
    } else {
        let target_dir = std::env::var("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/tmp/cargo_targets/open-telemetry_otel-arrow"));
        target_dir
            .join("wasm32-wasip3/release")
            .join("metric_start_time_opl_udo_guest.wasm")
    };
    let size_bytes = std::fs::metadata(&path)
        .unwrap_or_else(|e| panic!("missing wasm artifact {path:?}: {e}"))
        .len();

    let make_cfg = || {
        let mut cfg = WasmNumberPointOperatorConfig::new(path.clone());
        cfg.metric_type = Some(otel_arrow_dfe_pdata::otlp::metrics::MetricType::Sum);
        cfg.metric_predicate =
            Some("is_monotonic == true and aggregation_temporality == 2".to_string());
        cfg.datapoint_predicate = Some(
            r#"start_time_unix_nano == null or start_time_unix_nano == timestamp"1970-01-01T00:00:00Z" or start_time_unix_nano == time_unix_nano"#
                .to_string(),
        );
        cfg.config = json!({ "gc_interval_secs": 600, "max_series": 500000 });
        cfg.execution_guard = guard;
        cfg
    };

    let t0 = Instant::now();
    let mut sum_stage =
        WasmNumberPointOperatorStage::try_new(make_cfg()).expect("create opl wasm operator");
    let startup_ms = t0.elapsed().as_secs_f64() * 1000.0;
    #[allow(clippy::print_stderr)]
    {
        eprintln!(
            "[WASM_META] track=opl_wasm guard={guard_str} wasm_bytes={size_bytes} startup_ms={startup_ms:.2}"
        );
    }

    let seed_records = otlp_to_otap(&OtlpProtoMessage::Metrics(build_sum_metrics_data(
        10,
        100,
        10_000_000_000,
        1_000,
        0,
    )));
    let steady_records = otlp_to_otap(&OtlpProtoMessage::Metrics(build_sum_metrics_data(
        10,
        100,
        20_000_000_000,
        2_000,
        0,
    )));
    let preset_records = otlp_to_otap(&OtlpProtoMessage::Metrics(build_sum_metrics_data(
        10,
        100,
        20_000_000_000,
        2_000,
        5_000_000_000,
    )));

    let _ = rt
        .block_on(sum_stage.apply_batch(seed_records))
        .expect("seed");
    let first_steady = rt
        .block_on(sum_stage.apply_batch(steady_records.clone()))
        .expect("steady");
    let dp_rb = first_steady
        .get(otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType::NumberDataPoints)
        .expect("NumberDataPoints present");
    assert_eq!(dp_rb.num_rows(), 1_000, "all 1000 steady points kept");
    let starts = dp_rb
        .column_by_name(otel_arrow_dfe_pdata::schema::consts::START_TIME_UNIX_NANO)
        .expect("start_time column")
        .as_any()
        .downcast_ref::<arrow::array::TimestampNanosecondArray>()
        .expect("timestamp array");
    let ints = dp_rb
        .column_by_name(otel_arrow_dfe_pdata::schema::consts::INT_VALUE)
        .expect("int_value column")
        .as_any()
        .downcast_ref::<arrow::array::Int64Array>()
        .expect("int64 array");
    assert_eq!(starts.value(0), 10_000_000_000, "start time set from seed");
    assert_eq!(ints.value(0), 1_000, "initial value subtracted for row 0");
    assert_eq!(
        ints.value(999),
        1_000,
        "initial value subtracted for row 999"
    );

    let mut preset_stage =
        WasmNumberPointOperatorStage::try_new(make_cfg()).expect("create preset operator");

    let mut group = c.benchmark_group("ProcessBatch");
    let _ = group.throughput(Throughput::Elements(1_000));
    let _ = group.bench_function("case=steady_sum_1000dp", |b| {
        b.iter(|| {
            black_box(
                rt.block_on(sum_stage.apply_batch(steady_records.clone()))
                    .expect("steady"),
            )
        })
    });
    let _ = group.bench_function("case=passthrough_preset_1000dp", |b| {
        b.iter(|| {
            black_box(
                rt.block_on(preset_stage.apply_batch(preset_records.clone()))
                    .expect("preset"),
            )
        })
    });
    group.finish();
}

fn bench_process_batch(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build_local(Default::default())
        .expect("local runtime");
    let guard = std::env::var("WASM_GUARD").unwrap_or_else(|_| "epoch".to_string());
    if std::env::var("WASM_MODE").as_deref() == Ok("opl_wasm") {
        bench_opl_wasm_mode(c, &rt, &guard);
        return;
    }
    let path = wasm_path();
    let size_bytes = std::fs::metadata(&path)
        .unwrap_or_else(|e| panic!("missing wasm artifact {path:?}: {e}"))
        .len();
    let cfg = cfg_for(&path, &guard);

    let t0 = Instant::now();
    let mut sum_harness = create_harness(&rt, cfg.clone());
    let startup_ms = t0.elapsed().as_secs_f64() * 1000.0;
    #[allow(clippy::print_stderr)]
    {
        eprintln!(
            "[WASM_META] track=columnar guard={guard} wasm_bytes={size_bytes} startup_ms={startup_ms:.2}"
        );
    }

    let seed_md = build_sum_metrics_data(10, 100, 10_000_000_000, 1_000, 0);
    let steady_md = build_sum_metrics_data(10, 100, 20_000_000_000, 2_000, 0);
    let preset_md = build_sum_metrics_data(10, 100, 20_000_000_000, 2_000, 5_000_000_000);

    // Seed and verify steady-state output actually adjusts all 1,000 points.
    let _ = run_one(&rt, &mut sum_harness, make_otap_batch(&seed_md));
    let steady_batch = make_otap_batch(&steady_md);
    let first_steady = run_one(&rt, &mut sum_harness, steady_batch.clone())
        .expect("steady batch must emit adjusted points after seeding");
    let (_, payload) = first_steady.into_parts();
    let otap_out = payload
        .otap_ref()
        .expect("expected OtapArrowRecords output");
    let dp_rb = otap_out
        .get(otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType::NumberDataPoints)
        .expect("NumberDataPoints present");
    assert_eq!(dp_rb.num_rows(), 1_000, "all 1000 steady points kept");
    let starts = dp_rb
        .column_by_name(otel_arrow_dfe_pdata::schema::consts::START_TIME_UNIX_NANO)
        .expect("start_time column")
        .as_any()
        .downcast_ref::<arrow::array::TimestampNanosecondArray>()
        .expect("timestamp array");
    let ints = dp_rb
        .column_by_name(otel_arrow_dfe_pdata::schema::consts::INT_VALUE)
        .expect("int_value column")
        .as_any()
        .downcast_ref::<arrow::array::Int64Array>()
        .expect("int64 array");
    assert_eq!(starts.value(0), 10_000_000_000, "start time set from seed");
    assert_eq!(
        starts.value(999),
        10_000_000_000,
        "start time set for last row"
    );
    assert_eq!(ints.value(0), 1_000, "initial value subtracted for row 0");
    assert_eq!(
        ints.value(999),
        1_000,
        "initial value subtracted for last row"
    );

    let mut preset_harness = create_harness(&rt, cfg);
    let preset_batch = make_otap_batch(&preset_md);

    let mut group = c.benchmark_group("ProcessBatch");
    let _ = group.throughput(Throughput::Elements(1_000));
    let _ = group.bench_function("case=steady_sum_1000dp", |b| {
        b.iter(|| run_one(&rt, &mut sum_harness, steady_batch.clone()))
    });
    let _ = group.bench_function("case=passthrough_preset_1000dp", |b| {
        b.iter(|| run_one(&rt, &mut preset_harness, preset_batch.clone()))
    });
    group.finish();
}
