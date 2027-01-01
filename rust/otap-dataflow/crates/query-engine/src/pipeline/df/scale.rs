// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! `scale_metric` data expression builder.
//!
//! Produces `ScaleTransformExpression` equivalent to the OPL
//! `scale_metric` operator.

use otel_arrow_contrib_data_engine_expressions::{ScaleTransformExpression, TransformExpression};

/// Build `scale_metric <multiplier>` expression.
///
/// Equivalent to the OPL `scale_metric <multiplier> "unit"` operator.
/// Produces a `TransformExpression::Scale(...)` that scales metric values
/// by the given multiplier, optionally with a unit conversion string.
///
/// # Arguments
/// * `multiplier` - The multiplier factor (must be finite and greater than zero)
/// * `unit` - Optional unit string (e.g. `"ms"`, `"s"`)
pub fn metric(multiplier: f64, unit: Option<&str>) -> DataExpression {
    DataExpression::Transform(TransformExpression::Scale(ScaleTransformExpression::new(
        QueryLocation::new_fake(),
        multiplier,
        unit.map(String::from),
    )))
}

// Re-export types
pub use otel_arrow_contrib_data_engine_expressions::{DataExpression, QueryLocation};
