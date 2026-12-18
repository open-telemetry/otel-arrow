// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! `apply` data expression builder.
//!
//! Produces a `PipelineFunction` registered in the `PipelineExpression`
//! function map, and a `SetTransformExpression` that invokes it with
//! an `InvokeFunctionScalarExpression`.
//!
//! Equivalent to the OPL `apply <target> { ... }` operator.

use otel_arrow_contrib_data_engine_expressions::{
    ArgumentScalarExpression, InvokeFunctionScalarExpression, MutableValueExpression,
    PipelineFunction, PipelineFunctionExpression, PipelineFunctionParameter,
    PipelineFunctionParameterType, ScalarExpression, SetTransformExpression,
    SourceScalarExpression, TransformExpression, ValueAccessor, ValueType,
};

/// Build an apply expression and return both the function and the transform.
///
/// This is the internal builder used by the Query struct.
pub struct ApplyBuildResult {
    /// The pipeline function to register in the PipelineExpression.
    pub function: PipelineFunction,
    /// The transform that invokes the function.
    pub transform: DataExpression,
}

/// Build `apply <target> { stage1 | stage2 | ... }` and return the function + transform pair.
///
/// # Arguments
/// * `target` -- The value accessor identifying what to apply the pipeline to
///   (e.g. `attributes`, `resource.attributes`)
/// * `stages` -- The pipeline stages to execute within the apply context
pub fn build_apply(target: ValueAccessor, stages: Vec<DataExpression>) -> ApplyBuildResult {
    // Convert DataExpressions to PipelineFunctionExpressions
    let mut function_exprs = Vec::with_capacity(stages.len());
    for data_expr in stages {
        let function_expr = match data_expr {
            DataExpression::Discard(d) => PipelineFunctionExpression::Discard(d.with_target(
                MutableValueExpression::Argument(ArgumentScalarExpression::new(
                    QueryLocation::new_fake(),
                    Some(ValueType::Map),
                    0,
                    ValueAccessor::new(),
                )),
            )),
            DataExpression::Branch(b) => PipelineFunctionExpression::Branch(b),
            DataExpression::Transform(t) => PipelineFunctionExpression::Transform(t),
            _other => {
                // Skip output expressions in apply -- not supported by the OPL parser either
                continue;
            }
        };
        function_exprs.push(function_expr);
    }

    let pipeline_function = PipelineFunction::new_with_expressions(
        QueryLocation::new_fake(),
        vec![PipelineFunctionParameter::new(
            QueryLocation::new_fake(),
            PipelineFunctionParameterType::MutableValue(Some(ValueType::Map)),
        )],
        Some(ValueType::Map),
        function_exprs,
    );

    let function_id = 0; // Placeholder -- the Query builder sets the real ID

    let transform =
        DataExpression::Transform(TransformExpression::Set(SetTransformExpression::new(
            QueryLocation::new_fake(),
            ScalarExpression::InvokeFunction(InvokeFunctionScalarExpression::new(
                QueryLocation::new_fake(),
                None,
                function_id,
                Vec::new(),
            )),
            MutableValueExpression::Source(SourceScalarExpression::new(
                QueryLocation::new_fake(),
                target,
            )),
        )));

    ApplyBuildResult {
        function: pipeline_function,
        transform,
    }
}

// Re-export types
pub use otel_arrow_contrib_data_engine_expressions::{DataExpression, QueryLocation};
