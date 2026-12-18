// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Conditional branch and fork data expression builders.
//!
//! Both produce `BranchDataExpression`, but with different `is_conditional`
//! flags:
//! - `if_else` uses `is_conditional = true` (first matching branch wins)
//! - `fork` uses `is_conditional = false` (all branches execute)

use otel_arrow_contrib_data_engine_expressions::{
    BranchDataExpression, DataExpression, DataExpressionBranch, LogicalExpression,
};

/// A conditional branch definition.
pub struct BranchDef {
    /// Optional condition. `None` means this is a default/fallback branch.
    pub condition: Option<LogicalExpression>,
    /// Pipeline expressions to execute in this branch.
    pub expressions: Vec<DataExpression>,
}

/// Build a conditional branch expression (`if`/`else if`/`else` chain).
///
/// Equivalent to the OPL `if (condition) { ... } else if (condition) { ... } else { ... }`
/// operator. Produces a `BranchDataExpression` with `is_conditional = true`.
///
/// Each branch has a condition (except the final optional `else` branch).
/// The first branch whose condition evaluates to true is executed.
///
/// # Arguments
/// * `branches` - A sequence of branch definitions. The last branch may have
///   `condition = None` to act as an `else` fallback.
pub fn if_else(branches: Vec<BranchDef>) -> DataExpression {
    let mut branch_expr = BranchDataExpression::new(QueryLocation::new_fake(), true);

    for branch in branches {
        branch_expr = branch_expr.with_branch(DataExpressionBranch::new(
            QueryLocation::new_fake(),
            branch.condition,
            branch.expressions,
        ));
    }

    DataExpression::Branch(branch_expr)
}

/// Build a fork expression (parallel unconditional branches).
///
/// Equivalent to the OPL `fork { ... } { ... } { ... }` operator.
/// Produces a `BranchDataExpression` with `is_conditional = false`.
///
/// Each branch executes on all input records (no condition is evaluated).
/// The outputs of all branches are concatenated.
///
/// # Arguments
/// * `branches` - A sequence of expression lists, one per fork branch.
pub fn fork(branches: Vec<Vec<DataExpression>>) -> DataExpression {
    let mut branch_expr = BranchDataExpression::new(QueryLocation::new_fake(), false);

    for expressions in branches {
        branch_expr = branch_expr.with_branch(DataExpressionBranch::new(
            QueryLocation::new_fake(),
            None,
            expressions,
        ));
    }

    DataExpression::Branch(branch_expr)
}

// Re-export the QueryLocation we use throughout.
pub use otel_arrow_contrib_data_engine_expressions::QueryLocation;
