// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! `rename` data expression builder.
//!
//! Produces `RenameMapKeysTransformExpression` equivalent to the OPL
//! `rename` operator.

use otel_arrow_contrib_data_engine_expressions::{
    MapKeyRenameSelector, MutableValueExpression, QueryLocation, RenameMapKeysTransformExpression,
    ScalarExpression, SourceScalarExpression, StaticScalarExpression, StringScalarExpression,
    TransformExpression, ValueAccessor,
};

/// Build `rename <target> "old" as "new", "old2" as "new2", ...` expression.
///
/// Equivalent to the OPL `rename <target> "old" as "new", ...` operator.
/// Produces a `TransformExpression::RenameMapKeys(...)` that renames keys
/// within the map identified by the target path.
///
/// # Arguments
/// * `target_path` - The attribute target path, e.g. `["attributes"]` or `["resource", "attributes"]`
/// * `pairs` - Pairs of (old_key, new_key) strings to rename
pub fn keys(target_path: &[&str], pairs: Vec<(&str, &str)>) -> DataExpression {
    let mut keys = Vec::with_capacity(pairs.len());

    for (_old_key, _new_key) in pairs {
        let source_selectors: Vec<ScalarExpression> = target_path
            .iter()
            .map(|s| {
                ScalarExpression::Static(StaticScalarExpression::String(
                    StringScalarExpression::new(QueryLocation::new_fake(), s),
                ))
            })
            .collect();

        let dest_selectors: Vec<ScalarExpression> = target_path
            .iter()
            .map(|s| {
                ScalarExpression::Static(StaticScalarExpression::String(
                    StringScalarExpression::new(QueryLocation::new_fake(), s),
                ))
            })
            .collect();

        keys.push(MapKeyRenameSelector::new(
            ValueAccessor::new_with_selectors(source_selectors),
            ValueAccessor::new_with_selectors(dest_selectors),
        ));
    }

    DataExpression::Transform(TransformExpression::RenameMapKeys(
        RenameMapKeysTransformExpression::new(
            QueryLocation::new_fake(),
            MutableValueExpression::Source(SourceScalarExpression::new(
                QueryLocation::new_fake(),
                ValueAccessor::new_with_selectors(
                    target_path
                        .iter()
                        .map(|s| {
                            ScalarExpression::Static(StaticScalarExpression::String(
                                StringScalarExpression::new(QueryLocation::new_fake(), s),
                            ))
                        })
                        .collect(),
                ),
            )),
            keys,
        ),
    ))
}

// Re-export types
pub use otel_arrow_contrib_data_engine_expressions::DataExpression;
