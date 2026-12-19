// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Declarative (DataFusion- and SQL-style) query builders for the OTAP query engine.
//!
//! This module provides a programmatic way to construct pipeline expressions
//! without parsing OPL, KQL, or OTTL strings. The builders produce the same
//! `PipelineExpression` AST that parsers emit, so the built expressions work
//! with the existing `Pipeline::try_new()` execution path.
//!
//! # Quick start
//!
//! ```no_run
//! use otel_arrow_dfe_query_engine::pipeline::df::{Query, scalar, logical, discard, set};
//! use otel_arrow_contrib_data_engine_expressions::{DataExpression, LogicalExpression, ScalarExpression};
//!
//! // Simple filter pipeline
//! let predicate = logical::eq(
//!     scalar::SourceExpr::field("severity_text"),
//!     scalar::ScalarExpr::string("ERROR"),
//!     true,
//! );
//! let expr: DataExpression = discard::where_(predicate);
//!
//! // Query with chained operators
//! let query = Query::new()
//!     .source_signal("logs")
//!     .where_(logical::eq(
//!         scalar::SourceExpr::field("severity_text"),
//!         scalar::ScalarExpr::string("ERROR"),
//!         true,
//!     ));
//!
//! // let pipeline_expr = query.build()?;
//! // let pipeline = otel_arrow_dfe_query_engine::pipeline::Pipeline::try_new(pipeline_expr)?;
//! ```
//!
//! # Module structure
//!
//! - `scalar` -- literal values (`string`, `integer`, `double`, `boolean`, `null`)
//!   and source accessors (`SourceExpr`) for LHS of set/where expressions.
//! - `logical` -- comparison operators (`eq`, `ne`, `gt`, `gte`, `lt`, `lte`)
//!   and boolean operators (`and`, `or`, `not`).
//! - `discard` -- `where` and `drop` data expressions.
//! - `set` -- `SetTransformExpression` for field assignment (`set`, `set_attr`, etc.).
//! - `remove` -- `ReduceMapTransformExpression::Remove` for key removal.
//! - `rename` -- `RenameMapKeysTransformExpression` for key renaming.
//! - `scale` -- `ScaleTransformExpression` for metric scaling.
//! - `route` -- `OutputDataExpression` for routing to named sinks.
//! - `branch` -- conditional (`if`/`else`) and fork branches.
//! - `apply` -- nested pipeline functions.
//! - `pipeline` -- `PipelineExpression::Builder` for assembling expressions.
//! - `builder` -- high-level `Query` struct with chained operator methods.

pub mod apply;
pub mod branch;
pub mod builder;
pub mod discard;
pub mod logical;
pub mod pipeline;
pub mod remove;
pub mod rename;
pub mod route;
pub mod scalar;
pub mod scale;
pub mod set;

// Re-export key types at the module level for ergonomic access.
pub use discard::where_;
pub use logical::eq;
pub use scalar::{ScalarExpr, SourceExpr, boolean, double, field, integer, null, string};

// Re-export DataExpression and PipelineExpression for convenience.
pub use otel_arrow_contrib_data_engine_expressions::{
    DataExpression, PipelineExpression, PipelineFunction, QueryLocation,
};
