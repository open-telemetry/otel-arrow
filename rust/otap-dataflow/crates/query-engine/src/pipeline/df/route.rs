// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! `route_to` data expression builder.
//!
//! Produces `OutputDataExpression::NamedSink(...)` equivalent to the OPL
//! `route_to` operator.

use otel_arrow_contrib_data_engine_expressions::{
    DataExpression, OutputDataExpression, OutputExpression, StringScalarExpression,
};

/// Build `route_to "name"` expression.
///
/// Equivalent to the OPL `route_to "name"` operator.
/// Produces an `OutputDataExpression::NamedSink(...)` that routes
/// the OTAP batch to a named sink/router destination.
pub fn to_sink(name: &str) -> DataExpression {
    DataExpression::Output(OutputDataExpression::new(
        QueryLocation::new_fake(),
        OutputExpression::NamedSink(StringScalarExpression::new(QueryLocation::new_fake(), name)),
    ))
}

// Re-export the QueryLocation we use throughout.
pub use otel_arrow_contrib_data_engine_expressions::QueryLocation;
