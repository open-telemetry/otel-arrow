// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Scalar expression builders for OTAP query pipelines.
//!
//! Produces `ScalarExpression` and `ValueAccessor` types from the
//! contrib crate, equivalent to what the OPL parser emits for literal
//! values and field selectors.

use otel_arrow_contrib_data_engine_expressions::{
    BooleanScalarExpression, IntegerScalarExpression, NullScalarExpression, ScalarExpression,
    SourceScalarExpression, StaticScalarExpression, StringScalarExpression, ValueAccessor,
};

/// A static scalar expression value (RHS of set/where expressions).
///
/// Wraps construction of `ScalarExpression` variants from primitive values.
#[derive(Debug, Clone)]
pub struct ScalarExpr(pub(crate) ScalarExpression);

impl ScalarExpr {
    /// Create a static string value.
    #[must_use]
    pub fn string(value: &str) -> Self {
        Self(ScalarExpression::Static(StaticScalarExpression::String(
            StringScalarExpression::new(QueryLocation::new_fake(), value),
        )))
    }

    /// Create a static integer value.
    #[must_use]
    pub fn integer(value: i64) -> Self {
        Self(ScalarExpression::Static(StaticScalarExpression::Integer(
            IntegerScalarExpression::new(QueryLocation::new_fake(), value),
        )))
    }

    /// Create a static double value.
    #[must_use]
    pub fn double(value: f64) -> Self {
        Self(ScalarExpression::Static(StaticScalarExpression::Double(
            otel_arrow_contrib_data_engine_expressions::DoubleScalarExpression::new(
                QueryLocation::new_fake(),
                value,
            ),
        )))
    }

    /// Create a static boolean value.
    #[must_use]
    pub fn boolean(value: bool) -> Self {
        Self(ScalarExpression::Static(StaticScalarExpression::Boolean(
            BooleanScalarExpression::new(QueryLocation::new_fake(), value),
        )))
    }

    /// Create a null value.
    #[must_use]
    pub fn null() -> Self {
        Self(ScalarExpression::Static(StaticScalarExpression::Null(
            NullScalarExpression::new(QueryLocation::new_fake()),
        )))
    }

    /// Create a source accessor from a field selector path.
    ///
    /// Produces `ScalarExpression::Source(SourceScalarExpression::new(...,
    /// ValueAccessor::new_with_selectors([...]))).`
    #[must_use]
    pub fn source(selectors: Vec<ScalarExpression>) -> Self {
        Self(ScalarExpression::Source(SourceScalarExpression::new(
            QueryLocation::new_fake(),
            ValueAccessor::new_with_selectors(selectors),
        )))
    }

    /// Create a source accessor from a single field name.
    ///
    /// Shorthand for `ScalarExpr::source(vec![Self::field_as_scalar(field)])`.
    #[must_use]
    pub fn field(field: &str) -> Self {
        Self::source(vec![Self::field_as_scalar(field)])
    }

    fn field_as_scalar(field: &str) -> ScalarExpression {
        ScalarExpression::Static(StaticScalarExpression::String(StringScalarExpression::new(
            QueryLocation::new_fake(),
            field,
        )))
    }

    /// Extract the inner `ScalarExpression`.
    #[must_use]
    pub fn inner(&self) -> &ScalarExpression {
        &self.0
    }

    /// Consume and return the inner `ScalarExpression`.
    #[must_use]
    pub fn into_inner(self) -> ScalarExpression {
        self.0
    }
}

/// A source value accessor (LHS of set expressions).
///
/// Wraps `ValueAccessor` construction from a field selector path.
#[derive(Debug, Clone)]
pub struct SourceExpr(pub(crate) ValueAccessor);

impl SourceExpr {
    /// Create a source accessor from a single field name.
    #[must_use]
    pub fn field(field: &str) -> Self {
        Self(ValueAccessor::new_with_selectors(vec![
            ScalarExpression::Static(StaticScalarExpression::String(StringScalarExpression::new(
                QueryLocation::new_fake(),
                field,
            ))),
        ]))
    }

    /// Create a source accessor from a multi-segment field path.
    #[must_use]
    pub fn field_path(segments: &[&str]) -> Self {
        Self(ValueAccessor::new_with_selectors(
            segments
                .iter()
                .map(|s| {
                    ScalarExpression::Static(StaticScalarExpression::String(
                        StringScalarExpression::new(QueryLocation::new_fake(), s),
                    ))
                })
                .collect(),
        ))
    }

    /// Create `attributes["key"]` accessor.
    #[must_use]
    pub fn attributes(key: &str) -> Self {
        Self(ValueAccessor::new_with_selectors(vec![
            ScalarExpression::Static(StaticScalarExpression::String(StringScalarExpression::new(
                QueryLocation::new_fake(),
                "attributes",
            ))),
            ScalarExpression::Static(StaticScalarExpression::String(StringScalarExpression::new(
                QueryLocation::new_fake(),
                key,
            ))),
        ]))
    }

    /// Create `resource.attributes["key"]` accessor.
    #[must_use]
    pub fn resource_attributes(key: &str) -> Self {
        Self(ValueAccessor::new_with_selectors(vec![
            ScalarExpression::Static(StaticScalarExpression::String(StringScalarExpression::new(
                QueryLocation::new_fake(),
                "resource",
            ))),
            ScalarExpression::Static(StaticScalarExpression::String(StringScalarExpression::new(
                QueryLocation::new_fake(),
                "attributes",
            ))),
            ScalarExpression::Static(StaticScalarExpression::String(StringScalarExpression::new(
                QueryLocation::new_fake(),
                key,
            ))),
        ]))
    }

    /// Create `scope.attributes["key"]` accessor.
    #[must_use]
    pub fn scope_attributes(key: &str) -> Self {
        Self(ValueAccessor::new_with_selectors(vec![
            ScalarExpression::Static(StaticScalarExpression::String(StringScalarExpression::new(
                QueryLocation::new_fake(),
                "scope",
            ))),
            ScalarExpression::Static(StaticScalarExpression::String(StringScalarExpression::new(
                QueryLocation::new_fake(),
                "attributes",
            ))),
            ScalarExpression::Static(StaticScalarExpression::String(StringScalarExpression::new(
                QueryLocation::new_fake(),
                key,
            ))),
        ]))
    }

    /// Access the inner `ValueAccessor`.
    #[must_use]
    pub fn inner(&self) -> &ValueAccessor {
        &self.0
    }

    /// Consume and return the inner `ValueAccessor`.
    #[must_use]
    pub fn into_inner(self) -> ValueAccessor {
        self.0
    }
}

/// Create a static string value.
#[must_use]
pub fn string(value: &str) -> ScalarExpr {
    ScalarExpr::string(value)
}

/// Create a static integer value.
#[must_use]
pub fn integer(value: i64) -> ScalarExpr {
    ScalarExpr::integer(value)
}

/// Create a static double value.
#[must_use]
pub fn double(value: f64) -> ScalarExpr {
    ScalarExpr::double(value)
}

/// Create a static boolean value.
#[must_use]
pub fn boolean(value: bool) -> ScalarExpr {
    ScalarExpr::boolean(value)
}

/// Create a null value.
#[must_use]
pub fn null() -> ScalarExpr {
    ScalarExpr::null()
}

/// Create a source accessor from a single field name.
#[must_use]
pub fn field(field: &str) -> SourceExpr {
    SourceExpr::field(field)
}

// Re-export the QueryLocation we use throughout.
pub use otel_arrow_contrib_data_engine_expressions::QueryLocation;
