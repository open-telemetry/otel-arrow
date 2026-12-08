// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Record and native batch parsing throughput and requested-heap qualification.

use otel_arrow_dfe_core_nodes::processors::log_parser_processor::BenchLogParser;
use otel_arrow_dfe_pdata::{
    OtapArrowRecords,
    proto::{
        OtlpProtoMessage,
        opentelemetry::{
            common::v1::{AnyValue, InstrumentationScope, KeyValue},
            logs::v1::{LogRecord, LogsData, ResourceLogs, ScopeLogs},
            resource::v1::Resource,
        },
    },
    testing::round_trip::{otap_to_otlp, otlp_to_otap},
};
use serde_json::json;
use std::{
    cell::Cell,
    future::{Future, poll_fn},
    hint::black_box,
    io::Write,
    rc::Rc,
    time::{Duration, Instant},
};

#[global_allocator]
static ALLOCATOR: dhat::Alloc = dhat::Alloc;

fn main() {
    let mut output = std::io::stdout().lock();
    let limits = json!({"max_input_bytes":1048576,"max_scratch_bytes":8388608,
        "max_pattern_bytes":4096,"max_compiled_regex_bytes":1048576,"max_json_depth":32,"max_entries":4096});
    json_width_probe(&mut output, &limits);
    attributes_scratch_probe(&mut output, &limits);
    if std::env::args().any(|argument| argument == "--json-width-only") {
        return;
    }
    for format in ["json", "regex", "csv"] {
        let prefix = if format == "json" { "/" } else { "" };
        let mut config = json!({"format":format,"on_error":"preserve","limits":limits,
            "body":{"source":format!("{prefix}body")},
            "timestamp":{"source":format!("{prefix}ts"),"format":"rfc3339","on_missing":"observed"},
            "severity":{"source":format!("{prefix}sev"),"mapping":{"ERROR":17}}});
        let valid = match format {
            "regex" => {
                config["pattern"] = r"(?s)(?P<ts>\S+) (?P<sev>\S+) (?P<body>.*)".into();
                "1970-01-01T00:00:02Z ERROR failure"
            }
            "csv" => {
                config["columns"] = json!(["ts", "sev", "body"]);
                config["header"] = "none".into();
                config["delimiter"] = ",".into();
                "1970-01-01T00:00:02Z,ERROR,failure"
            }
            _ => r#"{"ts":"1970-01-01T00:00:02Z","sev":"ERROR","body":"failure"}"#,
        };
        let parser = BenchLogParser::new(config);
        for errors_percent in [0, 25] {
            let profiler = dhat::Profiler::builder().testing().build();
            for index in 0..100 {
                let input = if errors_percent != 0 && index % 4 == 0 {
                    "malformed"
                } else {
                    valid
                };
                let _ = black_box(parser.parse(black_box(input)));
            }
            let peak = dhat::HeapStats::get().max_bytes;
            drop(profiler);
            let bound = parser
                .scratch_bound(valid)
                .max(parser.scratch_bound("malformed"));
            assert!(
                peak <= bound,
                "{format}: requested peak {peak} exceeds reserved {bound}"
            );
            let iterations = 10_000;
            let start = Instant::now();
            for index in 0..iterations {
                let input = if errors_percent != 0 && index % 4 == 0 {
                    "malformed"
                } else {
                    valid
                };
                let _ = black_box(parser.parse(black_box(input)));
            }
            let throughput = iterations as f64 / start.elapsed().as_secs_f64();
            writeln!(output,
                "format={format} input_bytes={} malformed_percent={errors_percent} requested_peak_bytes={peak} reserved_bytes={bound} records_per_second={throughput:.0}",
                valid.len()
            ).expect("write benchmark result");
            for batch_size in [128, 1024] {
                let (batch, expected, expected_errors) =
                    batch_fixture(valid, batch_size, errors_percent);
                let (actual, errors) = parser
                    .apply_batch(batch.clone())
                    .expect("batch transformation");
                assert_eq!(errors, expected_errors);
                match otap_to_otlp(&actual) {
                    OtlpProtoMessage::Logs(actual) => assert_eq!(actual, expected),
                    other => panic!("unexpected batch result {other:?}"),
                }
                drop(actual);
                let profiler = dhat::Profiler::builder().testing().build();
                let (measured, errors) = parser.apply_batch(batch.clone()).expect("measured batch");
                let batch_peak = dhat::HeapStats::get().max_bytes;
                assert_eq!(errors, expected_errors);
                drop(measured);
                drop(profiler);
                let iterations = 100;
                let start = Instant::now();
                for _ in 0..iterations {
                    let result = parser
                        .apply_batch(black_box(batch.clone()))
                        .expect("timed batch");
                    assert_eq!(result.1, expected_errors);
                    drop(black_box(result));
                }
                let elapsed = start.elapsed().as_secs_f64();
                let batches_per_second = f64::from(iterations) / elapsed;
                let records_per_second = batches_per_second * batch_size as f64;
                writeln!(output,
                    "mode=native_batch format={format} batch_records={batch_size} malformed_percent={errors_percent} malformed_records={expected_errors} batch_requested_peak_bytes={batch_peak} record_requested_peak_bytes={peak} record_reserved_bytes={bound} batches_per_second={batches_per_second:.1} records_per_second={records_per_second:.0}"
                ).expect("write batch benchmark result");
            }
        }
    }
    for length in [1, 32, 1024, 16384] {
        let parser = BenchLogParser::new(
            json!({"format":"json","on_error":"preserve","limits":limits,
            "body":{"source":"/body"}}),
        );
        let input = format!("{{\"body\":\"{}\"}}", "\\u0061".repeat(length));
        let profiler = dhat::Profiler::builder().testing().build();
        assert!(parser.parse(&input));
        let peak = dhat::HeapStats::get().max_bytes;
        drop(profiler);
        assert!(
            peak <= parser.scratch_bound(&input),
            "escaped JSON peak exceeds reservation"
        );
        writeln!(output,
            "allocation_case=escaped_json decoded_bytes={length} requested_peak_bytes={peak} reserved_bytes={}",
            parser.scratch_bound(&input)
        ).expect("write allocation result");
    }
    for captures in [1, 16, 64] {
        let parser = BenchLogParser::new(
            json!({"format":"regex","on_error":"preserve","limits":limits,
            "pattern":"(a?)".repeat(captures)}),
        );
        let input = "a".repeat(captures);
        let profiler = dhat::Profiler::builder().testing().build();
        assert!(parser.parse(&input));
        let peak = dhat::HeapStats::get().max_bytes;
        drop(profiler);
        assert!(
            peak <= parser.scratch_bound(&input),
            "capture cache peak exceeds reservation"
        );
        writeln!(output,
            "allocation_case=regex_captures captures={captures} requested_peak_bytes={peak} reserved_bytes={}",
            parser.scratch_bound(&input)
        ).expect("write allocation result");
    }
    scheduling_probe(&mut output, &limits);
}

fn json_width_probe(output: &mut impl Write, limits: &serde_json::Value) {
    for fields in [8, 64, 512, 4096] {
        let object: serde_json::Map<String, serde_json::Value> = (0..fields)
            .map(|index| (format!("key{index:04}"), json!("value")))
            .collect();
        let input = serde_json::to_string(&object).expect("serialize wide JSON fixture");
        let mut configuration = json!({
            "format":"json", "on_error":"preserve", "limits":limits,
            "body":{"source":"/key0000"},
        });
        let bound = BenchLogParser::new(configuration.clone()).scratch_bound(&input);
        configuration["limits"]["max_scratch_bytes"] = bound.into();
        let parser = BenchLogParser::new(configuration.clone());
        let profiler = dhat::Profiler::builder().testing().build();
        assert!(parser.parse(&input));
        let peak = dhat::HeapStats::get().max_bytes;
        drop(profiler);
        assert!(peak <= bound, "wide JSON peak exceeds reservation");
        configuration["limits"]["max_scratch_bytes"] = (bound - 1).into();
        let insufficient = BenchLogParser::new(configuration);
        let profiler = dhat::Profiler::builder().testing().build();
        assert!(!insufficient.parse(&input));
        let rejected_peak = dhat::HeapStats::get().max_bytes;
        drop(profiler);
        assert_eq!(
            rejected_peak, 0,
            "scratch rejection must precede allocations"
        );
        let iterations = (200_000 / fields).clamp(25, 10_000);
        let started = Instant::now();
        for _ in 0..iterations {
            assert!(black_box(parser.parse(black_box(&input))));
        }
        let elapsed = started.elapsed().as_secs_f64();
        let records_per_second = iterations as f64 / elapsed;
        let nanos_per_field = elapsed * 1e9 / (iterations * fields) as f64;
        writeln!(output,
            "mode=json_width fields={fields} input_bytes={} requested_peak_bytes={peak} reserved_bytes={bound} rejected_peak_bytes={rejected_peak} iterations={iterations} records_per_second={records_per_second:.1} nanos_per_field={nanos_per_field:.1}",
            input.len(),
        ).expect("write JSON width result");
    }
}

fn attributes_scratch_probe(output: &mut impl Write, limits: &serde_json::Value) {
    // 1. Wide JSON unpack_all (4096 short-key fields).
    let wide_object: serde_json::Map<String, serde_json::Value> = (0..4096)
        .map(|index| (format!("k{index}"), json!(index)))
        .collect();
    let wide_json = serde_json::to_string(&wide_object).expect("serialize wide json");

    // 2. Float-heavy nested JSON array where ryu expands 1e15 to 18 bytes.
    let floats: Vec<serde_json::Value> = (0..1024).map(|_| json!(1e15)).collect();
    let float_json = serde_json::to_string(&json!({"vals": floats})).expect("serialize float json");

    // 3. Overlapping JSON pointer mappings over the same nested object.
    let nested_json = json!({"a": {"b": "x".repeat(4096)}}).to_string();

    // 4. Overlapping nested regex capture groups.
    let nested_regex = format!(
        "{}{}{}",
        (0..16).map(|i| format!("(?P<g{i}>")).collect::<String>(),
        ".*",
        ")".repeat(16)
    );
    let regex_input = "a".repeat(2048);

    let cases: [(&str, serde_json::Value, &str); 4] = [
        (
            "json_wide_unpack_all",
            json!({
                "format": "json",
                "on_error": "preserve",
                "limits": limits,
                "attributes": {"unpack_all": true}
            }),
            &wide_json,
        ),
        (
            "json_nested_floats_unpack_all",
            json!({
                "format": "json",
                "on_error": "preserve",
                "limits": limits,
                "attributes": {"unpack_all": true}
            }),
            &float_json,
        ),
        (
            "json_overlapping_mappings",
            json!({
                "format": "json",
                "on_error": "preserve",
                "limits": limits,
                "attributes": {
                    "unpack_all": true,
                    "mapping": {"": "root", "/a": "sub_a", "/a/b": "sub_b"}
                }
            }),
            &nested_json,
        ),
        (
            "regex_overlapping_captures",
            json!({
                "format": "regex",
                "pattern": nested_regex,
                "on_error": "preserve",
                "limits": limits,
                "attributes": {"unpack_all": true}
            }),
            &regex_input,
        ),
    ];

    for (name, mut config, input) in cases {
        let bound = BenchLogParser::new(config.clone()).scratch_bound(input);
        config["limits"]["max_scratch_bytes"] = bound.into();
        let parser = BenchLogParser::new(config.clone());
        let profiler = dhat::Profiler::builder().testing().build();
        assert!(parser.parse(input), "{name} should succeed at exact bound");
        let peak = dhat::HeapStats::get().max_bytes;
        drop(profiler);
        assert!(
            peak <= bound,
            "{name}: requested peak {peak} exceeds reserved {bound}"
        );
        config["limits"]["max_scratch_bytes"] = (bound - 1).into();
        let insufficient = BenchLogParser::new(config);
        let profiler = dhat::Profiler::builder().testing().build();
        assert!(
            !insufficient.parse(input),
            "{name} should reject at bound - 1"
        );
        let rejected_peak = dhat::HeapStats::get().max_bytes;
        drop(profiler);
        assert_eq!(
            rejected_peak, 0,
            "{name}: scratch rejection must precede allocations"
        );
        writeln!(
            output,
            "mode=attributes_scratch case={name} input_bytes={} requested_peak_bytes={peak} reserved_bytes={bound} rejected_peak_bytes={rejected_peak}",
            input.len()
        )
        .expect("write attributes scratch result");
    }
}

fn scheduling_probe(output: &mut impl Write, limits: &serde_json::Value) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build scheduling probe runtime");
    for format in ["json", "regex", "csv"] {
        let large_text = "x".repeat(64 * 1024);
        let input = match format {
            "json" => json!({"body":large_text}).to_string(),
            _ => large_text.clone(),
        };
        let mut config = json!({"format":format,"on_error":"preserve","limits":limits,
            "body":{"source":if format == "json" { "/body" } else { "body" }}});
        config["limits"]["max_input_bytes"] = input.len().into();
        config["limits"]["max_entries"] = 8.into();
        if format == "regex" {
            config["pattern"] = "(?P<body>.*)".into();
        } else if format == "csv" {
            config["columns"] = json!(["body"]);
            config["delimiter"] = ",".into();
            config["header"] = "none".into();
        }
        let parser = BenchLogParser::new(config);
        for batch_rows in [32, 128] {
            let batch = otel_arrow_dfe_pdata::testing::round_trip::to_otap_logs(vec![
                LogRecord::build().body(AnyValue::new_string(input.as_str())).finish(); batch_rows
            ]);
            let started = Instant::now();
            let mut longest_poll = Duration::ZERO;
            let progress = Rc::new(Cell::new(0u64));
            let done = Rc::new(Cell::new(false));
            let result = runtime.block_on(tokio::task::LocalSet::new().run_until(async {
                let observer = tokio::task::spawn_local({
                    let done = Rc::clone(&done);
                    let progress = Rc::clone(&progress);
                    async move {
                        while !done.get() {
                            progress.set(progress.get() + 1);
                            tokio::task::yield_now().await;
                        }
                    }
                });
                let mut operation = Box::pin(parser.apply_batch_cooperative(batch));
                let measured = poll_fn(|context| {
                    let before = Instant::now();
                    let result = operation.as_mut().poll(context);
                    longest_poll = longest_poll.max(before.elapsed());
                    result
                });
                let result = measured.await;
                done.set(true);
                observer.await.expect("join scheduling observer");
                result.expect("process scheduling probe batch")
            }));
            let elapsed = started.elapsed();
            assert_eq!(result.1, 0);
            assert!(
                progress.get() > 1,
                "batch must cooperate with another ready task"
            );
            let OtlpProtoMessage::Logs(logs) = otap_to_otlp(&result.0) else {
                panic!("expected logs")
            };
            let records = &logs.resource_logs[0].scope_logs[0].log_records;
            assert_eq!(records.len(), batch_rows);
            assert!(
                records
                    .iter()
                    .all(|record| record.body == Some(AnyValue::new_string(large_text.as_str())))
            );
            writeln!(output,
                "mode=scheduling format={format} batch_records={batch_rows} input_bytes={} ready_task_polls={} longest_processing_poll_us={} total_batch_us={}",
                input.len(), progress.get(), longest_poll.as_micros(), elapsed.as_micros(),
            ).expect("write scheduling result");
        }
    }
}

fn batch_fixture(
    valid: &str,
    size: usize,
    errors_percent: usize,
) -> (OtapArrowRecords, LogsData, u64) {
    let mut records = Vec::with_capacity(size);
    let mut expected_records = Vec::with_capacity(size);
    let mut errors = 0;
    for index in 0..size {
        let malformed = errors_percent != 0 && index % 4 == 0;
        let body = if malformed { "malformed" } else { valid };
        let mut record = LogRecord::build().body(AnyValue::new_string(body)).finish();
        record.observed_time_unix_nano = 3_000_000_000;
        record.attributes = vec![
            KeyValue::new(
                "log.file.path",
                AnyValue::new_string(if index % 2 == 0 {
                    "first.log"
                } else {
                    "second.log"
                }),
            ),
            KeyValue::new("unrelated", AnyValue::new_string("retained")),
        ];
        records.push(record.clone());
        if malformed {
            errors += 1;
        } else {
            record.body = Some(AnyValue::new_string("failure"));
            record.time_unix_nano = 2_000_000_000;
            record.severity_text = "ERROR".into();
            record.severity_number = 17;
        }
        expected_records.push(record);
    }
    let logs = |records| LogsData {
        resource_logs: vec![ResourceLogs::new(
            Resource {
                attributes: vec![KeyValue::new(
                    "service.name",
                    AnyValue::new_string("benchmark"),
                )],
                ..Default::default()
            },
            vec![ScopeLogs::new(
                InstrumentationScope {
                    name: "benchmark".into(),
                    ..Default::default()
                },
                records,
            )],
        )],
    };
    (
        otlp_to_otap(&OtlpProtoMessage::Logs(logs(records))),
        logs(expected_records),
        errors,
    )
}
