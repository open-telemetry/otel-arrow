// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! `set` data expression builders.
//!
//! Produces `SetTransformExpression` for field assignment, equivalent to
//! the OPL `set` operator.

use otel_arrow_contrib_data_engine_expressions::{
    MutableValueExpression, SetTransformExpression, SourceScalarExpression, TransformExpression,
};

use super::scalar::{ScalarExpr, SourceExpr};

/// Build `set <target> = <source>` transform.
///
/// Produces `TransformExpression::Set(SetTransformExpression::new(query_loc, source,
/// MutableValueExpression::Source(target)))`.
///
/// # Example
/// ```
/// use otel_arrow_dfe_query_engine::pipeline::df::{scalar, set, DataExpression};
/// let expr = set::assign(scalar::SourceExpr::field("name"), scalar::ScalarExpr::string("test"));
/// ```
pub fn assign(target: SourceExpr, source: ScalarExpr) -> DataExpression {
    DataExpression::Transform(TransformExpression::Set(SetTransformExpression::new(
        QueryLocation::new_fake(),
        source.into_inner(),
        MutableValueExpression::Source(SourceScalarExpression::new(
            QueryLocation::new_fake(),
            target.into_inner(),
        )),
    )))
}

/// Build `set field = value` (root field assignment).
pub fn root_field(field: &str, value: ScalarExpr) -> DataExpression {
    assign(SourceExpr::field(field), value)
}

/// Build `set attributes["key"] = value`.
pub fn attr(key: &str, value: ScalarExpr) -> DataExpression {
    assign(SourceExpr::attributes(key), value)
}

/// Build `set resource.attributes["key"] = value`.
pub fn resource_attr(key: &str, value: ScalarExpr) -> DataExpression {
    assign(SourceExpr::resource_attributes(key), value)
}

/// Build `set scope.attributes["key"] = value`.
pub fn scope_attr(key: &str, value: ScalarExpr) -> DataExpression {
    assign(SourceExpr::scope_attributes(key), value)
}

// Re-export types
pub use otel_arrow_contrib_data_engine_expressions::{DataExpression, QueryLocation};
