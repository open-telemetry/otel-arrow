// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Head-to-head shootout benchmark comparing Track A (`kernel-processor` host-kernel
//! Sum extraction) and Track B (`otlp-processor` OTLP copy-in) against native `#4690`
//! (`metric_start_time_processor`).
//!
//! Recommended CLI invocation (produces Go `benchstat`-compatible output via `benchfmt`):
//! ```sh
//! WASM_TRACK=kernel cargo +1.100.1 bench -p otel-arrow-dfe-wasm-host --features wasm \
//!   --bench metric_start_time_wasm
//! benchfmt criterion /tmp/cargo_targets/open-telemetry_otel-arrow/criterion \
//!   --pkg otel_arrow_dfe::metric_start_time --cpu 2 | tee track_a.txt
//! ```

#![allow(missing_docs)]

use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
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
use otel_arrow_dfe_pdata::OtlpProtoBytes;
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

use otel_arrow_dfe_wasm_host::{WASM_PROCESSOR_FACTORY, WASM_PROCESSOR_URN};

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

    let proc_cfg = otel_arrow_dfe_engine::config::ProcessorConfig::new("wasm_mst_bench");

    let mut wrapper: ProcessorWrapper<OtapPdata> = (WASM_PROCESSOR_FACTORY.create)(
        pipeline_ctx,
        test_node("wasm_mst_bench"),
        Arc::new(node_config),
        &proc_cfg,
        &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
    )
    .expect("create wasm processor");

    let (out_tx, out_rx) = mpsc::Channel::new(64);
    let _ = wrapper.set_pdata_sender(
        test_node("wasm_mst_bench"),
        "default".into(),
        Sender::new_local_mpsc_sender(out_tx),
    );
    let (_, dummy_rx) = mpsc::Channel::<OtapPdata>::new(1);
    let _ = wrapper.set_pdata_receiver(
        test_node("wasm_mst_bench"),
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

fn make_otlp_batch(md: &MetricsData) -> OtapPdata {
    use prost::Message;
    let mut buf = Vec::new();
    md.encode(&mut buf).expect("encode OTLP MetricsData");
    OtapPdata::new_todo_context(OtlpProtoBytes::ExportMetricsRequest(Bytes::from(buf)).into())
}

fn wasm_path_for(env_var: &str, default_name: &str) -> PathBuf {
    if let Ok(p) = std::env::var(env_var) {
        return PathBuf::from(p);
    }
    let target_dir = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/tmp/cargo_targets/open-telemetry_otel-arrow"));
    target_dir.join("wasm32-wasip3/release").join(default_name)
}

fn cfg_for(wasm_path: &Path, otlp_decode_output: bool) -> Value {
    json!({
        "wasm_path": wasm_path.to_str().expect("utf8 path"),
        "max_memory_bytes": 128 * 1024 * 1024,
        "fuel_per_call": 200_000_000u64,
        "max_hostcall_bytes": 16 * 1024 * 1024,
        "otlp_decode_output": otlp_decode_output,
        "config": {
            "gc_interval_secs": 600,
            "max_series": 500000
        }
    })
}

fn bench_process_batch(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build_local(Default::default())
        .expect("local runtime");
    let track = std::env::var("WASM_TRACK").unwrap_or_else(|_| "kernel".to_string());
    let input_mode = std::env::var("WASM_INPUT").unwrap_or_else(|_| "otap".to_string());
    let decode_out = std::env::var("WASM_OTLP_DECODE_OUT")
        .map(|v| v == "1" || v == "true")
        .unwrap_or(false);

    let wasm_path = match track.as_str() {
        "kernel" => wasm_path_for("WASM_PATH", "metric_start_time_kernel_guest.wasm"),
        "otlp" => wasm_path_for("WASM_PATH", "metric_start_time_otlp_guest.wasm"),
        other => panic!("unknown WASM_TRACK={other}; use 'kernel' or 'otlp'"),
    };
    let size_bytes = std::fs::metadata(&wasm_path)
        .unwrap_or_else(|e| panic!("missing wasm artifact {wasm_path:?}: {e}"))
        .len();
    let cfg = cfg_for(&wasm_path, decode_out);

    let t0 = Instant::now();
    let mut sum_harness = create_harness(&rt, cfg.clone());
    let startup_ms = t0.elapsed().as_secs_f64() * 1000.0;
    #[allow(clippy::print_stderr)]
    {
        eprintln!(
            "[WASM_META] track={track} input={input_mode} decode_out={decode_out} wasm_bytes={size_bytes} startup_ms={startup_ms:.2}"
        );
    }

    let seed_md = build_sum_metrics_data(10, 100, 10_000_000_000, 1_000, 0);
    let steady_md = build_sum_metrics_data(10, 100, 20_000_000_000, 2_000, 0);
    let preset_md = build_sum_metrics_data(10, 100, 20_000_000_000, 2_000, 5_000_000_000);
    let drop_md = build_sum_metrics_data(5, 50, 10_000_000_000, 1_000, 0);

    let make = |md: &MetricsData| -> OtapPdata {
        if input_mode == "otlp" {
            make_otlp_batch(md)
        } else {
            make_otap_batch(md)
        }
    };

    // Seed and verify steady-state output is non-empty (first batch drops all 1000 points).
    let _ = run_one(&rt, &mut sum_harness, make(&seed_md));
    let steady_batch = make(&steady_md);
    let first_steady = run_one(&rt, &mut sum_harness, steady_batch.clone());
    assert!(
        first_steady.is_some(),
        "steady batch must emit adjusted points after seeding"
    );

    let mut preset_harness = create_harness(&rt, cfg.clone());
    let preset_batch = make(&preset_md);
    let drop_batch = make(&drop_md);

    let mut group = c.benchmark_group("ProcessBatch");
    let _ = group.throughput(Throughput::Elements(1_000));
    let _ = group.bench_function("case=steady_sum_1000dp", |b| {
        b.iter(|| run_one(&rt, &mut sum_harness, steady_batch.clone()))
    });
    let _ = group.bench_function("case=passthrough_preset_1000dp", |b| {
        b.iter(|| run_one(&rt, &mut preset_harness, preset_batch.clone()))
    });
    let _ = group.throughput(Throughput::Elements(250));
    let _ = group.bench_function("case=initial_drop_sum_250dp", |b| {
        b.iter_batched(
            || (create_harness(&rt, cfg.clone()), drop_batch.clone()),
            |(mut h, batch)| run_one(&rt, &mut h, batch),
            BatchSize::PerIteration,
        )
    });
    group.finish();
}
