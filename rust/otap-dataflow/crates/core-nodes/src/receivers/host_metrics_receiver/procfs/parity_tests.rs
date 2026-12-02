// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Parity test for the Collector-compatible pipeline.
//!
//! Runs the receiver, configured exactly as in
//! `configs/host-metrics-collector-compat.yaml`, against a fixture host, applies
//! the `processor:transform` queries of that file, and compares every resulting
//! metric with the Collector hostmetricsreceiver metric definitions stored in
//! `compat/collector_metric_spec.json`. The reference sources are not read at
//! test time.

use super::collector_tests::{Attrs, Fixture, Harness, metrics_of, points, resource_attrs};
use super::*;
use otel_arrow_contrib_data_engine_kql_parser::Parser;
use otel_arrow_dfe_pdata::otap::OtapArrowRecords;
use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
    AggregationTemporality, Metric, metric as otlp_metric,
};
use otel_arrow_dfe_pdata::testing::round_trip::decode_metrics;
use otel_arrow_dfe_query_engine::parser::default_parser_options;
use otel_arrow_dfe_query_engine::pipeline::{Pipeline, PipelineOptions, SignalContext};
use otel_arrow_dfe_query_engine_languages::opl::parser::OplParser;
use std::collections::{BTreeMap, BTreeSet};

const PIPELINE: &str = include_str!("../../../../../../configs/host-metrics-collector-compat.yaml");
const SPEC: &str = include_str!("../compat/collector_metric_spec.json");
const MAPPING: &str = include_str!("../compat/collector_mapping.yaml");

const BOOT_TIME_NANOS: u64 = 1_700_000_000 * NANOS_PER_SEC;

/// Runs one OPL query the way `processor:transform` does.
async fn run_query(query: &str, records: OtapArrowRecords) -> OtapArrowRecords {
    let expression = OplParser::parse_with_options(query, default_parser_options())
        .unwrap_or_else(|err| panic!("query does not parse: {err:?}\n{query}"))
        .pipeline;
    let signal_context = SignalContext::try_infer(&expression).expect("signal context");
    let options = PipelineOptions {
        signal_context,
        ..PipelineOptions::default()
    };
    Pipeline::new_with_options(expression, options)
        .execute(records)
        .await
        .unwrap_or_else(|err| panic!("query failed: {err}\n{query}"))
}

struct Compat {
    receiver: serde_json::Value,
    queries: Vec<String>,
}

fn load_compat() -> Compat {
    let document: serde_yaml::Value = serde_yaml::from_str(PIPELINE).expect("pipeline yaml");
    let nodes = &document["groups"]["default"]["pipelines"]["main"]["nodes"];
    let receiver = serde_json::to_value(&nodes["receiver"]["config"]).expect("receiver config");
    let queries = nodes
        .as_mapping()
        .expect("nodes")
        .iter()
        .filter(|(_, node)| node["type"].as_str() == Some("processor:transform"))
        .map(|(_, node)| {
            node["config"]["opl_query"]
                .as_str()
                .expect("opl_query")
                .to_owned()
        })
        .collect();
    Compat { receiver, queries }
}

/// A host with every source the 51 metrics read.
fn parity_host() -> Fixture {
    let fixture = Fixture::new();
    fixture.write("proc/loadavg", "0.50 0.40 0.30 1/100 1234\n");
    let rows = [
        ("0100007F:1F90", "00000000:0000", "0A"),
        ("0A00000A:C350", "0A000001:01BB", "01"),
        ("0A00000A:C351", "0A000001:01BB", "06"),
    ];
    let tcp: String = rows
        .iter()
        .enumerate()
        .map(|(index, (local, remote, state))| {
            format!(
                "   {index}: {local} {remote} {state} 00000000:00000000 00:00000000 00000000     0        0 {} 1 0000000000000000 100 0 0 10 0\n",
                10 + index
            )
        })
        .collect();
    fixture.add_tcp(&tcp, Some(""));
    fixture.write("proc/sys/net/netfilter/nf_conntrack_count", "42\n");
    fixture.write("proc/sys/net/netfilter/nf_conntrack_max", "65536\n");
    fixture.add_process(200, "worker", 'S', 2, "/usr/bin/worker\0--flag\0v\0");
    std::os::unix::fs::symlink("/usr/bin/worker", fixture.path("proc/200/exe")).expect("exe link");
    fixture.add_process(201, "daemon", 'R', 1, "/usr/sbin/daemon\0");
    std::os::unix::fs::symlink("/usr/sbin/daemon", fixture.path("proc/201/exe")).expect("exe link");
    fixture
}

struct Output {
    by_name: BTreeMap<String, Vec<(Attrs, Metric)>>,
}

async fn collector_output() -> Output {
    let compat = load_compat();
    let fixture = parity_host();
    let mut harness = Harness::new(&fixture, compat.receiver);
    let _ = harness.scrape_records();
    // Advance the counters so rates and utilization are available.
    fixture.write(
        "proc/stat",
        "cpu  1100 100 300 5100 50 20 10 5 40 4
cpu0 600 50 150 2600 25 10 5 2 20 2
cpu1 500 50 150 2500 25 10 5 3 20 2
ctxt 1
btime 1700000000
processes 500
procs_running 3
procs_blocked 1
",
    );
    let (records, _) = harness.scrape_records();
    let mut records = records.expect("records");
    for query in &compat.queries {
        records = run_query(query, records).await;
    }

    let mut by_name: BTreeMap<String, Vec<(Attrs, Metric)>> = BTreeMap::new();
    for resource in decode_metrics(records).resource_metrics {
        let resource_attributes = resource_attrs(&resource);
        for metric in metrics_of(&resource) {
            by_name
                .entry(metric.name.clone())
                .or_default()
                .push((resource_attributes.clone(), metric.clone()));
        }
    }
    Output { by_name }
}

/// Scenario: the shipped compatibility pipeline runs on a fixture host with
/// per-CPU collection, Collector states and the per-process Resource mode.
/// Guarantees: exactly the 51 Collector metrics are produced, and each has
/// the Collector unit, instrument kind, monotonicity, cumulative temporality,
/// value type, attribute keys, enum values and start time; host metrics carry
/// no Resource attributes and per-process Resources carry only Collector
/// process attributes.
#[tokio::test]
async fn compatibility_pipeline_reproduces_every_collector_metric() {
    let spec: serde_json::Value = serde_json::from_str(SPEC).expect("spec");
    let metrics = spec["metrics"].as_object().expect("spec metrics");
    let process_attributes: BTreeSet<&str> = spec["process_resource_attributes"]
        .as_object()
        .expect("process resource attributes")
        .keys()
        .map(String::as_str)
        .collect();
    let output = collector_output().await;

    let produced: BTreeSet<&str> = output.by_name.keys().map(String::as_str).collect();
    let expected: BTreeSet<&str> = metrics.keys().map(String::as_str).collect();
    assert_eq!(produced, expected, "metric names differ from the Collector");
    assert_eq!(expected.len(), 51);

    for (name, definition) in metrics {
        let is_process = name.starts_with("process.");
        for (resource, metric) in &output.by_name[name] {
            assert_eq!(
                metric.unit,
                definition["unit"].as_str().expect("unit"),
                "{name} unit"
            );
            let kind = definition["kind"].as_str().expect("kind");
            match (kind, metric.data.as_ref().expect("data")) {
                ("gauge", otlp_metric::Data::Gauge(_)) => {}
                ("sum", otlp_metric::Data::Sum(sum)) => {
                    assert_eq!(
                        sum.is_monotonic,
                        definition["monotonic"].as_bool().expect("monotonic"),
                        "{name} monotonicity"
                    );
                    assert_eq!(
                        sum.aggregation_temporality,
                        AggregationTemporality::Cumulative as i32,
                        "{name} temporality"
                    );
                }
                _ => panic!("{name} has the wrong instrument kind"),
            }

            let value_is_int = definition["value_type"] == "int";
            let allowed_keys: BTreeSet<&str> = definition["attributes"]
                .as_object()
                .expect("attributes")
                .keys()
                .map(String::as_str)
                .collect();
            let series = points(metric);
            assert!(!series.is_empty(), "{name} has no data points");
            for point in &series {
                assert_eq!(point.is_int, value_is_int, "{name} value type");
                let keys: BTreeSet<&str> = point.attrs.keys().map(String::as_str).collect();
                assert_eq!(keys, allowed_keys, "{name} attribute keys");
                for (key, values) in definition["attributes"].as_object().expect("attributes") {
                    let values = values.as_array().expect("enum values");
                    let value = &point.attrs[key];
                    if values.is_empty() {
                        if key == "cpu" {
                            assert!(
                                value
                                    .strip_prefix("cpu")
                                    .is_some_and(|n| n.parse::<u32>().is_ok()),
                                "{name} cpu attribute {value}"
                            );
                        }
                    } else {
                        assert!(
                            values.iter().any(|candidate| candidate == value),
                            "{name} {key}={value} is not a Collector value"
                        );
                    }
                }
                if kind == "gauge" {
                    assert_eq!(point.start, 0, "{name} gauge start");
                } else if is_process {
                    assert!(
                        point.start > BOOT_TIME_NANOS,
                        "{name} start is the create time"
                    );
                    assert_eq!(point.start % NANOS_PER_SEC, 0, "{name} whole-second start");
                } else {
                    assert_eq!(
                        point.start, BOOT_TIME_NANOS,
                        "{name} start is the boot time"
                    );
                }
            }

            let resource_keys: BTreeSet<&str> = resource.keys().map(String::as_str).collect();
            if is_process {
                assert!(
                    resource_keys.contains("process.pid"),
                    "{name} process identity"
                );
                assert!(
                    resource_keys.is_subset(&process_attributes),
                    "{name} resource attributes {resource_keys:?}"
                );
            } else {
                assert!(
                    resource.is_empty(),
                    "{name} host resource attributes {resource:?}"
                );
            }
        }
    }
}

/// Scenario: the pipeline output is checked for values the transform
/// computes, not only for shapes.
/// Guarantees: paging counters keep the gopsutil factor of 4096, the process
/// memory ratio becomes a percentage, CPU frequency is a double in Hz with a
/// `cpuN` attribute, connection states use gopsutil spellings, and the
/// per-CPU state set includes `softirq` and `wait`.
#[tokio::test]
async fn compatibility_pipeline_applies_scales_and_value_maps() {
    let output = collector_output().await;
    let value_of = |name: &str, key: &str, value: &str| -> f64 {
        output.by_name[name]
            .iter()
            .flat_map(|(_, metric)| points(metric))
            .find(|point| {
                point
                    .attrs
                    .get(key)
                    .is_some_and(|candidate| candidate == value)
            })
            .unwrap_or_else(|| panic!("{name} {key}={value}"))
            .value
    };

    assert_eq!(
        value_of("system.paging.faults", "type", "major"),
        10.0 * 4096.0
    );
    assert_eq!(
        value_of("system.paging.faults", "type", "minor"),
        990.0 * 4096.0
    );
    // pswpin 1 + pswpout 2 + pgpgin 5 + pgpgout 6, each multiplied by 4096.
    assert_eq!(
        points_sum(&output, "system.paging.operations"),
        14.0 * 4096.0
    );
    let percent: Vec<f64> = output.by_name["process.memory.utilization"]
        .iter()
        .flat_map(|(_, metric)| points(metric))
        .map(|point| point.value)
        .collect();
    let expected = 100.0 * 3.0 * page_size_bytes() as f64 / (1000.0 * 1024.0);
    assert!(percent.iter().all(|value| (value - expected).abs() < 1e-6));

    let frequency = &output.by_name["system.cpu.frequency"][0].1;
    let frequency = points(frequency);
    assert_eq!(frequency.len(), 2);
    assert!(
        frequency
            .iter()
            .all(|point| !point.is_int && point.value == 2_400_000_000.0)
    );
    assert_eq!(
        frequency
            .iter()
            .map(|p| p.attrs["cpu"].as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["cpu0", "cpu1"])
    );

    let states: BTreeSet<String> = output.by_name["system.network.connections"]
        .iter()
        .flat_map(|(_, metric)| points(metric))
        .map(|point| point.attrs["state"].clone())
        .collect();
    assert_eq!(states.len(), 11);
    assert!(states.contains("FIN_WAIT1") && states.contains("CLOSE") && states.contains("LISTEN"));

    let cpu_states: BTreeSet<String> = output.by_name["system.cpu.time"]
        .iter()
        .flat_map(|(_, metric)| points(metric))
        .map(|point| point.attrs["state"].clone())
        .collect();
    assert_eq!(
        cpu_states
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "user",
            "system",
            "idle",
            "interrupt",
            "nice",
            "softirq",
            "steal",
            "wait"
        ])
    );
    assert!(
        output.by_name["system.processes.count"]
            .iter()
            .flat_map(|(_, metric)| points(metric))
            .any(|point| point.attrs["status"] == "zombies" || point.attrs["status"] == "running")
    );
}

fn points_sum(output: &Output, name: &str) -> f64 {
    output.by_name[name]
        .iter()
        .flat_map(|(_, metric)| points(metric))
        .map(|point| point.value)
        .sum()
}

/// Scenario: the mapping file is compared with the Collector metric
/// definitions and the pipeline file.
/// Guarantees: the mapping covers exactly the 51 Collector metrics once, its
/// units and value types agree with the Collector definitions, and every
/// receiver metric name it lists is enabled by the pipeline's receiver.
#[test]
fn mapping_file_agrees_with_the_collector_spec_and_the_pipeline() {
    let spec: serde_json::Value = serde_json::from_str(SPEC).expect("spec");
    let mapping: serde_yaml::Value = serde_yaml::from_str(MAPPING).expect("mapping");
    let compat = load_compat();
    let enabled: BTreeSet<&str> = compat.receiver["metrics"]["enable"]
        .as_array()
        .expect("enable list")
        .iter()
        .map(|name| name.as_str().expect("name"))
        .collect();

    let entries = mapping["metrics"].as_sequence().expect("metrics");
    let mut seen = BTreeSet::new();
    for entry in entries {
        let go = entry["go"].as_str().expect("go name");
        assert!(seen.insert(go), "{go} is mapped twice");
        let definition = &spec["metrics"][go];
        assert!(!definition.is_null(), "{go} is not a Collector metric");
        assert_eq!(
            entry["unit"].as_str(),
            definition["unit"].as_str(),
            "{go} unit"
        );
        assert_eq!(
            entry["type"]["value_type"].as_str(),
            definition["value_type"].as_str(),
            "{go} value type"
        );
        let rust = entry["rust"].as_str().unwrap_or(go);
        assert!(
            enabled.contains(rust),
            "{rust} is not enabled by the pipeline"
        );
        let status = entry["status"].as_str().expect("status");
        match status {
            "same" => assert_eq!(rust, go, "{go} keeps its name"),
            "renamed" => assert_ne!(rust, go, "{go} is renamed"),
            "implemented" => {}
            other => panic!("{go} has unknown status {other}"),
        }
    }
    assert_eq!(seen.len(), 51);
    assert_eq!(enabled.len(), 51);
}
