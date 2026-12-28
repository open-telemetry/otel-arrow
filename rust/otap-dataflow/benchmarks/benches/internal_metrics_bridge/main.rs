// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Throughput benchmark for the internal metric-set to OTLP bridge.
//!
//! Each timed iteration covers the computational path used by the internal
//! telemetry receiver:
//!
//! 1. update and snapshot hot metric sets;
//! 2. enqueue and collect the snapshots;
//! 3. aggregate them in, then drain them from, the metric registry; and
//! 4. project the drained metric sets into serialized OTLP metrics.
//!
//! Registration, periodic timer waiting, downstream pipeline delivery,
//! exporters, and network I/O are intentionally excluded. The collector is
//! drained synchronously to measure bridge capacity without scheduler noise.
//! Criterion throughput is expressed as emitted univariate OTLP metrics.

use std::collections::HashMap;
use std::hint::black_box;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use otel_arrow_dfe_config::observed_state::SendPolicy;
use otel_arrow_dfe_config::pipeline::telemetry::AttributeValue as ConfigAttributeValue;
use otel_arrow_dfe_config::pipeline::telemetry::TelemetryConfig;
use otel_arrow_dfe_telemetry::attributes::AttributeValue;
use otel_arrow_dfe_telemetry::entity::ScopeAttribute;
use otel_arrow_dfe_telemetry::instrument::{
    Counter, Gauge, Mmsc, ObserveCounter, ObserveUpDownCounter,
};
use otel_arrow_dfe_telemetry::metrics::MetricSet;
use otel_arrow_dfe_telemetry::metrics::otlp::{
    MetricView, MetricViewSelector, MetricViewStream, MetricsOtlpEncoder,
};
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use otel_arrow_dfe_telemetry::{InternalTelemetrySystem, LogContext};
use otel_arrow_dfe_telemetry_macros::{entity, metric_set};

#[cfg(not(windows))]
use tikv_jemallocator::Jemalloc;

#[cfg(not(windows))]
#[global_allocator]
static GLOBAL: Jemalloc = Jemalloc;

const ENTITY_COUNTS: [usize; 2] = [100, 1_000];
const METRICS_PER_SET: u64 = 8;
const SCOPE_NAME: &str = "benchmark_internal_metrics_bridge_attrs";
const WORKLOAD_KIND: &str = "representative";

#[entity(type = "benchmark_internal_metrics_bridge_attrs")]
struct BenchmarkEntity {}

#[metric_set(name = "benchmark.internal_metrics_bridge")]
#[derive(Debug, Default)]
struct BenchmarkMetrics {
    /// Delta request count.
    #[metric(unit = "{request}")]
    requests: Counter<u64>,

    /// Delta error count.
    #[metric(unit = "{error}")]
    errors: Counter<u64>,

    /// Current cumulative byte count.
    #[metric(unit = "By")]
    bytes: ObserveCounter<u64>,

    /// Current queue depth.
    #[metric(unit = "{item}")]
    queue_depth: Gauge<u64>,

    /// Current CPU utilization ratio.
    #[metric(unit = "{1}")]
    cpu_utilization: Gauge<f64>,

    /// Current memory usage.
    #[metric(unit = "By")]
    memory_usage: ObserveUpDownCounter<u64>,

    /// Batch-size distribution summary.
    #[metric(unit = "{item}")]
    batch_size: Mmsc,

    /// Compute-duration distribution summary.
    #[metric(unit = "ns")]
    compute_duration: Mmsc,
}

impl BenchmarkMetrics {
    fn populate(&mut self) {
        self.requests.add(128);
        self.errors.add(1);
        self.bytes.observe(64 * 1024);
        self.queue_depth.set(16);
        self.cpu_utilization.set(0.75);
        self.memory_usage.observe(8 * 1024 * 1024);
        self.batch_size.record(128.0);
        self.compute_duration.record(42_000.0);
    }
}

struct BridgeBenchmark {
    _telemetry: InternalTelemetrySystem,
    registry: TelemetryRegistryHandle,
    collector: std::sync::Arc<otel_arrow_dfe_telemetry::collector::InternalCollector>,
    reporter: otel_arrow_dfe_telemetry::reporter::MetricsReporter,
    metric_sets: Vec<MetricSet<BenchmarkMetrics>>,
    encoder: MetricsOtlpEncoder,
}

impl BridgeBenchmark {
    fn new(entity_count: usize, views: Vec<MetricView>) -> Self {
        let registry = TelemetryRegistryHandle::new();
        let config = TelemetryConfig {
            reporting_channel_size: entity_count + 1,
            ..Default::default()
        };
        let telemetry = InternalTelemetrySystem::new(
            &config,
            config.reporting_interval,
            registry.clone(),
            None,
            SendPolicy::default(),
            LogContext::new,
            None,
        )
        .expect("benchmark telemetry system should initialize");
        let resource_bytes = telemetry.internal_telemetry_settings().resource_field_bytes;
        let encoder = MetricsOtlpEncoder::new_with_views(&resource_bytes, views);
        let collector = telemetry.collector();
        let reporter = telemetry.reporter();
        let metric_sets = (0..entity_count)
            .map(|entity_id| {
                let entity = registry.register_entity(
                    BenchmarkEntity {},
                    &[
                        ScopeAttribute {
                            key: "benchmark.entity.id",
                            brief: "Unique entity identifier.",
                            value: AttributeValue::UInt(entity_id as u64),
                        },
                        ScopeAttribute {
                            key: "benchmark.workload.kind",
                            brief: "Stable workload discriminator used by scope-attribute views.",
                            value: AttributeValue::String(WORKLOAD_KIND.to_owned()),
                        },
                    ],
                );
                registry.register_metric_set_for_entity::<BenchmarkMetrics>(entity)
            })
            .collect();

        Self {
            _telemetry: telemetry,
            registry,
            collector,
            reporter,
            metric_sets,
            encoder,
        }
    }

    fn run_once(&mut self) -> usize {
        for metric_set in &mut self.metric_sets {
            metric_set.populate();
            self.reporter
                .report(metric_set)
                .expect("benchmark snapshot should be accepted");
        }
        self.collector.collect_pending();
        let batch = self.registry.drain_metric_export_batch();
        assert_eq!(batch.metric_sets.len(), self.metric_sets.len());
        self.encoder
            .encode(&batch)
            .expect("benchmark batch should encode")
            .expect("benchmark batch should not be empty")
            .as_bytes()
            .len()
    }
}

fn views() -> Vec<MetricView> {
    [
        (
            "benchmark.internal_metrics_bridge.requests",
            "bridge_requests",
            false,
        ),
        (
            "benchmark.internal_metrics_bridge.errors",
            "bridge_errors",
            false,
        ),
        (
            "benchmark.internal_metrics_bridge.bytes",
            "bridge_bytes",
            false,
        ),
        (
            "benchmark.internal_metrics_bridge.queue.depth",
            "bridge_queue_depth",
            true,
        ),
        (
            "benchmark.internal_metrics_bridge.cpu.utilization",
            "bridge_cpu_utilization",
            true,
        ),
        (
            "benchmark.internal_metrics_bridge.compute.duration",
            "bridge_compute_duration",
            true,
        ),
    ]
    .into_iter()
    .map(
        |(instrument_name, stream_name, match_scope_attribute)| MetricView {
            selector: MetricViewSelector {
                scope_name: Some(SCOPE_NAME.to_owned()),
                scope_attributes: if match_scope_attribute {
                    HashMap::from([(
                        "benchmark.workload.kind".to_owned(),
                        ConfigAttributeValue::String(WORKLOAD_KIND.to_owned()),
                    )])
                } else {
                    HashMap::new()
                },
                instrument_name: Some(instrument_name.to_owned()),
            },
            stream: MetricViewStream {
                name: Some(stream_name.to_owned()),
                description: None,
            },
        },
    )
    .collect()
}

fn bench_internal_metrics_bridge(c: &mut Criterion) {
    for entity_count in ENTITY_COUNTS {
        let mut group =
            c.benchmark_group(format!("internal_metrics_bridge/{entity_count}_entities"));
        _ = group.throughput(Throughput::Elements(entity_count as u64 * METRICS_PER_SET));

        let mut without_views = BridgeBenchmark::new(entity_count, Vec::new());
        _ = group.bench_function("no_views", |b| {
            b.iter(|| black_box(without_views.run_once()));
        });

        let mut with_views = BridgeBenchmark::new(entity_count, views());
        _ = group.bench_function("six_views", |b| {
            b.iter(|| black_box(with_views.run_once()));
        });

        group.finish();
    }
}

criterion_group!(benches, bench_internal_metrics_bridge);
criterion_main!(benches);
