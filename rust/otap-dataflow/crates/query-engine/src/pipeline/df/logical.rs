// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Logical expression builders for OTAP query pipelines.
//!
//! Produces `LogicalExpression` variants (eq, ne, gt, gte, lt, lte, and, or, not)
//! equivalent to what the OPL parser emits for comparison and boolean expressions.
//!
//! Note: `<` and `<=` are expressed as `NOT(>=)` and `NOT(>)` respectively,
//! matching the OPL parser's approach.

use otel_arrow_contrib_data_engine_expressions::{
    AndLogicalExpression, EqualToLogicalExpression, GreaterThanLogicalExpression,
    GreaterThanOrEqualToLogicalExpression, LogicalExpression, NotLogicalExpression,
    OrLogicalExpression, ScalarExpression, SourceScalarExpression,
};

use super::scalar::{ScalarExpr, SourceExpr};

/// Convert a `SourceExpr` (wrapping `ValueAccessor`) to a `ScalarExpression`.
fn source_to_scalar(source: SourceExpr) -> ScalarExpression {
    ScalarExpression::Source(SourceScalarExpression::new(
        QueryLocation::new_fake(),
        source.0,
    ))
}

/// Build an equality comparison: `left == right`.
#[must_use]
pub fn eq(left: SourceExpr, right: ScalarExpr, case_sensitive: bool) -> LogicalExpression {
    LogicalExpression::EqualTo(EqualToLogicalExpression::new(
        QueryLocation::new_fake(),
        source_to_scalar(left),
        right.0,
        case_sensitive,
    ))
}

/// Build a not-equal comparison: `left != right`.
#[must_use]
pub fn ne(left: SourceExpr, right: ScalarExpr) -> LogicalExpression {
    LogicalExpression::Not(NotLogicalExpression::new(
        QueryLocation::new_fake(),
        LogicalExpression::EqualTo(EqualToLogicalExpression::new(
            QueryLocation::new_fake(),
            source_to_scalar(left),
            right.0,
            true,
        )),
    ))
}

/// Build a greater-than comparison: `left > right`.
#[must_use]
pub fn gt(left: SourceExpr, right: ScalarExpr) -> LogicalExpression {
    LogicalExpression::GreaterThan(GreaterThanLogicalExpression::new(
        QueryLocation::new_fake(),
        source_to_scalar(left),
        right.0,
    ))
}

/// Build a greater-than-or-equal comparison: `left >= right`.
#[must_use]
pub fn gte(left: SourceExpr, right: ScalarExpr) -> LogicalExpression {
    LogicalExpression::GreaterThanOrEqualTo(GreaterThanOrEqualToLogicalExpression::new(
        QueryLocation::new_fake(),
        source_to_scalar(left),
        right.0,
    ))
}

/// Build a less-than comparison: `left < right`.
///
/// Implemented as `NOT(left >= right)` per the OPL parser approach.
#[must_use]
pub fn lt(left: SourceExpr, right: ScalarExpr) -> LogicalExpression {
    LogicalExpression::Not(NotLogicalExpression::new(
        QueryLocation::new_fake(),
        LogicalExpression::GreaterThanOrEqualTo(GreaterThanOrEqualToLogicalExpression::new(
            QueryLocation::new_fake(),
            source_to_scalar(left),
            right.0,
        )),
    ))
}

/// Build a less-than-or-equal comparison: `left <= right`.
///
/// Implemented as `NOT(left > right)` per the OPL parser approach.
#[must_use]
pub fn lte(left: SourceExpr, right: ScalarExpr) -> LogicalExpression {
    LogicalExpression::Not(NotLogicalExpression::new(
        QueryLocation::new_fake(),
        LogicalExpression::GreaterThan(GreaterThanLogicalExpression::new(
            QueryLocation::new_fake(),
            source_to_scalar(left),
            right.0,
        )),
    ))
}

/// Build a logical AND: `left AND right`.
#[must_use]
pub fn and(left: LogicalExpression, right: LogicalExpression) -> LogicalExpression {
    LogicalExpression::And(AndLogicalExpression::new(
        QueryLocation::new_fake(),
        left,
        right,
    ))
}

/// Build a logical OR: `left OR right`.
#[must_use]
pub fn or(left: LogicalExpression, right: LogicalExpression) -> LogicalExpression {
    LogicalExpression::Or(OrLogicalExpression::new(
        QueryLocation::new_fake(),
        left,
        right,
    ))
}

/// Build a logical NOT: `NOT inner`.
#[must_use]
pub fn not(inner: LogicalExpression) -> LogicalExpression {
    LogicalExpression::Not(NotLogicalExpression::new(QueryLocation::new_fake(), inner))
}

// Re-export the QueryLocation we use throughout.
pub use otel_arrow_contrib_data_engine_expressions::QueryLocation;
