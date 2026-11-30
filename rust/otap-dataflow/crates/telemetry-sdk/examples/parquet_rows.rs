// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Registers and records a Weaver-generated Parquet exporter metric set.

use otel_arrow_dfe_telemetry::metrics::MetricSetHandler;
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use otel_arrow_dfe_telemetry_sdk::entities::{NodeAttributeSet, NodeAttributeSetIdentity};
use otel_arrow_dfe_telemetry_sdk::metrics::exporter_parquet_rows::ParquetExporterRowMetrics;

fn main() {
    let registry = TelemetryRegistryHandle::new();
    let exporter = NodeAttributeSet::new(NodeAttributeSetIdentity {
        core_id: 3,
        deployment_generation: 7,
        node_id: "parquet-out".to_owned(),
        node_type: "exporter".to_owned(),
        node_urn: "urn:otel:exporter:parquet".to_owned(),
        numa_node_id: 0,
        pipeline_group_id: "default".to_owned(),
        pipeline_id: "ingest".to_owned(),
        service_instance_id: "engine-01".to_owned(),
    });

    let mut metrics = ParquetExporterRowMetrics::register(&registry, exporter);
    metrics.written += 2_048;

    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.get_metrics().len(), 1);
    assert_eq!(metrics.descriptor().name, "exporter.parquet.rows");
}
