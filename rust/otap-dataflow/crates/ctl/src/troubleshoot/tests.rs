// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Scenario tests for the troubleshoot describe, filter, and diagnosis helpers.
//!
//! The tests in this module document the behavior expected from client-side
//! troubleshooting evidence: filters must preserve metadata, describe helpers
//! must normalize status consistently, and diagnosis heuristics must produce
//! stable findings that are useful to CLI users, the TUI, and automation.

use super::*;
use serde_json::json;
use std::collections::BTreeMap;

fn sample_event(name: &str) -> NormalizedEvent {
    NormalizedEvent {
        time: "2026-01-01T00:00:00Z".to_string(),
        kind: NormalizedEventKind::Error,
        name: name.to_string(),
        pipeline_group_id: "group-a".to_string(),
        pipeline_id: "pipeline-a".to_string(),
        core_id: 1,
        deployment_generation: Some(7),
        node_id: Some("receiver".to_string()),
        node_kind: Some("receiver".to_string()),
        message: Some("message".to_string()),
        detail: Some("detail".to_string()),
        record: None,
    }
}

/// Scenario: event filtering is applied to one normalized runtime event.
/// Guarantees: scope, kind, node, and substring matching all participate in the
/// filter decision.
#[test]
fn event_filter_matches_scope_kind_and_contains() {
    let event = sample_event("DrainDeadlineReached");
    let filters = EventFilters {
        kinds: vec![NormalizedEventKind::Error],
        pipeline_group_id: Some("group-a".to_string()),
        pipeline_id: Some("pipeline-a".to_string()),
        node_id: Some("receiver".to_string()),
        contains: Some("deadline".to_string()),
    };

    assert!(filter::event_matches(&event, &filters));
}

/// Scenario: retained admin logs are filtered by level, target, event name, and
/// scoped context attributes.
/// Guarantees: client-side log filtering preserves only entries that satisfy
/// every requested filter clause.
#[test]
fn log_filter_matches_context_attributes_and_contains() {
    let response = otel_arrow_dfe_admin_api::telemetry::LogsResponse {
        oldest_seq: Some(1),
        newest_seq: Some(1),
        next_seq: 2,
        truncated_before_seq: None,
        dropped_on_ingest: 0,
        dropped_on_retention: 0,
        retained_bytes: 32,
        logs: vec![otel_arrow_dfe_admin_api::telemetry::LogEntry {
            seq: 1,
            timestamp: "2026-01-01T00:00:00Z".to_string(),
            level: "WARN".to_string(),
            target: "controller".to_string(),
            event_name: "controller.pipeline_runtime_failed".to_string(),
            file: None,
            line: None,
            rendered: "channel is closed and the message could not be sent".to_string(),
            contexts: vec![otel_arrow_dfe_admin_api::telemetry::ResolvedLogContext {
                entity_key: "EntityKey(1)".to_string(),
                schema_name: Some("node".to_string()),
                attributes: BTreeMap::from([
                    (
                        "pipeline_group.id".to_string(),
                        otel_arrow_dfe_admin_api::telemetry::AttributeValue::String(
                            "group-a".to_string(),
                        ),
                    ),
                    (
                        "pipeline.id".to_string(),
                        otel_arrow_dfe_admin_api::telemetry::AttributeValue::String(
                            "pipeline-a".to_string(),
                        ),
                    ),
                    (
                        "node.id".to_string(),
                        otel_arrow_dfe_admin_api::telemetry::AttributeValue::String(
                            "receiver".to_string(),
                        ),
                    ),
                ]),
            }],
        }],
    };
    let filtered = filter_logs(
        &response,
        &LogFilters {
            level: Some("warn".to_string()),
            target: Some("control".to_string()),
            event: Some("runtime_failed".to_string()),
            pipeline_group_id: Some("group-a".to_string()),
            pipeline_id: Some("pipeline-a".to_string()),
            node_id: Some("receiver".to_string()),
            contains: Some("closed".to_string()),
        },
    );

    assert_eq!(filtered.logs.len(), 1);
}

/// Scenario: one metric set names its pipeline group `pipeline_group.id`, and another one
/// still names it `pipeline.group.id`.
/// Guarantees: the group filter matches both keys and leaves out other groups.
#[test]
fn metrics_group_filter_matches_both_keys() {
    let set = |name: &str, key: &str, group: &str| {
        serde_json::json!({
            "name": name, "brief": "", "attributes": { key: { "String": group } },
            "metrics": [{
                "name": "items", "unit": "{item}", "brief": "", "instrument": "counter",
                "temporality": "delta", "value_type": "u64", "attributes": {}, "value": 1
            }]
        })
    };
    let response: otel_arrow_dfe_admin_api::telemetry::MetricsResponse =
        serde_json::from_value(serde_json::json!({
            "timestamp": "2026-01-01T00:00:00Z",
            "metric_sets": [
                set("pipeline", "pipeline_group.id", "group-a"),
                set("flow.input", "pipeline.group.id", "group-a"),
                set("pipeline", "pipeline_group.id", "group-b"),
                set("flow.input", "pipeline.group.id", "group-b")
            ]
        }))
        .expect("metrics");

    let filtered = filter_metrics_full(
        &response,
        &MetricsFilters {
            pipeline_group_id: Some("group-a".to_string()),
            ..MetricsFilters::default()
        },
    );

    let names: Vec<_> = filtered.metric_sets.iter().map(|set| &set.name).collect();
    assert_eq!(names, ["pipeline", "flow.input"]);
}

/// Scenario: compact metrics are filtered by metric-set identity, metric name,
/// and scoped attributes.
/// Guarantees: unrelated metrics are pruned while matching scoped metrics stay
/// available to downstream diagnosis and rendering code.
#[test]
fn metrics_filters_prune_sets_and_metric_names() {
    let response = otel_arrow_dfe_admin_api::telemetry::CompactMetricsResponse {
        timestamp: "2026-01-01T00:00:00Z".to_string(),
        metric_sets: vec![otel_arrow_dfe_admin_api::telemetry::MetricSet {
            name: "engine.pipeline".to_string(),
            attributes: BTreeMap::from([
                (
                    "pipeline_group.id".to_string(),
                    otel_arrow_dfe_admin_api::telemetry::AttributeValue::String(
                        "group-a".to_string(),
                    ),
                ),
                (
                    "pipeline.id".to_string(),
                    otel_arrow_dfe_admin_api::telemetry::AttributeValue::String(
                        "pipeline-a".to_string(),
                    ),
                ),
                (
                    "node.id".to_string(),
                    otel_arrow_dfe_admin_api::telemetry::AttributeValue::String(
                        "receiver".to_string(),
                    ),
                ),
            ]),
            data_point_attributes: BTreeMap::from([(
                "signal".to_string(),
                otel_arrow_dfe_admin_api::telemetry::AttributeValue::String("logs".to_string()),
            )]),
            metrics: BTreeMap::from([
                (
                    "pending.sends".to_string(),
                    otel_arrow_dfe_admin_api::telemetry::MetricValue::U64(4),
                ),
                (
                    "processed".to_string(),
                    otel_arrow_dfe_admin_api::telemetry::MetricValue::U64(9),
                ),
            ]),
        }],
    };

    let filtered = filter_metrics_compact(
        &response,
        &MetricsFilters {
            metric_sets: vec!["engine.pipeline".to_string()],
            metric_names: vec!["pending.sends".to_string()],
            pipeline_group_id: Some("group-a".to_string()),
            pipeline_id: Some("pipeline-a".to_string()),
            core_id: None,
            node_id: Some("receiver".to_string()),
        },
    );

    assert_eq!(filtered.metric_sets.len(), 1);
    assert_eq!(filtered.metric_sets[0].metrics.len(), 1);
    assert_eq!(
        filtered.metric_sets[0].data_point_attributes,
        BTreeMap::from([(
            "signal".to_string(),
            otel_arrow_dfe_admin_api::telemetry::AttributeValue::String("logs".to_string()),
        )])
    );
    assert!(
        filtered.metric_sets[0]
            .metrics
            .contains_key("pending.sends")
    );
}

/// Scenario: full metrics hold a channel set whose points name two nodes, and the
/// set of an extension that has the same name as one of them.
/// Guarantees: the node filter keeps only the points of that node, and does not
/// return the extension.
#[test]
fn metrics_node_filter_matches_data_points() {
    let point = |node: &str, value: u64| {
        serde_json::json!({
            "name": "messages", "unit": "{message}", "brief": "", "instrument": "counter",
            "temporality": "delta", "value_type": "u64",
            "attributes": { "node.id": { "String": node }, "port.id": { "String": "default" } },
            "value": value
        })
    };
    let mut started = point("unused", 1);
    started["attributes"] = serde_json::json!({});
    let response: otel_arrow_dfe_admin_api::telemetry::MetricsResponse =
        serde_json::from_value(serde_json::json!({
            "timestamp": "2026-01-01T00:00:00Z",
            "metric_sets": [
                {
                    "name": "channel.sender",
                    "brief": "",
                    "attributes": { "channel.id": { "String": "gen:default" } },
                    "metrics": [point("auth", 3), point("filter", 4)]
                },
                {
                    "name": "extension.lifecycle",
                    "brief": "",
                    "attributes": { "extension.id": { "String": "auth" } },
                    "metrics": [started]
                }
            ]
        }))
        .expect("metrics");

    let filtered = filter_metrics_full(
        &response,
        &MetricsFilters {
            node_id: Some("auth".to_string()),
            ..MetricsFilters::default()
        },
    );

    assert_eq!(filtered.metric_sets.len(), 1);
    assert_eq!(filtered.metric_sets[0].name, "channel.sender");
    assert_eq!(filtered.metric_sets[0].metrics.len(), 1);
    assert_eq!(
        filtered.metric_sets[0].metrics[0].value,
        otel_arrow_dfe_admin_api::telemetry::MetricValue::U64(3)
    );
}

/// Scenario: a node and an extension are both named `auth`, another node is named
/// `extension:auth`, and each control channel names its owner in its id.
/// Guarantees: the node filter returns the control channel of the node, in the full and
/// the compact shape, and never the one of the extension or of another node.
#[test]
fn metrics_node_filter_matches_control_channel() {
    let channel = |id: &str, point: serde_json::Value, full: bool| {
        let metrics = if full {
            serde_json::json!([{
                "name": "capacity", "unit": "{message}", "brief": "", "instrument": "gauge",
                "value_type": "u64", "attributes": point, "value": 256
            }])
        } else {
            serde_json::json!({ "capacity": 256 })
        };
        serde_json::json!({
            "name": "channel", "brief": "",
            "attributes": { "channel.id": { "String": id } },
            "data_point_attributes": if full { serde_json::json!({}) } else { point },
            "metrics": metrics
        })
    };
    let response = |full: bool| {
        let extension = serde_json::json!({ "pipeline_extension.id": { "String": "auth" } });
        serde_json::json!({
            "timestamp": "2026-01-01T00:00:00Z",
            "metric_sets": [
                channel("node:auth:control", serde_json::json!({}), full),
                channel("extension:auth:control", extension, full),
                channel("node:extension:auth:control", serde_json::json!({}), full)
            ]
        })
    };
    let full = serde_json::from_value(response(true)).expect("full metrics");
    let compact = serde_json::from_value(response(false)).expect("compact metrics");

    for (node, expected) in [
        ("auth", vec!["node:auth:control"]),
        ("extension:auth", vec!["node:extension:auth:control"]),
    ] {
        let filters = MetricsFilters {
            node_id: Some(node.to_string()),
            ..MetricsFilters::default()
        };
        let full_ids: Vec<_> = filter_metrics_full(&full, &filters)
            .metric_sets
            .iter()
            .map(|set| set.attributes["channel.id"].clone())
            .collect();
        let compact_ids: Vec<_> = filter_metrics_compact(&compact, &filters)
            .metric_sets
            .iter()
            .map(|set| set.attributes["channel.id"].clone())
            .collect();
        let expected: Vec<_> = expected
            .into_iter()
            .map(|id| otel_arrow_dfe_admin_api::telemetry::AttributeValue::String(id.to_string()))
            .collect();
        assert_eq!(full_ids, expected, "full metrics of node {node}");
        assert_eq!(compact_ids, expected, "compact metrics of node {node}");
    }
}

/// Scenario: group shutdown diagnosis sees known buffered-send and blocked-drop
/// signatures in logs and metrics.
/// Guarantees: the diagnosis report surfaces both findings so operators can
/// distinguish between channel backlog and topic-forward drops.
#[test]
fn diagnosis_surfaces_drain_deadline_and_drop_signatures() {
    let report = diagnose_group_shutdown(
        &otel_arrow_dfe_admin_api::groups::Status {
            generated_at: "2026-01-01T00:00:00Z".to_string(),
            pipelines: BTreeMap::new(),
        },
        &otel_arrow_dfe_admin_api::telemetry::LogsResponse {
            oldest_seq: Some(1),
            newest_seq: Some(2),
            next_seq: 3,
            truncated_before_seq: None,
            dropped_on_ingest: 0,
            dropped_on_retention: 0,
            retained_bytes: 32,
            logs: vec![otel_arrow_dfe_admin_api::telemetry::LogEntry {
                seq: 2,
                timestamp: "2026-01-01T00:00:01Z".to_string(),
                level: "ERROR".to_string(),
                target: "topic_receiver".to_string(),
                event_name: "topic_receiver.drain_ingress_drop_pending_forward".to_string(),
                file: None,
                line: None,
                rendered: "blocked pending forward".to_string(),
                contexts: vec![],
            }],
        },
        &otel_arrow_dfe_admin_api::telemetry::CompactMetricsResponse {
            timestamp: "2026-01-01T00:00:00Z".to_string(),
            metric_sets: vec![otel_arrow_dfe_admin_api::telemetry::MetricSet {
                name: "engine.pipeline".to_string(),
                attributes: BTreeMap::new(),
                data_point_attributes: BTreeMap::new(),
                metrics: BTreeMap::from([(
                    "pending.sends".to_string(),
                    otel_arrow_dfe_admin_api::telemetry::MetricValue::U64(1),
                )]),
            }],
        },
    );

    assert!(
        report
            .findings
            .iter()
            .any(|finding| finding.code == "blocked_pending_forward_drop")
    );
    assert!(
        report
            .findings
            .iter()
            .any(|finding| finding.code == "pending_sends_buffered")
    );
}

/// Scenario: a logged observed event is normalized into the shared event model.
/// Guarantees: the structured log record is preserved so downstream renderers
/// and filters can still inspect the original payload.
#[test]
fn normalized_log_event_preserves_record() {
    let event = extract_events_from_pipeline_status(
        "group-a",
        "pipeline-a",
        &otel_arrow_dfe_admin_api::pipelines::Status {
            conditions: vec![],
            total_cores: 1,
            running_cores: 1,
            cores: BTreeMap::from([(
                0,
                serde_json::from_value(json!({
                    "phase": "running",
                    "lastHeartbeatTime": "2026-01-01T00:00:00Z",
                    "conditions": [],
                    "deletePending": false,
                    "recentEvents": [{
                        "Log": {
                            "time": "2026-01-01T00:00:00Z",
                            "record": { "message": "hello" }
                        }
                    }]
                }))
                .expect("core status"),
            )]),
            instances: None,
            active_generation: None,
            serving_generations: None,
            rollout: None,
        },
        None,
    );

    assert_eq!(event[0].kind, NormalizedEventKind::Log);
    assert_eq!(event[0].record, Some(json!({"message": "hello"})));
}
