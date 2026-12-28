// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Match the dashboard's explicit telemetry reads against the hand-maintained
//! catalog. Inspect the modules actually served by the candidate, without a JS
//! runtime. Dynamic lookups and UI computations still require human review.
use anyhow::{Result, ensure};
use otel_arrow_dfe_conformance_model::ui::Inputs;
use regex::Regex;
use std::collections::BTreeSet;

// Follow the enclosing set iteration rather than guessing the set from
// the metric name. A metric can exist in both an engine and a pipeline.
fn scope(module: &str, prefix: &str, read: &str) -> Option<&'static str> {
    for (field, name) in [
        ("runtime", "pipeline.runtime_control"),
        ("completion", "pipeline.completion"),
        ("deltas", "pipeline"),
    ] {
        if read.starts_with(field) {
            return Some(name);
        }
    }
    let iterations: &[(&str, &str)] = match module {
        "selectors-ui.js" => return Some("pipeline"),
        "main.js" | "engine-metrics.js" => &[
            ("pipelineSets.forEach", "pipeline"),
            ("engineSets.forEach", "engine"),
            ("runtimeSets.forEach", "tokio.runtime"),
        ],
        "charts-controller.js" => &[
            ("summarizeChannelSenderMetrics", "channel.sender"),
            ("summarizeChannelReceiverMetrics", "channel.receiver"),
        ],
        _ => return None,
    };
    iterations
        .iter()
        .filter_map(|(marker, name)| prefix.rfind(marker).map(|at| (at, *name)))
        .max()
        .map(|(_, name)| name)
}

/// Collect every unmatched read so an author can fix a whole module in one pass.
#[derive(Default)]
pub(super) struct Readers {
    missing: BTreeSet<String>,
    metrics: BTreeSet<String>,
}

impl Readers {
    pub(super) fn inspect(&mut self, path: &str, js: &str, inputs: &Inputs) -> Result<()> {
        let module = path.rsplit('/').next().unwrap_or(path);
        let events = &inputs.events;
        let mut check = |kind: &str, name: &str, known: bool| {
            if !known {
                let _ = self.missing.insert(format!("{module} {kind} '{name}'"));
            }
        };

        // Match explicit set selections separately from metric comparisons.
        let sets = Regex::new(r#"\b(?:set|ms)\.name\s*[!=]==?\s*["']([^"']+)["']"#)?;
        for read in sets.captures_iter(js) {
            check("set", &read[1], inputs.has_set(&read[1]));
        }
        let metric = Regex::new(
            r#"(?:\btypeof\s+)?(?:\b(?:metric|m)\.name\s*[!=]==?\s*|\bfindMetric\([^,]+,\s*|\b(?:deltas|cumulative|runtimeGauges|runtimeCounters|completionGauges|completionCounters)\[)["']([^"']+)["']"#,
        )?;
        let mut record = |name: &str, set: Option<&str>| {
            check("metric", name, inputs.has_metric(set, name));
            let _ = self.metrics.insert(name.to_owned());
        };
        for read in metric.captures_iter(js) {
            if read[0].starts_with("typeof") {
                continue; // A JS type guard does not select a metric.
            }
            let name = &read[1];
            let set = scope(
                module,
                &js[..read.get(0).expect("regex match").start()],
                &read[0],
            );
            record(name, set);
        }

        // Channel counters are switch cases and delta lists. The compatibility
        // branches stay readable by older dashboards but earn no live credit.
        if matches!(module, "charts-controller.js" | "polling-controller.js") {
            let channel = Regex::new(r#"(?m)^\s*(?:case\s+)?["']([\w.]+)["'][:,]"#)?;
            for read in channel.captures_iter(js) {
                match &read[1] {
                    "send.count" | "send.error_full" | "send.error_closed" | "recv.count"
                    | "recv.error_empty" | "recv.error_closed" => (),
                    name => record(
                        name,
                        scope(
                            module,
                            &js[..read.get(0).expect("regex match").start()],
                            name,
                        ),
                    ),
                }
            }
        }
        if module == "main.js" {
            // The control card uses these initialized keys for dynamic lookup.
            let control = Regex::new(r#"(?m)^\s*["']([\w.]+)["']:\s*0,"#)?;
            for read in control.captures_iter(js) {
                record(&read[1], None);
            }
        }

        let attrs = Regex::new(r#"\b(?:attrs|\w+Attrs)(?:\?\.)?(?:\[["']([^"']+)["']\]|\.(\w+))"#)?;
        for read in attrs.captures_iter(js) {
            if read[0].starts_with("measurementAttrs.") {
                continue; // Array of label pairs, not a metric attribute map.
            }
            let (_, [key]) = read.extract();
            match key {
                // UI-local key and older pipeline identity spellings.
                "ui.pipeline.key"
                | "pipeline_id"
                | "pipeline_group_id"
                | "otelcol.pipeline.id"
                | "otelcol.pipeline_group.id" => (),
                _ => check("dimension", key, inputs.has_dimension(key)),
            }
        }
        if module == "charts-controller.js" {
            let filter =
                Regex::new(r#"\battrs(?:\.(\w+)|\[['"]([^'"]+)['"]\])\s*===\s*["']([^"']+)["']"#)?;
            for read in filter.captures_iter(js) {
                let (_, [key, value]) = read.extract();
                let prefix = &js[..read.get(0).expect("regex match").start()];
                let metric = prefix
                    .rsplit_once("case ")
                    .and_then(|(_, tail)| tail.split(['"', '\'']).nth(1))
                    .unwrap_or_default();
                let set = scope(module, prefix, metric).unwrap_or_default();
                check(
                    "series",
                    &format!("{set}.{metric} {key}={value}"),
                    inputs.has_filter(set, metric, key, value),
                );
            }
        }
        let condition = Regex::new(r#"\bfindStatusCondition\([^,]+,\s*["']([^"']+)["']"#)?;
        for read in condition.captures_iter(js) {
            check(
                "condition",
                &read[1],
                events.conditions.values().any(|s| s == &read[1]),
            );
        }
        let kind = Regex::new(r#"["'](\w+)["']\s+in\s+rawType\b"#)?;
        for read in kind.captures_iter(js) {
            check(
                "event kind",
                &read[1],
                events.kinds.values().any(|s| s == &read[1]),
            );
        }
        if module == "logs-controller.js" {
            check(
                "resync cursor",
                &events.lag_cursor,
                Regex::new(&format!(r"\bmsg\.{}\b", regex::escape(&events.lag_cursor)))?
                    .is_match(js),
            );
            let field = Regex::new(r#"\bentry\.(\w+)"#)?;
            for read in field.captures_iter(js) {
                check(
                    "log field",
                    &read[1],
                    events.log_fields.values().any(|s| s == &read[1]),
                );
            }
            let named = Regex::new(r#"\bentry\.event_name\s*[!=]==?\s*["']([^"']+)["']"#)?;
            for read in named.captures_iter(js) {
                check(
                    "named event",
                    &read[1],
                    events.named_logs.iter().any(|s| s == &read[1]),
                );
            }
        }
        Ok(())
    }

    /// A catalog full of stale names must not pass after a reader is removed.
    pub(super) fn finish(mut self, inputs: &Inputs) -> Result<()> {
        for metric in inputs.metric_names() {
            if !self.metrics.contains(metric) {
                let _ = self
                    .missing
                    .insert(format!("no explicit reader for metric '{metric}'"));
            }
        }
        ensure!(
            self.missing.is_empty(),
            "telemetry-signals.yaml differs from dashboard readers: {}",
            self.missing.into_iter().collect::<Vec<_>>().join(", ")
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_conformance_model::ui::SIGNAL_CATALOG;

    /// Scenario: A shipped UI module reads a signal or selector absent from the catalog.
    /// Guarantees: Required Rust tests cover every first-party module and literal channel filters.
    #[test]
    fn shipped_readers_match_catalog() -> Result<()> {
        let inputs = Inputs::parse(SIGNAL_CATALOG)?;
        let mut readers = Readers::default();
        for file in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../admin/ui/js"))? {
            let path = file?.path();
            if path.extension().is_some_and(|ext| ext == "js") {
                readers.inspect(
                    &path.to_string_lossy().replace('\\', "/"),
                    &std::fs::read_to_string(&path)?,
                    &inputs,
                )?;
            }
        }
        readers.finish(&inputs)?;
        let mut readers = Readers::default();
        let js = include_str!("../../../admin/ui/js/charts-controller.js")
            .replace("\"success\"", "\"unknown\"");
        readers.inspect("charts-controller.js", &js, &inputs)?;
        assert!(
            readers
                .missing
                .iter()
                .any(|m| m.contains("outcome=unknown"))
        );
        readers.inspect("graph-model.js", "displayAttrs['unlisted.id']", &inputs)?;
        assert!(readers.missing.iter().any(|m| m.contains("unlisted.id")));
        Ok(())
    }

    /// Scenario: an engine card reads a new name, or a name available only on another set.
    /// Guarantees: a passing live sample for the old metric cannot cover either edit.
    #[test]
    fn changed_engine_card_needs_a_matching_metric() -> Result<()> {
        let inputs = Inputs::parse(SIGNAL_CATALOG)?;
        let js = include_str!("../../../admin/ui/js/engine-metrics.js");
        let mut readers = Readers::default();
        readers.inspect("main.js", r#"typeof metric.name === "string""#, &inputs)?;
        readers.inspect("engine-metrics.js", js, &inputs)?;
        assert!(readers.missing.is_empty());
        for name in ["cpu.utilization.renamed", "cpu.time", "uptime"] {
            let changed = js.replace("cpu.utilization", name);
            readers.inspect("engine-metrics.js", &changed, &inputs)?;
            assert!(
                readers
                    .missing
                    .contains(&format!("engine-metrics.js metric '{name}'"))
            );
        }
        Ok(())
    }

    /// Scenario: a reader adds dimensions, status and log dependencies without updating YAML.
    /// Guarantees: diagnostics name every unknown literal and exclude compatibility counters.
    #[test]
    fn explicit_reads_must_be_declared() -> Result<()> {
        let inputs = Inputs::parse(SIGNAL_CATALOG)?;
        let mut readers = Readers::default();
        readers.inspect(
            "charts-controller.js",
            r#"case "send.count":
        case "new.counter":
        attrs["new.key"]; set.name === "other.set";"#,
            &inputs,
        )?;
        readers.inspect(
            "logs-controller.js",
            r#"
          entry.event_name === "new.log"; entry.new_field; msg.lag_before_seq;
          findStatusCondition(status.conditions, "NewCondition");
          if ("NewKind" in rawType) {}
        "#,
            &inputs,
        )?;
        let error = readers.finish(&inputs).unwrap_err().to_string();
        for name in [
            "new.counter",
            "new.key",
            "other.set",
            "new.log",
            "new_field",
            "NewCondition",
            "NewKind",
        ] {
            assert!(error.contains(name), "{error}");
        }
        assert!(!error.contains("send.count"));
        assert!(error.contains("no explicit reader for metric 'memory.rss'"));
        Ok(())
    }
}
