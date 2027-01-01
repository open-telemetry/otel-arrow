// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! `remove` data expression builder.
//!
//! Produces `ReduceMapTransformExpression::Remove(...)` equivalent to the
//! OPL `remove` operator.

use otel_arrow_contrib_data_engine_expressions::{
    MapSelectionExpression, MapSelector, MutableValueExpression, ReduceMapTransformExpression,
    SourceScalarExpression, TransformExpression, ValueAccessor,
};

/// Build `remove <selectors...>` expression.
///
/// Equivalent to the OPL `remove attributes["x"], attributes["y"], ...` operator.
/// Produces a `TransformExpression::ReduceMap(ReduceMapTransformExpression::Remove(...))`
/// that removes the specified keys from the map identified by the source accessor.
pub fn keys(selectors: Vec<ValueAccessor>) -> DataExpression {
    DataExpression::Transform(TransformExpression::ReduceMap(
        ReduceMapTransformExpression::Remove(MapSelectionExpression::new_with_selectors(
            QueryLocation::new_fake(),
            MutableValueExpression::Source(SourceScalarExpression::new(
                QueryLocation::new_fake(),
                ValueAccessor::new(),
            )),
            selectors
                .into_iter()
                .map(MapSelector::ValueAccessor)
                .collect(),
        )),
    ))
}

// Re-export types
pub use otel_arrow_contrib_data_engine_expressions::{DataExpression, QueryLocation};
