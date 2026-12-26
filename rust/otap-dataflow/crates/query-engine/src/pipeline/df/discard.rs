// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! `where` and `drop` data expression builders.
//!
//! Both produce `DiscardDataExpression`:
//! - `where` has a predicate wrapped in `Not` (rows that pass are discarded)
//! - `drop` has no predicate (all rows are discarded)

use otel_arrow_contrib_data_engine_expressions::{
    DiscardDataExpression, LogicalExpression, NotLogicalExpression,
};

/// Build `where <predicate>` expression.
///
/// Equivalent to the OPL `where <predicate>` operator.
/// Produces a `DiscardDataExpression` with a `Not(predicate)` -- rows that
/// pass the predicate are discarded.
pub fn where_(predicate: LogicalExpression) -> DataExpression {
    let discard = DiscardDataExpression::new(QueryLocation::new_fake()).with_predicate(
        LogicalExpression::Not(NotLogicalExpression::new(
            QueryLocation::new_fake(),
            predicate,
        )),
    );
    DataExpression::Discard(discard)
}

/// Build `drop` expression -- discard with no predicate (reject all).
///
/// Equivalent to the OPL `drop` operator. Produces a `DiscardDataExpression`
/// with no predicate, which the planner interprets as "reject all rows".
pub fn drop_all() -> DataExpression {
    DataExpression::Discard(DiscardDataExpression::new(QueryLocation::new_fake()))
}

// Re-export types
pub use otel_arrow_contrib_data_engine_expressions::{DataExpression, QueryLocation};
