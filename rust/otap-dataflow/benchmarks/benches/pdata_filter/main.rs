// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Benchmarks for functions involved with filtering pdata

use std::hint::black_box;
use std::sync::Arc;

use arrow::array::Array;
use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata::otap::filter::logs::{LogFilter, LogMatchProperties};
use otel_arrow_dfe_pdata::otap::filter::traces::{TraceFilter, TraceMatchProperties};
use otel_arrow_dfe_pdata::otap::filter::{
    AttrMatcher, IdBitmapPool, Pattern, ValueMatcher, build_uint16_id_filter,
};
use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{AnyValue, KeyValue};
use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::{
    LogRecord, LogsData, ResourceLogs, ScopeLogs,
};
use otel_arrow_dfe_pdata::proto::opentelemetry::resource::v1::Resource;
use otel_arrow_dfe_pdata::proto::opentelemetry::trace::v1::{
    ResourceSpans, ScopeSpans, Span, TracesData,
    span::{Event, Link},
};
use otel_arrow_dfe_pdata::testing::fixtures::logs_with_varying_attributes_and_properties;
use otel_arrow_dfe_pdata::testing::round_trip::otlp_to_otap;
use roaring::RoaringBitmap;

#[cfg(not(windows))]
use tikv_jemallocator::Jemalloc;

#[cfg(not(windows))]
#[global_allocator]
static GLOBAL: Jemalloc = Jemalloc;

fn generate_logs_batch(batch_size: usize) -> OtapArrowRecords {
    let logs_data = logs_with_varying_attributes_and_properties(batch_size);
    otlp_to_otap(&OtlpProtoMessage::Logs(logs_data))
}

fn bench_log_filter(
    c: &mut Criterion,
    batch_sizes: &[usize],
    bench_group_name: &str,
    include: Option<LogMatchProperties>,
    exclude: Option<LogMatchProperties>,
) {
    let mut group = c.benchmark_group(format!("log_filter/{bench_group_name}"));
    for batch_size in batch_sizes {
        let benchmark_id = BenchmarkId::new("batch_size", batch_size);

        let filter = LogFilter::new(include.clone(), exclude.clone());
        let batch = generate_logs_batch(*batch_size);
        let mut pool = IdBitmapPool::new();
        _ = group.bench_with_input(benchmark_id, &(batch, filter), |b, input| {
            b.iter_batched(
                || input,
                |input| {
                    let (batch, filter) = &input;
                    let (result, _, _) = filter
                        .filter(batch.clone(), &mut pool)
                        .expect("shouldn't fail");
                    black_box(result)
                },
                BatchSize::SmallInput,
            );
        })
    }

    group.finish();
}

fn bench_filter(c: &mut Criterion) {
    let batch_sizes = [32, 1024, 8092];

    let include = LogMatchProperties::new(
        Vec::new(),                          // no resource attr filter,
        Vec::new(),                          // no record attrs filter,
        vec![Pattern::Exact("WARN".into())], // severity_text = "WARN",
        None,                                // no severity number filter,
        Vec::new(),                          // no bodies filter
    );
    bench_log_filter(c, &batch_sizes, "simple_field_filter", Some(include), None);

    let include = LogMatchProperties::new(
        Vec::new(), // no resource attr filter,
        vec![
            // attrs["code.namespace"] == "main"
            AttrMatcher {
                key: "code.namespace".into(),
                value: ValueMatcher::String(Pattern::Exact("main".into())),
            },
        ],
        Vec::new(), // no severity text filter
        None,       // no severity number filter,
        Vec::new(), // no bodies filter
    );
    bench_log_filter(c, &batch_sizes, "simple_attrs_filter", Some(include), None);

    let include = LogMatchProperties::new(
        Vec::new(),
        vec![
            // attrs["code.namespace"] == "main" or attrs["code.line.number"] == 2
            AttrMatcher {
                key: "code.namespace".into(),
                value: ValueMatcher::String(Pattern::Exact("main".into())),
            },
            AttrMatcher {
                key: "code.line.number".into(),
                value: ValueMatcher::Int(2),
            },
        ],
        Vec::new(), // no severity text filter
        None,       // no severity number filter,
        Vec::new(), // no bodies filter
    );
    bench_log_filter(c, &batch_sizes, "attrs_or_filter", Some(include), None);

    let include = LogMatchProperties::new(
        Vec::new(),
        vec![
            // attrs["code.namespace"] == "main"
            AttrMatcher {
                key: "code.namespace".into(),
                value: ValueMatcher::String(Pattern::Exact("main".into())),
            },
        ],
        vec![Pattern::Exact("WARN".into())], // severity_text == "WARN"
        None,                                // no severity number filter,
        Vec::new(),                          // no bodies filter
    );
    bench_log_filter(c, &batch_sizes, "attr_and_prop_filter", Some(include), None);

    // Exclude rule that matches a third of the records.
    let exclude = LogMatchProperties::new(
        Vec::new(),
        vec![
            // attrs["code.namespace"] == "main"
            AttrMatcher {
                key: "code.namespace".into(),
                value: ValueMatcher::String(Pattern::Exact("main".into())),
            },
        ],
        Vec::new(), // no severity text filter
        None,       // no severity number filter,
        Vec::new(), // no bodies filter
    );
    bench_log_filter(c, &batch_sizes, "attrs_exclude_filter", None, Some(exclude));

    // Exclude rule that matches no records, like dropping rare health checks.
    // At 1024+ records the attribute table has >= 2000 rows and the id set is
    // empty, so id filtering takes the per-id fast path.
    let exclude = LogMatchProperties::new(
        Vec::new(),
        vec![
            // attrs["code.namespace"] == "absent"
            AttrMatcher {
                key: "code.namespace".into(),
                value: ValueMatcher::String(Pattern::Exact("absent".into())),
            },
        ],
        Vec::new(), // no severity text filter
        None,       // no severity number filter,
        Vec::new(), // no bodies filter
    );
    bench_log_filter(
        c,
        &batch_sizes,
        "attrs_exclude_no_match_filter",
        None,
        Some(exclude),
    );
}

/// Generate a traces batch shaped like recorded service mesh traffic: most spans
/// have attributes but no `url.path`, 2% have no attributes at all, 20% have an
/// event, 1% have a link, and `/health` spans are rare (1 in 1000).
fn generate_traces_batch(batch_size: usize) -> OtapArrowRecords {
    let spans = (0..batch_size)
        .map(|i| {
            let mut attrs = Vec::with_capacity(2);
            if i % 50 != 25 {
                let method = if i % 3 == 0 { "POST" } else { "GET" };
                attrs.push(KeyValue::new("http.method", AnyValue::new_string(method)));
                if i % 4 == 0 {
                    let path = if i % 1000 == 0 {
                        "/health"
                    } else {
                        "/api/items"
                    };
                    attrs.push(KeyValue::new("url.path", AnyValue::new_string(path)));
                }
            }
            let name = if i % 2 == 0 { "ingress" } else { "egress" };
            let mut span = Span::build().name(name).attributes(attrs);
            if i % 5 == 0 {
                span = span.events(vec![
                    Event::build()
                        .name("exception")
                        .attributes(vec![KeyValue::new(
                            "exception.type",
                            AnyValue::new_string("timeout"),
                        )])
                        .finish(),
                ]);
            }
            if i % 100 == 0 {
                span = span.links(vec![
                    Link::build()
                        .trace_id([1u8; 16])
                        .span_id([1u8; 8])
                        .attributes(vec![KeyValue::new(
                            "link.kind",
                            AnyValue::new_string("follows_from"),
                        )])
                        .finish(),
                ]);
            }
            span.finish()
        })
        .collect();

    let traces_data = TracesData {
        resource_spans: vec![ResourceSpans {
            resource: Some(
                Resource::build()
                    .attributes(vec![KeyValue::new(
                        "service.name",
                        AnyValue::new_string("istio-waypoints"),
                    )])
                    .finish(),
            ),
            scope_spans: vec![ScopeSpans {
                spans,
                ..Default::default()
            }],
            ..Default::default()
        }],
    };
    otlp_to_otap(&OtlpProtoMessage::Traces(traces_data))
}

fn bench_trace_filter(
    c: &mut Criterion,
    batch_sizes: &[usize],
    bench_group_name: &str,
    include: Option<TraceMatchProperties>,
    exclude: Option<TraceMatchProperties>,
) {
    let mut group = c.benchmark_group(format!("trace_filter/{bench_group_name}"));
    for batch_size in batch_sizes {
        let benchmark_id = BenchmarkId::new("batch_size", batch_size);

        let filter = TraceFilter::new(include.clone(), exclude.clone());
        let batch = generate_traces_batch(*batch_size);
        let mut pool = IdBitmapPool::new();
        _ = group.bench_with_input(benchmark_id, &(batch, filter), |b, input| {
            b.iter_batched(
                || input,
                |input| {
                    let (batch, filter) = &input;
                    let (result, _, _) = filter
                        .filter(batch.clone(), &mut pool)
                        .expect("shouldn't fail");
                    black_box(result)
                },
                BatchSize::SmallInput,
            );
        })
    }

    group.finish();
}

fn bench_traces_filter(c: &mut Criterion) {
    let batch_sizes = [32, 1024, 8092];

    // attrs["url.path"] == "/health"
    let health_path = || {
        vec![AttrMatcher {
            key: "url.path".into(),
            value: ValueMatcher::String(Pattern::Exact("/health".into())),
        }]
    };

    // Drop rare health check spans.
    let exclude = TraceMatchProperties::new(
        Vec::new(),    // no resource attr filter
        health_path(), // span attrs filter
        Vec::new(),    // no span name filter
        Vec::new(),    // no event name filter
        Vec::new(),    // no event attr filter
        Vec::new(),    // no link attr filter
    );
    bench_trace_filter(
        c,
        &batch_sizes,
        "span_attrs_exclude_filter",
        None,
        Some(exclude),
    );

    // Keep POST spans (a third of the batch).
    let include = TraceMatchProperties::new(
        Vec::new(),
        vec![AttrMatcher {
            key: "http.method".into(),
            value: ValueMatcher::String(Pattern::Exact("POST".into())),
        }],
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    bench_trace_filter(
        c,
        &batch_sizes,
        "span_attrs_include_filter",
        Some(include),
        None,
    );

    // Keep ingress spans (half the batch).
    let include = TraceMatchProperties::new(
        Vec::new(),
        Vec::new(),
        vec![Pattern::Exact("ingress".into())],
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    bench_trace_filter(
        c,
        &batch_sizes,
        "span_name_include_filter",
        Some(include),
        None,
    );

    // Remove exception events (present on a fifth of the spans); spans are kept.
    let exclude = TraceMatchProperties::new(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        vec![Pattern::Exact("exception".into())],
        Vec::new(),
        Vec::new(),
    );
    bench_trace_filter(
        c,
        &batch_sizes,
        "event_name_exclude_filter",
        None,
        Some(exclude),
    );
}

/// Benchmark for [`build_uint16_id_filter`]
///
/// # Motivation:
///
/// After filtering we call this function to create a selection vector for some batch related
/// to what has been filtered. This is used to synchronize which rows are kept after applying
/// filtering to the related batch. Performance testing has revealed this can be a performance
/// bottleneck when filtering, so this benchmark is here to measure its performance.
///
fn bench_build_uint16_id_filter(c: &mut Criterion) {
    let batch_sizes = [32, 8192]; //[32, 1024, 8192];
    let attrs_per_parents = [2, 5, 10, 20];
    // 0.001 keeps the id set small (9 ids at 8192 parents), which selects the
    // per-id scalar comparison fast path for long id columns. This is the common
    // case for exclude rules, which usually match rare records.
    let proportions_selected = [0.001, 0.01, 0.10, 0.5, 0.75, 0.90, 0.99];

    let mut group = c.benchmark_group("build_uint16_id_filter");

    for transport_sorted in [false, true] {
        for batch_size in batch_sizes {
            for attrs_per_parent in attrs_per_parents {
                for proportion_ids_selected in proportions_selected {
                    let params = IdFilterGenParameters {
                        num_parents: batch_size,
                        attrs_per_parent,
                        proportion_ids_selected,
                        transport_sorted,
                    };
                    let args = gen_build_uint16_id_filter_args(params);

                    let id = format!(
                        "{batch_size};{attrs_per_parent};{proportion_ids_selected};{transport_sorted}"
                    );
                    _ = group.bench_with_input(id, &args, |b, args| {
                        b.iter(|| {
                            let (id_column, id_set) = &args;
                            let result =
                                build_uint16_id_filter(id_column, id_set).expect("wont fail");
                            _ = black_box(result);
                        })
                    });
                }
            }
        }
    }

    group.finish();
}

/// Parameters for generating the arguments for [`build_uint16_id_filter`] as if we've filtered
/// the parent record batch and are now using the function to determine which attributes to keep
#[derive(Debug)]
struct IdFilterGenParameters {
    /// How many parent IDs there are
    num_parents: usize,

    /// How many attributes each parent has
    attrs_per_parent: usize,

    /// The proportion of the parent_ids selected by the id_set. Should be a float between 0 and 1
    proportion_ids_selected: f64,

    /// The sort order of the attributes record batch.
    ///
    /// There are two ways we usually OTAP record batches: converting from OTLP, and via the
    /// OTAP receiver. When we convert from OTAP, the attributes record batches are generally
    /// sorted by parent ID. Conversely, when we receive batches from the OTAP receiver, the
    /// attributes may have a transport optimized encoding where they're sorted by a combination of
    /// key, value & parent_id. We expect the caller to have removed the delta encoding of the IDs
    /// before calling this function, but not the sort order, and so we must ensure it is
    /// performant for both sort orders.
    transport_sorted: bool,
}

/// generate arguments for [`build_uint16_id_filter`]
fn gen_build_uint16_id_filter_args(
    params: IdFilterGenParameters,
) -> (Arc<dyn Array>, RoaringBitmap) {
    let mut id_set = vec![];
    let mut log_records = vec![];

    // will be used to choose which IDs to select so we get the proper proportion of IDs
    let select_id_mod = (1.0 / params.proportion_ids_selected) as usize;

    for i in 0..params.num_parents {
        let mut attrs = vec![];
        for j in 0..params.attrs_per_parent {
            attrs.push(KeyValue::new(
                format!("key{j}"),
                AnyValue::new_string("val"),
            ));
        }

        log_records.push(LogRecord::build().attributes(attrs).finish());

        if i % select_id_mod == 0 {
            id_set.push(i as u32);
        }
    }

    let logs_data = LogsData {
        resource_logs: vec![ResourceLogs {
            scope_logs: vec![ScopeLogs {
                log_records,
                ..Default::default()
            }],
            ..Default::default()
        }],
    };

    let mut otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
    if params.transport_sorted {
        otap_batch
            .encode_transport_optimized()
            .expect("can encode tx optimized");
        otap_batch
            .decode_transport_optimized_ids()
            .expect("can decode transport optimized")
    }

    let log_attrs = otap_batch
        .get(ArrowPayloadType::LogAttrs)
        .expect("rb is present for payload type")
        .clone();

    (
        log_attrs
            .column_by_name("parent_id")
            .expect("column exists")
            .clone(),
        id_set.into_iter().collect(),
    )
}

#[allow(missing_docs)]
mod benches {
    use super::*;

    criterion_group!(
        name = benches;
        config = Criterion::default();
        targets = bench_filter, bench_traces_filter, bench_build_uint16_id_filter
    );
}

criterion_main!(benches::benches);
