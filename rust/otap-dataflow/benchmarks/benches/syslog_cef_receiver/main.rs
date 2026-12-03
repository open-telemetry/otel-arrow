// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Benchmarks for syslog RFC3164, RFC5424, and CEF message parsing.

/*
    The benchmark results:
    criterion = "0.5.1"

    Hardware: Apple M1 Max
    Total Number of Cores: 10 (8 performance and 2 efficiency)
    RAM: 32.0 GB
    | Test                                              | Average time |
    |---------------------------------------------------|--------------|
    | parse_auto_detect/rfc3164                         | 22.298 ns    |
    | parse_auto_detect/rfc5424                         | 34.430 ns    |
    | parse_auto_detect/cef                             | 36.681 ns    |
    | parse_auto_detect/cef_with_rfc3164                | 50.547 ns    |
    | parse_auto_detect/cef_with_rfc5424                | 61.485 ns    |
    | timestamp_extraction/rfc3164                      | 525.84 ns    |
    | timestamp_extraction/rfc5424                      | 22.971 ns    |
    | cef_extensions/one_extension                      | 20.282 ns    |
    | cef_extensions/ten_extensions                     | 188.09 ns    |
    | cef_extensions/ten_extensions_with_escape         | 207.15 ns    |
    | arrow_batch_creation/rfc3164_arrow_batch_100_msgs | 95.808 us    |
    | arrow_batch_creation/rfc5424_arrow_batch_100_msgs | 47.463 us    |
    | arrow_batch_creation/cef_arrow_batch_100_msgs     | 43.892 us    |
*/

#![allow(missing_docs)]

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use otel_arrow_dfe_pdata_codec::builtins::syslog::arrow_records_encoder::ArrowRecordsBuilder;
use otel_arrow_dfe_pdata_codec::builtins::syslog::bench_support::SyslogCodecBench;
use otel_arrow_dfe_pdata_codec::builtins::syslog::parser::bench_support;
use otel_arrow_dfe_pdata_codec::builtins::syslog::parser::cef::parse_cef;
use std::hint::black_box;

#[cfg(not(windows))]
use tikv_jemallocator::Jemalloc;

#[cfg(not(windows))]
#[global_allocator]
static GLOBAL: Jemalloc = Jemalloc;

// Static test messages for benchmarking
static RFC3164_MSG: &[u8] =
    b"<34>Oct 11 22:14:15 mymachine su: 'su root' failed for lonvick on /dev/pts/8";
static RFC5424_MSG: &[u8] =
    b"<34>1 2003-10-11T22:14:15.003Z mymachine.example.com su - ID47 - Message";
static CEF_MSG: &[u8] =
    b"CEF:0|Security|threatmanager|1.0|100|worm successfully stopped|10|src=10.0.0.1";
static CEF_WITH_RFC3164_MSG: &[u8] =
    b"<34>Oct 11 22:14:15 mymachine CEF:0|Security|threatmanager|1.0|100|worm stopped|10|src=10.0.0.1";
static CEF_WITH_RFC5424_MSG: &[u8] =
    b"<34>1 2003-10-11T22:14:15.003Z mymachine.example.com app - - - CEF:0|Security|threatmanager|1.0|100|worm stopped|10|src=10.0.0.1";
static CEF_MSG_TEN_EXT: &[u8] =
    b"CEF:0|Security|threatmanager|1.0|100|worm stopped|10|src=10.0.0.1 dst=2.1.2.2 spt=1232 dpt=1233 proto=TCP act=blocked app=HTTP rt=1234567890 msg=Worm stopped cn1Label=score";
static CEF_MSG_TEN_EXT_WITH_ESCAPE: &[u8] =
    b"CEF:0|Security|threatmanager|1.0|100|worm stopped|10|src=10.0.0.1 dst=2.1.2.2 spt=1232 dpt=1233 proto=TCP act=blocked app=HTTP rt=1234567890 msg=Worm\\=stopped cn1Label=score";

/// Benchmark the top-level auto-detect `parse()` function across all formats
fn bench_parse_auto_detect(c: &mut Criterion) {
    let mut group = c.benchmark_group("parse_auto_detect");

    _ = group.throughput(Throughput::Bytes(RFC3164_MSG.len() as u64));
    let _ = group.bench_function("rfc3164", |b| {
        b.iter(|| black_box(bench_support::parse(black_box(RFC3164_MSG))))
    });

    _ = group.throughput(Throughput::Bytes(RFC5424_MSG.len() as u64));
    let _ = group.bench_function("rfc5424", |b| {
        b.iter(|| black_box(bench_support::parse(black_box(RFC5424_MSG))))
    });

    _ = group.throughput(Throughput::Bytes(CEF_MSG.len() as u64));
    let _ = group.bench_function("cef", |b| {
        b.iter(|| black_box(bench_support::parse(black_box(CEF_MSG))))
    });

    _ = group.throughput(Throughput::Bytes(CEF_WITH_RFC3164_MSG.len() as u64));
    let _ = group.bench_function("cef_with_rfc3164", |b| {
        b.iter(|| black_box(bench_support::parse(black_box(CEF_WITH_RFC3164_MSG))))
    });

    _ = group.throughput(Throughput::Bytes(CEF_WITH_RFC5424_MSG.len() as u64));
    let _ = group.bench_function("cef_with_rfc5424", |b| {
        b.iter(|| black_box(bench_support::parse(black_box(CEF_WITH_RFC5424_MSG))))
    });

    group.finish();
}

/// Benchmark timestamp extraction
fn bench_timestamp_extraction(c: &mut Criterion) {
    let mut group = c.benchmark_group("timestamp_extraction");

    let rfc3164_parsed = bench_support::parse(RFC3164_MSG).expect("parse RFC3164");
    let _ = group.bench_function("rfc3164", |b| {
        b.iter(|| black_box(bench_support::timestamp(black_box(&rfc3164_parsed))))
    });

    let cef_rfc3164_parsed =
        bench_support::parse(CEF_WITH_RFC3164_MSG).expect("parse CEF with RFC3164");
    let _ = group.bench_function("cef_with_rfc3164", |b| {
        b.iter(|| black_box(bench_support::timestamp(black_box(&cef_rfc3164_parsed))))
    });

    let rfc5424_parsed = bench_support::parse(RFC5424_MSG).expect("parse RFC5424");
    let _ = group.bench_function("rfc5424", |b| {
        b.iter(|| black_box(bench_support::timestamp(black_box(&rfc5424_parsed))))
    });

    group.finish();
}

/// Benchmark CEF extension iteration
fn bench_cef_extensions(c: &mut Criterion) {
    let mut group = c.benchmark_group("cef_extensions");

    let cef_parsed = parse_cef(CEF_MSG).expect("parse CEF 1 ext");
    let _ = group.bench_function("one_extension", |b| {
        b.iter(|| {
            let mut iter = bench_support::parse_extensions(&cef_parsed);
            while let Some(kv) = iter.next_extension() {
                let _ = black_box(kv);
            }
        })
    });

    let cef_ten = parse_cef(CEF_MSG_TEN_EXT).expect("parse CEF 10 ext");
    let _ = group.bench_function("ten_extensions", |b| {
        b.iter(|| {
            let mut iter = bench_support::parse_extensions(&cef_ten);
            while let Some(kv) = iter.next_extension() {
                let _ = black_box(kv);
            }
        })
    });

    let cef_ten_with_escape =
        parse_cef(CEF_MSG_TEN_EXT_WITH_ESCAPE).expect("parse CEF 10 ext with escape");
    let _ = group.bench_function("ten_extensions_with_escape", |b| {
        b.iter(|| {
            let mut iter = bench_support::parse_extensions(&cef_ten_with_escape);
            while let Some(kv) = iter.next_extension() {
                let _ = black_box(kv);
            }
        })
    });

    group.finish();
}

fn bench_arrow_batch_creation(c: &mut Criterion) {
    let mut group = c.benchmark_group("arrow_batch_creation");

    // Benchmark RFC3164 Arrow batch creation with 100 messages
    let _ = group.bench_function("rfc3164_arrow_batch_100_msgs", |b| {
        b.iter(|| {
            let mut builder = ArrowRecordsBuilder::new();
            for _ in 0..100 {
                let parsed_msg = bench_support::parse(black_box(RFC3164_MSG))
                    .expect("Failed to parse RFC3164 message");
                builder.append_syslog(parsed_msg);
            }
            let arrow_records = builder.build().expect("Failed to build Arrow records");
            black_box(arrow_records)
        });
    });

    // The wrapped CEF path uses the same RFC3164 timestamp conversion.
    let _ = group.bench_function("cef_with_rfc3164_arrow_batch_100_msgs", |b| {
        b.iter(|| {
            let mut builder = ArrowRecordsBuilder::new();
            for _ in 0..100 {
                let parsed = bench_support::parse(black_box(CEF_WITH_RFC3164_MSG))
                    .expect("Failed to parse CEF with RFC3164 message");
                builder.append_syslog(parsed);
            }
            black_box(builder.build().expect("Failed to build Arrow records"))
        });
    });

    // Benchmark RFC5424 Arrow batch creation with 100 messages
    let _ = group.bench_function("rfc5424_arrow_batch_100_msgs", |b| {
        b.iter(|| {
            let mut builder = ArrowRecordsBuilder::new();
            for _ in 0..100 {
                let parsed_msg = bench_support::parse(black_box(RFC5424_MSG))
                    .expect("Failed to parse RFC5424 message");
                builder.append_syslog(parsed_msg);
            }
            let arrow_records = builder.build().expect("Failed to build Arrow records");
            black_box(arrow_records)
        });
    });

    // Benchmark CEF Arrow batch creation with 100 messages
    let _ = group.bench_function("cef_arrow_batch_100_msgs", |b| {
        b.iter(|| {
            let mut builder = ArrowRecordsBuilder::new();
            for _ in 0..100 {
                let parsed_msg =
                    bench_support::parse(black_box(CEF_MSG)).expect("Failed to parse CEF message");
                builder.append_syslog(parsed_msg);
            }
            let arrow_records = builder.build().expect("Failed to build Arrow records");
            black_box(arrow_records)
        });
    });

    group.finish();
}

fn bench_receiver_pdata_paths(c: &mut Criterion) {
    const BATCH_SIZE: usize = 100;
    let messages = vec![RFC5424_MSG; BATCH_SIZE];
    let mut codec = SyslogCodecBench::new();
    let framed = codec.frame(&messages);
    let _ = codec.admit_and_materialize(&messages);

    let mut group = c.benchmark_group("receiver_pdata_path");
    _ = group.throughput(Throughput::Elements(BATCH_SIZE as u64));

    let _ = group.bench_function("legacy_parse_to_arrow_100_msgs", |b| {
        b.iter(|| {
            let mut builder = ArrowRecordsBuilder::new();
            for message in &messages {
                let parsed = bench_support::parse(black_box(message))
                    .expect("Failed to parse RFC5424 message");
                builder.append_syslog(parsed);
            }
            black_box(builder.build().expect("Failed to build Arrow records"))
        });
    });

    let _ = group.bench_function("codec_admit_encoded_100_msgs", |b| {
        b.iter(|| black_box(codec.admit(black_box(&messages))));
    });

    let _ = group.bench_function("codec_frame_100_msgs", |b| {
        b.iter(|| black_box(codec.frame(black_box(&messages))));
    });

    let _ = group.bench_function("codec_materialize_preframed_100_msgs", |b| {
        b.iter(|| black_box(codec.materialize_framed(black_box(&framed))));
    });

    let _ = group.bench_function("codec_admit_and_materialize_100_msgs", |b| {
        b.iter(|| black_box(codec.admit_and_materialize(black_box(&messages))));
    });

    group.finish();
}

/// Exercise the codec decoder at the default receiver target and hard batch limit.
fn bench_rfc3164_codec_materialization(c: &mut Criterion) {
    let mut group = c.benchmark_group("rfc3164_codec_materialization");
    for count in [100, 256] {
        let messages = vec![RFC3164_MSG; count];
        let mut codec = SyslogCodecBench::new();
        let framed = codec.frame(&messages);
        _ = group.throughput(Throughput::Elements(count as u64));
        let _ = group.bench_function(format!("{count}_msgs"), |b| {
            b.iter(|| black_box(codec.materialize_framed(black_box(&framed))));
        });
    }
    group.finish();
}

/// Compare ordinary and bracketed names on valid input and on late parse failures.
fn bench_rfc5424_structured_data(c: &mut Criterion) {
    let mut group = c.benchmark_group("rfc5424_structured_data");
    let short_valid_values: &[u8] = br#"<165>1 2003-08-24T05:14:15.000003-07:00 192.0.2.1 myproc 8710 - [exampleSDID@32473 iut="3" eventSource="Application" eventID="1011"] An application event log entry"#;
    let _ = group.throughput(Throughput::Bytes(short_valid_values.len() as u64));
    let _ = group.bench_function("short_valid_values", |b| {
        b.iter(|| black_box(bench_support::parse(black_box(short_valid_values))))
    });
    for len in [100, 10_000] {
        let value = "a".repeat(len);
        for (case, element) in [
            ("ordinary_valid", format!(r#"[id k="{value}"] hello"#)),
            ("ordinary_missing_quote", format!(r#"[id k="{value}"#)),
            ("bracketed_valid", format!(r#"[a[b k="{value}"] hello"#)),
            (
                "late_bracketed_name_valid",
                format!(r#"[id first="{value}" k[="v"] hello"#),
            ),
            ("bracketed_late_error", format!(r#"[a[b k="{value}" !]"#)),
        ] {
            let wire = format!("<14>1 - host app - - {element}");
            let _ = group.throughput(Throughput::Bytes(wire.len() as u64));
            let _ = group.bench_function(format!("{case}/{len}"), |b| {
                b.iter(|| black_box(bench_support::parse(black_box(wire.as_bytes()))))
            });
        }
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_parse_auto_detect,
    bench_timestamp_extraction,
    bench_cef_extensions,
    bench_arrow_batch_creation,
    bench_receiver_pdata_paths,
    bench_rfc3164_codec_materialization,
    bench_rfc5424_structured_data
);
criterion_main!(benches);
