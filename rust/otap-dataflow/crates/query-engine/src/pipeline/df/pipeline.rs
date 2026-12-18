// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! `PipelineExpression` builder for assembling data expressions into a complete
//! pipeline definition.
//!
//! Accumulates `DataExpression`s and `PipelineFunction`s, then builds a
//! `PipelineExpression` that can be passed to `Pipeline::try_new()`.

use otel_arrow_contrib_data_engine_expressions::{
    DataExpression, ExpressionError, PipelineExpression, PipelineExpressionBuilder,
    PipelineFunction,
};

/// Builder for `PipelineExpression` values.
///
/// Accumulates data expressions and registered pipeline functions, then
/// produces a `PipelineExpression` compatible with `Pipeline::try_new()`.
pub struct Builder {
    expressions: Vec<DataExpression>,
    functions: Vec<PipelineFunction>,
    query: String,
}

impl Builder {
    /// Create a new builder for the given query string.
    #[must_use]
    pub fn new(query: &str) -> Self {
        Self {
            expressions: Vec::new(),
            functions: Vec::new(),
            query: query.to_string(),
        }
    }

    /// Add a single data expression to the pipeline.
    #[must_use]
    pub fn with_expression(mut self, expr: DataExpression) -> Self {
        self.expressions.push(expr);
        self
    }

    /// Add multiple data expressions to the pipeline.
    #[must_use]
    pub fn with_expressions(mut self, exprs: Vec<DataExpression>) -> Self {
        self.expressions.extend(exprs);
        self
    }

    /// Register a single pipeline function.
    #[must_use]
    pub fn with_function(mut self, function: PipelineFunction) -> Self {
        self.functions.push(function);
        self
    }

    /// Register multiple pipeline functions.
    #[must_use]
    pub fn with_functions(mut self, functions: Vec<PipelineFunction>) -> Self {
        self.functions.extend(functions);
        self
    }

    /// Build the `PipelineExpression`.
    ///
    /// # Errors
    ///
    /// Returns an error if the contrib crate's builder fails (e.g., empty
    /// expression list).
    pub fn build(self) -> Result<PipelineExpression, Vec<ExpressionError>> {
        let mut pipeline_builder = PipelineExpressionBuilder::new(&self.query);

        pipeline_builder = pipeline_builder.with_expressions(self.expressions);

        if !self.functions.is_empty() {
            pipeline_builder = pipeline_builder.with_functions(self.functions);
        }

        pipeline_builder.build()
    }
}
