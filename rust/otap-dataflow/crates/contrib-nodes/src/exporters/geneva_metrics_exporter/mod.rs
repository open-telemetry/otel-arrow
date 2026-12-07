// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Exporter for mapping OTLP metrics to Geneva Metrics protocol version 6 packets.

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = GENEVA_METRICS_EXPORTER_URN,
    target = "otel.exporter.geneva_metrics",
);

mod component_registration;
mod config;
pub mod encoder;
mod metric_export_loop;
pub mod otlp_to_geneva;
mod publishing;

pub use component_registration::{GENEVA_METRICS_EXPORTER, GENEVA_METRICS_EXPORTER_URN};
pub use config::{AuthConfig, Config as ExporterConfig};
pub use metric_export_loop::GenevaMetricsExporter;
pub use otlp_to_geneva::{Config, ScopeAttributes};

#[cfg(test)]
async fn count_polls<F: Future>(future: F) -> (F::Output, usize) {
    let mut future = std::pin::pin!(future);
    let mut polls = 0;
    let output = std::future::poll_fn(|cx| {
        polls += 1;
        future.as_mut().poll(cx)
    })
    .await;
    (output, polls)
}
