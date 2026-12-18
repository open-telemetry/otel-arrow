// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! High-level `Query` builder for OTAP query pipelines.
//!
//! Provides a chained API that maps directly to OPL operators:
//! `where`, `set`, `drop`, `apply`, `remove`, `rename`, `scale_metric`,
//! `route_to`, `if`/`else`, and `fork`.
//!
//! # Example
//!
//! ```no_run
//! use otel_arrow_dfe_query_engine::pipeline::df::Query;
//! use otel_arrow_contrib_data_engine_expressions::DataExpression;
//!
//! let query = Query::new()
//!     .source_signal("logs")
//!     .where_(
//!         otel_arrow_dfe_query_engine::pipeline::df::logical::eq(
//!             otel_arrow_dfe_query_engine::pipeline::df::scalar::SourceExpr::field("severity_text"),
//!             otel_arrow_dfe_query_engine::pipeline::df::scalar::ScalarExpr::string("ERROR"),
//!             true,
//!         )
//!     )
//!     .set("name", otel_arrow_dfe_query_engine::pipeline::df::scalar::ScalarExpr::string("mylog"));
//!
//! let pipeline_expr = query.build().unwrap();
//! // let pipeline = otel_arrow_dfe_query_engine::pipeline::Pipeline::try_new(pipeline_expr)?;
//! ```

use otel_arrow_contrib_data_engine_expressions::{
    DataExpression, LogicalExpression, PipelineExpression, PipelineFunction, ValueAccessor,
};

use super::apply::build_apply;
use super::branch::{self, BranchDef};
use super::discard;
use super::scalar::ScalarExpr;

/// A source signal type for pipeline queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignalSource {
    /// The signal keyword as written in OPL (e.g., "logs", "metrics", "traces").
    Keyword(String),
}

/// A high-level query builder producing `PipelineExpression` values.
///
/// Each method appends a `DataExpression` to the pipeline. The accumulated
/// expressions are assembled into a `PipelineExpression` by `build()`.
pub struct Query {
    signal: SignalSource,
    data_exprs: Vec<DataExpression>,
    functions: Vec<PipelineFunction>,
}

impl Default for Query {
    fn default() -> Self {
        Self::new()
    }
}

impl Query {
    /// Create a new (unconfigured) query builder.
    #[must_use]
    pub fn new() -> Self {
        Self {
            signal: SignalSource::Keyword(String::new()),
            data_exprs: Vec::new(),
            functions: Vec::new(),
        }
    }

    /// Set the source signal keyword (e.g., "logs", "metrics", "traces").
    #[must_use]
    pub fn source_signal(mut self, signal: &str) -> Self {
        self.signal = SignalSource::Keyword(signal.to_string());
        self
    }

    /// Add a `where` filter stage.
    #[must_use]
    pub fn where_(mut self, predicate: LogicalExpression) -> Self {
        self.data_exprs.push(discard::where_(predicate));
        self
    }

    /// Add a `drop` stage (discard all records).
    #[must_use]
    pub fn drop_all(mut self) -> Self {
        self.data_exprs.push(discard::drop_all());
        self
    }

    /// Add a `set field = value` stage (root field assignment).
    #[must_use]
    pub fn set(mut self, field: &str, value: ScalarExpr) -> Self {
        self.data_exprs.push(super::set::root_field(field, value));
        self
    }

    /// Add a `set attributes["key"] = value` stage.
    #[must_use]
    pub fn set_attr(mut self, key: &str, value: ScalarExpr) -> Self {
        self.data_exprs.push(super::set::attr(key, value));
        self
    }

    /// Add a `set resource.attributes["key"] = value` stage.
    #[must_use]
    pub fn set_resource_attr(mut self, key: &str, value: ScalarExpr) -> Self {
        self.data_exprs.push(super::set::resource_attr(key, value));
        self
    }

    /// Add a `set scope.attributes["key"] = value` stage.
    #[must_use]
    pub fn set_scope_attr(mut self, key: &str, value: ScalarExpr) -> Self {
        self.data_exprs.push(super::set::scope_attr(key, value));
        self
    }

    /// Add multiple `set` stages in one call.
    #[must_use]
    pub fn set_many(mut self, assignments: Vec<(&str, ScalarExpr)>) -> Self {
        for (field, value) in assignments {
            self.data_exprs.push(super::set::root_field(field, value));
        }
        self
    }

    /// Add a `remove` stage to delete map keys.
    #[must_use]
    pub fn remove(mut self, selectors: Vec<ValueAccessor>) -> Self {
        self.data_exprs.push(super::remove::keys(selectors));
        self
    }

    /// Add a `rename` stage to rename map keys.
    #[must_use]
    pub fn rename(mut self, target_path: &[&str], pairs: Vec<(&str, &str)>) -> Self {
        self.data_exprs
            .push(super::rename::keys(target_path, pairs));
        self
    }

    /// Add a `scale_metric` stage.
    #[must_use]
    pub fn scale_metric(mut self, multiplier: f64, unit: Option<&str>) -> Self {
        self.data_exprs.push(super::scale::metric(multiplier, unit));
        self
    }

    /// Add a `route_to` stage to send data to a named sink.
    #[must_use]
    pub fn route_to(mut self, name: &str) -> Self {
        self.data_exprs.push(super::route::to_sink(name));
        self
    }

    /// Add an `apply` stage with nested pipeline stages.
    #[must_use]
    pub fn apply(mut self, target: ValueAccessor, stages: Query) -> Self {
        let ApplyBuildResult {
            function,
            transform,
        } = build_apply(target, stages.data_exprs);
        self.functions.push(function);
        self.data_exprs.push(transform);
        self
    }

    /// Start building a conditional branch expression (if/else/else-if).
    #[must_use]
    pub fn branch(self) -> BranchBuilder {
        BranchBuilder::new()
    }

    /// Start building a fork expression (parallel unconditional branches).
    #[must_use]
    pub fn fork(self) -> ForkBuilder {
        ForkBuilder::new()
    }

    /// Compile the accumulated expressions into a `PipelineExpression`.
    ///
    /// # Errors
    ///
    /// Returns an error if the pipeline expression builder fails (e.g.,
    /// no expressions added).
    pub fn build(
        self,
    ) -> Result<PipelineExpression, Vec<otel_arrow_contrib_data_engine_expressions::ExpressionError>>
    {
        let signal_name = match &self.signal {
            SignalSource::Keyword(name) => name.clone(),
        };
        super::pipeline::Builder::new(&signal_name)
            .with_expressions(self.data_exprs)
            .with_functions(self.functions)
            .build()
    }
}

/// Helper for building conditional branch expressions.
pub struct BranchBuilder {
    branches: Vec<BranchDef>,
}

impl BranchBuilder {
    fn new() -> Self {
        Self {
            branches: Vec::new(),
        }
    }

    /// Add a conditional branch.
    #[must_use]
    pub fn when(mut self, condition: LogicalExpression, stages: Query) -> Self {
        self.branches.push(BranchDef {
            condition: Some(condition),
            expressions: stages.data_exprs,
        });
        self
    }

    /// Add an unconditional `else` fallback branch.
    #[must_use]
    pub fn else_with(mut self, stages: Query) -> Self {
        self.branches.push(BranchDef {
            condition: None,
            expressions: stages.data_exprs,
        });
        self
    }

    /// Finish and append the branch expression to the query.
    pub fn then(self, query: &mut Query) {
        query.data_exprs.push(branch::if_else(self.branches));
    }
}

/// Helper for building fork branch expressions.
pub struct ForkBuilder {
    branches: Vec<Vec<DataExpression>>,
}

impl ForkBuilder {
    fn new() -> Self {
        Self {
            branches: Vec::new(),
        }
    }

    /// Add a fork branch.
    #[must_use]
    pub fn with_stages(mut self, stages: Query) -> Self {
        self.branches.push(stages.data_exprs);
        self
    }

    /// Finish and append the fork expression to the query.
    pub fn then(self, query: &mut Query) {
        query.data_exprs.push(branch::fork(self.branches));
    }
}

/// Apply build result type alias.
use super::apply::ApplyBuildResult;
