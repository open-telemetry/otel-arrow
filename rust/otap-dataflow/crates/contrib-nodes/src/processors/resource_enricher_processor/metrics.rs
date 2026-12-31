// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Metrics for the resource enricher processor.

use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_telemetry::error::Error;
use otel_arrow_dfe_telemetry::instrument::Counter;
use otel_arrow_dfe_telemetry::metrics::MeasurementMetricSet;
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use otel_arrow_dfe_telemetry_macros::{AttributeEnum, attribute_set, metric_set};

/// Result of inspecting one resource.
#[derive(Debug, Clone, Copy, AttributeEnum)]
pub enum LookupOutcome {
    /// A rule was selected and the provider returned a record.
    Hit,
    /// A rule was selected but the provider had no record for the key.
    Miss,
    /// No rule had all of its sources on the resource, so no lookup ran.
    NoRule,
}

/// Bounded lookup outcome.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub struct LookupOutcomeAttributes {
    /// Lookup outcome.
    pub outcome: LookupOutcome,
}

/// Resource lookups grouped by outcome.
#[metric_set(
    name = "processor.resource_enricher",
    measurement_attributes = LookupOutcomeAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct ResourceEnricherLookupMetrics {
    /// Number of resources inspected, by lookup outcome.
    #[metric(unit = "{resource}")]
    pub lookups: Counter<u64>,
}

/// Result of one attribute write from a matched record.
#[derive(Debug, Clone, Copy, AttributeEnum)]
pub enum WriteOutcome {
    /// The destination attribute was absent and was added.
    Written,
    /// The destination attribute existed and was kept (`keep_existing`).
    Kept,
    /// The destination attribute existed and was replaced (`overwrite`).
    Overwritten,
}

/// Bounded attribute write outcome.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub struct WriteOutcomeAttributes {
    /// Write outcome.
    pub outcome: WriteOutcome,
}

/// Attribute writes grouped by outcome.
#[metric_set(
    name = "processor.resource_enricher.attribute",
    measurement_attributes = WriteOutcomeAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct ResourceEnricherWriteMetrics {
    /// Number of attribute writes from matched records, by outcome.
    #[metric(unit = "{attribute}")]
    pub writes: Counter<u64>,
}

/// Per-batch counts, recorded into the metric sets once per batch.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct EnrichStats {
    /// Resources whose lookup returned a record.
    pub hit: u64,
    /// Resources whose lookup returned nothing.
    pub miss: u64,
    /// Resources where no rule applied.
    pub no_rule: u64,
    /// Attributes added.
    pub written: u64,
    /// Attributes kept under `keep_existing`.
    pub kept: u64,
    /// Attributes replaced under `overwrite`.
    pub overwritten: u64,
}

impl EnrichStats {
    /// Whether any attribute is added or replaced.
    #[must_use]
    pub const fn changes_batch(&self) -> bool {
        self.written > 0 || self.overwritten > 0
    }
}

/// Metrics collected by the resource enricher processor.
pub struct ResourceEnricherMetrics {
    lookups: MeasurementMetricSet<ResourceEnricherLookupMetrics>,
    writes: MeasurementMetricSet<ResourceEnricherWriteMetrics>,
}

impl ResourceEnricherMetrics {
    /// Registers the metric sets.
    #[must_use]
    pub fn new(pipeline_ctx: &PipelineContext) -> Self {
        Self {
            lookups: ResourceEnricherLookupMetrics::register(pipeline_ctx),
            writes: ResourceEnricherWriteMetrics::register(pipeline_ctx),
        }
    }

    /// Records one batch's counts. Zero counts are not recorded.
    pub fn record(&mut self, stats: &EnrichStats) {
        for (outcome, n) in [
            (LookupOutcome::Hit, stats.hit),
            (LookupOutcome::Miss, stats.miss),
            (LookupOutcome::NoRule, stats.no_rule),
        ] {
            if n > 0 {
                self.lookups
                    .with(LookupOutcomeAttributes { outcome })
                    .lookups
                    .add(n);
            }
        }
        for (outcome, n) in [
            (WriteOutcome::Written, stats.written),
            (WriteOutcome::Kept, stats.kept),
            (WriteOutcome::Overwritten, stats.overwritten),
        ] {
            if n > 0 {
                self.writes
                    .with(WriteOutcomeAttributes { outcome })
                    .writes
                    .add(n);
            }
        }
    }

    /// Reports both metric sets.
    pub fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), Error> {
        reporter.report_measurement(&mut self.lookups)?;
        reporter.report_measurement(&mut self.writes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_engine::context::ControllerContext;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use std::collections::HashMap;

    /// Scenario: One batch's counts, covering every lookup and write outcome
    /// with distinct values, are recorded and reported.
    /// Guarantees: Lookups export under `processor.resource_enricher` and
    /// writes under `processor.resource_enricher.attribute`, each value under
    /// its stable `outcome` attribute value.
    #[test]
    fn reports_counts_by_outcome() {
        let controller = ControllerContext::new(TelemetryRegistryHandle::new());
        let pipeline_ctx =
            controller.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let mut metrics = ResourceEnricherMetrics::new(&pipeline_ctx);
        let (receiver, mut reporter) = MetricsReporter::create_new_and_receiver(8);

        metrics.record(&EnrichStats {
            hit: 1,
            miss: 2,
            no_rule: 3,
            written: 4,
            kept: 5,
            overwritten: 6,
        });
        metrics.report(&mut reporter).expect("report");

        let mut got = HashMap::new();
        for snapshot in receiver.try_iter() {
            let descriptor = snapshot.descriptor();
            let key = (
                format!("{}.{}", descriptor.name, descriptor.metrics[0].name),
                snapshot
                    .measurement_attribute_value("outcome")
                    .expect("outcome attribute")
                    .to_owned(),
            );
            let _ = got.insert(key, snapshot.get_metrics()[0].to_u64_lossy());
        }
        let lookups = "processor.resource_enricher.lookups";
        let writes = "processor.resource_enricher.attribute.writes";
        let expected: HashMap<(String, String), u64> = [
            (lookups, "hit", 1),
            (lookups, "miss", 2),
            (lookups, "no_rule", 3),
            (writes, "written", 4),
            (writes, "kept", 5),
            (writes, "overwritten", 6),
        ]
        .into_iter()
        .map(|(m, o, n)| ((m.to_owned(), o.to_owned()), n))
        .collect();
        assert_eq!(got, expected);
    }
}
