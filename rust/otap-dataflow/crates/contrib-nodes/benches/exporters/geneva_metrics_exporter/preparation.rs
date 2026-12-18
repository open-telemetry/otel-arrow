// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Benchmarks Geneva metrics mapping and packet encoding on large inputs.

#![allow(unused_results)]

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use otel_arrow_dfe_contrib_nodes::exporters::geneva_metrics_exporter::Config;
use otel_arrow_dfe_contrib_nodes::exporters::geneva_metrics_exporter::encoder::encode;
use otel_arrow_dfe_contrib_nodes::exporters::geneva_metrics_exporter::otlp_to_geneva::map_metrics;
use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{AnyValue, KeyValue, any_value};
use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
    AggregationTemporality, Gauge, Histogram, HistogramDataPoint, Metric, MetricsData,
    NumberDataPoint, ResourceMetrics, ScopeMetrics, metric, number_data_point,
};
use std::future::poll_fn;
use std::pin::pin;
use std::time::{Duration, Instant};
use tokio::runtime::{Builder, Runtime};

const RECEIVE_TIME_NANOS: u64 = 1_700_000_000_000_000_000;

fn config() -> Config {
    Config {
        max_mapping_bytes: 1 << 30,
        monitoring_account: "account".to_string(),
        metric_namespace: "namespace".to_string(),
        resource_attributes: Vec::new(),
        honor_resource_attributes: false,
        scope_attributes: Vec::new(),
        honor_scope_attributes: false,
        disable_exemplars: false,
    }
}

fn metrics_data(data: metric::Data) -> MetricsData {
    MetricsData {
        resource_metrics: vec![ResourceMetrics {
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![Metric {
                    name: "metric".to_string(),
                    data: Some(data),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

/// Gauge points whose dimension values are unique and padded to `value_bytes`.
fn gauges(points: usize, dimensions: usize, value_bytes: usize) -> MetricsData {
    metrics_data(metric::Data::Gauge(Gauge {
        data_points: (0..points)
            .map(|point| NumberDataPoint {
                attributes: (0..dimensions)
                    .map(|index| KeyValue {
                        key: format!("key{index:02}"),
                        value: Some(AnyValue {
                            value: Some(any_value::Value::StringValue(format!(
                                "{point:06}{index:02}{}",
                                "v".repeat(value_bytes - 8)
                            ))),
                        }),
                    })
                    .collect(),
                time_unix_nano: RECEIVE_TIME_NANOS,
                value: Some(number_data_point::Value::AsDouble(1.0)),
                ..Default::default()
            })
            .collect(),
    }))
}

fn explicit_histograms(points: usize, bounds: u32) -> MetricsData {
    metrics_data(metric::Data::Histogram(Histogram {
        data_points: (0..points)
            .map(|_| HistogramDataPoint {
                time_unix_nano: RECEIVE_TIME_NANOS,
                count: u64::from(bounds) + 1,
                sum: Some(1.0),
                bucket_counts: vec![1; bounds as usize + 1],
                explicit_bounds: (0..bounds).map(f64::from).collect(),
                ..Default::default()
            })
            .collect(),
        aggregation_temporality: AggregationTemporality::Delta as i32,
    }))
}

/// Workloads bounded by the item quantum, the string byte quantum, and the bucket byte quantum,
/// plus one histogram near the default 4 MiB gRPC message limit, whose buckets map in one poll.
fn workloads() -> [(&'static str, MetricsData); 4] {
    [
        ("small_gauges", gauges(20_000, 8, 16)),
        ("long_dimensions", gauges(100, 74, 1_024)),
        ("explicit_histograms", explicit_histograms(1_000, 1_000)),
        // Each bucket is 16 bytes on the wire: an f64 bound and a u64 count.
        ("large_histogram", explicit_histograms(1, 250_000)),
    ]
}

/// Polls `future` to completion and returns its longest poll, which bounds how long it can
/// delay control messages such as shutdown.
fn longest_poll(runtime: &Runtime, future: impl Future) -> Duration {
    let mut future = pin!(future);
    let mut longest = Duration::ZERO;
    runtime.block_on(poll_fn(|cx| {
        let started = Instant::now();
        let poll = future.as_mut().poll(cx);
        longest = longest.max(started.elapsed());
        poll.map(drop)
    }));
    longest
}

fn bench_preparation(c: &mut Criterion) {
    let runtime = Builder::new_current_thread()
        .build()
        .expect("runtime should build");
    let config = config();
    let workloads = workloads().map(|(name, metrics)| {
        let packet = runtime
            .block_on(map_metrics(&metrics, &config, RECEIVE_TIME_NANOS))
            .expect("workload should map")
            .packet;
        (name, metrics, packet)
    });

    let mut group = c.benchmark_group("geneva_metrics");
    group.sample_size(20);
    for (name, metrics, packet) in &workloads {
        group.throughput(Throughput::Elements(packet.metrics.len() as u64));
        group.bench_function(BenchmarkId::new("map", name), |b| {
            b.iter(|| runtime.block_on(map_metrics(metrics, &config, RECEIVE_TIME_NANOS)))
        });
        group.bench_function(BenchmarkId::new("encode", name), |b| {
            b.iter(|| runtime.block_on(encode(packet)))
        });
    }
    group.finish();

    let mut group = c.benchmark_group("geneva_metrics_longest_poll");
    group.sample_size(20);
    for (name, metrics, packet) in &workloads {
        group.bench_function(BenchmarkId::new("map", name), |b| {
            b.iter_custom(|iters| {
                (0..iters)
                    .map(|_| {
                        longest_poll(&runtime, map_metrics(metrics, &config, RECEIVE_TIME_NANOS))
                    })
                    .sum()
            })
        });
        group.bench_function(BenchmarkId::new("encode", name), |b| {
            b.iter_custom(|iters| {
                (0..iters)
                    .map(|_| longest_poll(&runtime, encode(packet)))
                    .sum()
            })
        });
    }
    group.finish();
}

criterion_group!(benches, bench_preparation);
criterion_main!(benches);
