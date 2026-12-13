// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Implementation of expression evaluation for OTAP (OpenTelemetry Arrow Protocol) batches.
//!
//! # Expression Tree
//!
//! The expressions are planned an executed as a tree of various expression types. The input
//! for planning is an AST of expressions from the [`otel_arrow_contrib_data_engine_expressions`]. The planning stage
//! converts this into a tree containing datafusion logical plans ([`Expr`]s). At runtime, these
//! logical plans are converted to datafusion physical expressions
//! ([`PhysicalExpr`s](datafusion::physical_expr::PhysicalExprRef)) during evaluation.
//!
//! There is an additional layer of abstraction in the expression tree containing these datafusion
//! logical/physical expressions. This is necessary because typically with datafusion expression
//! evaluation, there would be a single [`RecordBatch`] as input and a single expression
//! tree which produces the resulting [`ColumnValue`]. However, in the OTAP data-model, not all
//! data is in one [`RecordBatch`].
//!
//! For this reason, sections of the expression tree are grouped in higher level tree nodes,
//! each containing only the portion of the overall expression tree that can be executed on a
//! single "data scope". Each scope-specific node will evaluate its expression on the source data
//! and the results of these evaluations will be joined together as the expression evaluates.
//!
//! ## Data Scopes
//!
//! The "data scope" represents the source of the data for a given section of the expression tree.
//! It indicates both the source record batch, and the rows that will be selected.
//!
//! For example, consider evaluating an expression like `severity_number + attributes["x"]`. The
//! data scope of the left side of is the root record batch, and for the right side it's the
//! attributes record batch, filtered where `key=="x"`.
//!
//! Note, the data scope is _not_ simply an indicator of the arrow payload type for the record
//! batch. A given payload type can have multiple data scopes, for example `attributes["x"]` and
//! `attributes["y"]` would produce a different set of filtered rows from the same record batch.
//!
//! When evaluating a binary expression with inputs from different data scopes, the execution
//! will join the two inputs before executing the datafusion expression on the join result.
//!
//! *Current status* - for now this only supports a small set of binary arithmetic operations.

use std::sync::{Arc, LazyLock};

use arrow::array::{ArrayRef, AsArray, RecordBatch};
use arrow::datatypes::{Field, Schema};
use datafusion::logical_expr::{ColumnarValue, Expr};
use datafusion::physical_expr::PhysicalExprRef;
use datafusion::scalar::ScalarValue;

use otel_arrow_dfe_pdata::otlp::attributes::cbor::SerializedValuePathElement;
use otel_arrow_dfe_pdata::schema::consts;

use crate::error::Result;
use crate::pipeline::expr::batch::BatchEval;
use crate::pipeline::planner::{AttributesIdentifier, ColumnAccessor, RecordType};
use crate::pipeline::project::{Projection, ProjectionOptions};

mod batch;
mod bitmap;
pub(crate) mod eval;
pub(crate) mod join;
pub(crate) mod planner;
pub(crate) mod types;

pub(crate) const VALUE_COLUMN_NAME: &str = "value";

/// Returns a column name for a multi-join argument at the given index.
///
/// Used when function arguments come from different data scopes and need to be joined
/// before the function can be evaluated. Each argument in the join result gets a column
/// named "arg_0", "arg_1", etc.
pub(crate) fn arg_column_name(index: usize) -> String {
    format!("arg_{index}")
}

/// Identifies the scope of data when an expression is evaluating on an element of the stream of
/// the records.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum RecordScope {
    /// The Root OTAP [`RecordBatch`] (Log, Metric, Span)
    Signal,

    /// Some child [`RecordBatch`] representing a nested, repeated field.
    Child(ChildRecordKind),
}

/// Used to identify the non-signal (non-root) [`RecordBatch`] which was the source of data for
/// some expression evaluation when it has record scope.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ChildRecordKind {
    /// The scope of the record data is a record batch containing metric data points.
    DataPoint,
}

/// Identifies which root-level parent struct column a [`DataScope::RootParent`] belongs to.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum RootParentStruct {
    Resource,
    Scope,
}

/// Identifies OTAP data either consumed or produced by some expression.
///
/// OTAP batches contain multiple [`RecordBatch`]s, and within a given record batch, some expression
/// may indicate a different set of rows. This type is used to identify both the payload type of
/// the record batch, and which rows may have been selected from it.
///
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum DataScope {
    /// Main telemetry batch (e.g., Logs with columns like severity_number, severity_text)
    Record(RecordScope),

    /// Attribute batch identified by [`AttributesIdentifier`] and filtered by some key.
    /// For example, (AttributesIdentifier::Root, "http.method", []) may refer to log attributes
    /// with key="http.method". A non-empty path selects a scalar leaf inside a serialized value.
    Attribute(
        AttributesIdentifier,
        String,
        Vec<SerializedValuePathElement>,
    ),

    /// Raw (unfiltered) attribute batch identified by [`AttributesIdentifier`].
    ///
    /// Unlike [`Attribute`](Self::Attribute), this does NOT apply key filtering or value
    /// projection. The expression receives the full attributes `RecordBatch` as-is (with all
    /// columns: key, type, str, int, double, bool, bytes, ser, parent_id, id).
    ///
    /// Used when comparing attribute value for some key to a known type -- the planner builds
    /// a single expression like `col("key").eq(lit("x")).and(col("str").eq(lit("y")))` that
    /// operates directly on the raw attributes batch without an intermediate projection of the
    /// filtered attribute record batch.
    AttributesAll(AttributesIdentifier),

    /// A scalar value that is uniform across all rows in the batch.
    ///
    // TODO: rename to `Scalar` -- this variant originally only covered
    // compile-time literals, but it is now also used for runtime-computed
    // scalars such as BatchEval results (signal-type predicates, metadata
    // functions). The name "Static" is misleading.
    StaticScalar,

    /// A field read from a resource or scope struct column in the root record batch (e.g.,
    /// resource.schema_url or scope.name). Physically the data lives in the root batch in
    /// a struct column and the struct records the hierarchy level for cardinality validation.
    RootParent(RootParentStruct),
}

impl DataScope {
    /// Determines if expressions for two scopes can be combined into a single expression without
    /// performing a join.
    ///
    /// Rules:
    /// - Any scope can combine with StaticScalar (constants)
    /// - Same scopes can combine (e.g., Root + Root), because the row order is the same.
    /// - Root and RootParent can combine because both live in the root record batch.
    /// - Two `AttributesAll` scopes with the same identifier can combine.
    pub(crate) fn can_combine(&self, other: &Self) -> bool {
        if self.is_scalar() || other.is_scalar() {
            return true;
        }

        match (self, other) {
            (
                Self::Record(RecordScope::Signal) | Self::RootParent(_),
                Self::Record(RecordScope::Signal) | Self::RootParent(_),
            ) => true,
            (
                Self::Record(RecordScope::Child(self_child)),
                Self::Record(RecordScope::Child(other_child)),
            ) => self_child == other_child,
            _ => self == other,
        }
    }

    /// Returns the [`AttributesIdentifier`] if this is an attribute-related scope
    /// (`Attribute` or `AttributesAll`).
    #[allow(dead_code)]
    pub(crate) fn attrs_id(&self) -> Option<&AttributesIdentifier> {
        match self {
            Self::Attribute(id, _, _) | Self::AttributesAll(id) => Some(id),
            _ => None,
        }
    }

    /// Returns true if this scope represents a static scalar value.
    pub fn is_scalar(&self) -> bool {
        *self == Self::StaticScalar
    }

    pub fn from_record_column(column: &ColumnAccessor, record_type: &RecordType) -> Self {
        match column {
            ColumnAccessor::ColumnName(_) => match record_type {
                RecordType::DataPoint(_) => {
                    Self::Record(RecordScope::Child(ChildRecordKind::DataPoint))
                }
                _ => Self::Record(RecordScope::Signal),
            },
            ColumnAccessor::StructCol(struct_name, _) => match *struct_name {
                consts::RESOURCE => Self::RootParent(RootParentStruct::Resource),
                consts::SCOPE => Self::RootParent(RootParentStruct::Scope),
                _ => Self::Record(RecordScope::Signal),
            },
            ColumnAccessor::Attributes(attrs_id, attrs_key) => {
                Self::Attribute(*attrs_id, attrs_key.clone(), Vec::new())
            }
            ColumnAccessor::NestedAttribute(attrs_id, attrs_key, _) => {
                Self::Attribute(*attrs_id, attrs_key.clone(), Vec::new())
            }
        }
    }
}

/// Short-circuit strategy for logical binary expressions.
///
/// When evaluating a binary expression, this can be used to identify when to short-circuit
/// evaluation based on the results of one side of the expression, which may avoid costly and
/// unnecessary evaluation of the other-side
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShortCircuitStrategy {
    /// AND semantics: short-circuit to all-false when any child evaluates to all-false
    And,

    /// AND semantics but the result of the expression should be inverted.
    /// This is used for expressions such as not(A and B)
    NotAnd,

    /// OR semantics: short-circuit to all-true when any child evaluates to all-true
    Or,

    /// OR semantics but the result of the expression should be inverted.
    /// This is used for expressions such as not(A or B)
    NotOr,
}

impl ShortCircuitStrategy {
    /// Check whether a child result allows the parent `JoinAndEval` to short-circuit.
    ///
    /// For `And`: returns `true` when the value is definitively all-false (or all-null),
    /// meaning the AND result will be all-false regardless of remaining children.
    ///
    /// For `Or`: returns `true` when the value is definitively all-true, meaning the OR
    /// result will be all-true regardless of remaining children.
    fn should_short_circuit(&self, data_scope: &DataScope, values: &ColumnarValue) -> bool {
        match self {
            Self::And | Self::NotAnd => Self::is_all_false_or_null(values),
            Self::Or | Self::NotOr => {
                // we only apply "or" short circuiting for data scopes where all rows from the
                // batch have a resolved value. These scopes are in contrast to something like,
                // attributes scoped, where rows are only present where the attribute had some key.
                // if we check that all present attributes have passed some predicate, it doesn't
                // necessarily mean that rows not having these attributes pass the predicate we're
                // short circuiting, hence why the "or"/all-true short-circuit strategy can't apply
                matches!(
                    data_scope,
                    DataScope::Record(_) | DataScope::RootParent(_) | DataScope::StaticScalar
                ) && Self::is_all_true(values)
            }
        }
    }

    /// Produce the short-circuit result value for a given strategy.
    pub(crate) fn value(&self) -> ScopedValue {
        ScopedValue::new_scalar(ScalarValue::Boolean(Some(match self {
            Self::And => false,
            Self::NotAnd => true,
            Self::Or => true,
            Self::NotOr => false,
        })))
    }

    /// Returns the default value to substitute when a child is absent (its data source
    /// does not exist in the batch), or `None` if no substitution applies.
    ///
    /// For OR/NotOr: absent data means "no match", so we substitute `false` (the OR
    /// identity element: `false OR B` evaluates to `B`).
    ///
    /// For AND/NotAnd: returns `None`. Absent data in an AND already produces the
    /// correct "no match" result via the `should_short_circuit` check (which treats
    /// all-false/all-null as a short-circuit to false).
    fn absent_child_default(&self) -> Option<ScopedValue> {
        match self {
            Self::Or | Self::NotOr => {
                Some(ScopedValue::new_scalar(ScalarValue::Boolean(Some(false))))
            }
            Self::And | Self::NotAnd => None,
        }
    }

    fn invert(&self) -> Self {
        match self {
            Self::And => Self::NotAnd,
            Self::NotAnd => Self::And,
            Self::Or => Self::NotOr,
            Self::NotOr => Self::Or,
        }
    }

    fn is_all_false_or_null(values: &ColumnarValue) -> bool {
        match values {
            ColumnarValue::Scalar(ScalarValue::Boolean(Some(false)))
            | ColumnarValue::Scalar(ScalarValue::Boolean(None))
            | ColumnarValue::Scalar(ScalarValue::Null) => true,
            ColumnarValue::Array(arr) => {
                if let Some(boolean_arr) = arr.as_boolean_opt() {
                    boolean_arr.true_count() == 0
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    fn is_all_true(values: &ColumnarValue) -> bool {
        match values {
            ColumnarValue::Scalar(ScalarValue::Boolean(Some(true))) => true,
            ColumnarValue::Array(arr) => {
                if let Some(boolean_arr) = arr.as_boolean_opt() {
                    boolean_arr.true_count() == boolean_arr.len()
                } else {
                    false
                }
            }
            _ => false,
        }
    }
}

/// An execution tree node for evaluating expressions on OTAP data.
///
/// Every node supports two execution methods:
///
/// - [`execute_as_value`](Self::execute_as_value) -- produces a [`ScopedValue`] containing actual
///   values. Used when the consumer needs materialized data (assignment, arithmetic, function
///   arguments).
///
/// - [`execute_as_id_mask`](Self::execute_as_id_mask) -- produces an
///   [`IdMask`](crate::pipeline::id_mask::IdMask) bitmap of matching IDs. Used when the consumer
///   only needs membership information (filtering, boolean combination).
///
/// The dual-mode design allows chains of boolean operations to stay in ID bitmap space without
/// materializing intermediate arrays.
#[derive(Debug)]
pub(crate) enum ScopedExpr {
    /// Leaf: evaluate an expression on a specific data scope (RecordBatch).
    ///
    /// For `LeafEval::DatafusionExpr`, this reads from the scope's RecordBatch and evaluates a
    /// DataFusion expression. For `LeafEval::BatchPredicate`, the scope is conventionally
    /// `Root` since the result applies to root rows.
    Eval { scope: DataScope, eval: LeafEval },

    /// Join N children by materializing their results into a single RecordBatch (aligned
    /// by ID columns), then evaluate a DataFusion expression on the joined result.
    ///
    /// Used for cross-scope arithmetic, cross-scope comparisons, and multi-arg function
    /// calls where arguments come from different scopes.
    JoinAndEval {
        children: Vec<ScopedExpr>,
        eval: LeafEval,

        /// Whether to produce a null placeholder when some child evaluates to `None`, likely due
        /// to some optional column used by an expression not being present.
        ///
        /// Ordinarily, we propagate what equates to a null value by having this expression node
        /// also evaluate to `None`. However, some expressions may have special null handling
        /// semantics where they expect the null value to be passed.
        default_null_children: bool,

        /// Whether to force the children to be aligned to the root row order before joining the
        /// results.
        ///
        /// When this is false, the expression evaluation will attempt to choose the most
        /// appropriate join type to avoid reordering the child results if possible. Setting this
        /// flag overrides the dynamic join choice and forces root alignment when combining the
        /// child results.
        align_children_to_record: bool,

        /// Optional short-circuit strategy for logical binary expressions.
        ///
        /// When set, evaluation will check each child's result as it is computed and may skip
        /// remaining children and the join when the outcome is already determined:
        /// - `And`: short-circuits to all-false when any child is all-false/null.
        /// - `Or`: short-circuits to all-true when any child is all-true.
        short_circuit: Option<ShortCircuitStrategy>,
    },

    /// Intersect ID masks, or row predicates in a nested attribute pipeline (AND).
    BitmapAnd(Box<ScopedExpr>, Box<ScopedExpr>),

    /// Union ID masks, or row predicates in a nested attribute pipeline (OR).
    BitmapOr(Box<ScopedExpr>, Box<ScopedExpr>),

    /// Invert an ID mask, or a row predicate in a nested attribute pipeline (NOT).
    BitmapNot(Box<ScopedExpr>),
}

/// A column of values together with scope metadata describing where those values came from
/// and how they relate to other batches.
///
/// This is the result type for [`ScopedExpr::execute_as_value`].
#[derive(Debug)]
pub(crate) struct ScopedValue {
    /// The computed values, either a columnar array or a scalar.
    pub values: ColumnarValue,

    /// Which scope this data belongs to (identifies the source RecordBatch and, for child
    /// scopes, which key filter was applied).
    pub scope: DataScope,

    /// ID column from the source batch, used for joining or alignment with other scopes.
    pub ids: Option<ArrayRef>,

    /// Parent ID column from the source batch, used for joining child scopes back to their
    /// parent scope.
    pub parent_ids: Option<ArrayRef>,
}

impl ScopedValue {
    /// Create a new `ScopedValue` by extracting ID columns from the source `RecordBatch`.
    pub fn new(values: ColumnarValue, scope: DataScope, source_rb: &RecordBatch) -> Self {
        Self {
            values,
            scope,
            ids: source_rb.column_by_name(consts::ID).cloned(),
            parent_ids: source_rb.column_by_name(consts::PARENT_ID).cloned(),
        }
    }

    /// Create a `ScopedValue` representing a scalar result (e.g., from a static literal
    /// or a batch predicate).
    pub fn new_scalar(scalar_value: ScalarValue) -> Self {
        Self {
            values: ColumnarValue::Scalar(scalar_value),
            scope: DataScope::StaticScalar,
            ids: None,
            parent_ids: None,
        }
    }
}

/// Expression evaluation performed at the root of the `ScopedExpr` expression tree, e.g. where
/// the node type will be `Eval` or `JoinAndEval`.
#[derive(Debug)]
pub(crate) enum LeafEval {
    /// A standard DataFusion expression, evaluated on the RecordBatch identified by the
    /// enclosing node's scope.
    ///
    /// For `Eval` nodes, the expression reads directly from the scope's RecordBatch.
    /// For `JoinAndEval` nodes, the expression reads from the joined RecordBatch produced
    /// by aligning the children's results.
    DatafusionExpr {
        /// The DataFusion logical expression.
        logical_expr: Expr,

        /// Lazily initialized physical expression, created on first execution when the
        /// actual Arrow schema is known.
        physical_expr: Option<PhysicalExprRef>,

        /// Column selection/reordering to match the physical expression's expected schema.
        projection: Projection,

        /// Options for projection (e.g., whether to remove dictionary encoding).
        projection_opts: ProjectionOptions,

        /// Whether to keep AnyValue columns as structs rather than splitting them into
        /// concrete typed columns. True when the expression is a simple column reference
        /// (e.g., `col("value")`).
        eval_anyval_as_struct: bool,

        /// Whether attribute key matching should be case-sensitive. Only relevant for
        /// `DataScope::Attributes` scopes. When `false`, attribute key filtering uses
        /// case-insensitive comparison. Defaults to `true`.
        attr_key_case_sensitive: bool,

        /// When true, absent data (missing columns, missing attribute keys) should be
        /// treated as "passes" rather than "fails". This is set to true for `is_null()`
        /// expressions, where a missing field means the field IS null -- which is a match.
        missing_data_passes: bool,
    },

    /// A batch-level evaluation resolving some property of the entire `OtapArrowRecords`
    /// batch rather than individual rows. The result is uniform across all rows and
    /// should produce a scalar.
    ///
    /// Examples: signal type check ("is this batch Logs / Metrics / Traces?").
    BatchEval(Box<dyn BatchEval>),
}

impl LeafEval {
    /// Create a new `DatafusionExpr` leaf from a DataFusion logical expression.
    ///
    pub fn new_df_expr(logical_expr: Expr, requires_dict_downcast: bool) -> Result<Self> {
        Self::new_df_expr_with_key_case(logical_expr, requires_dict_downcast, true)
    }

    /// Create a new `DatafusionExpr` leaf that evaluates AnyValue columns as structs (no
    /// partitioning). Use when the expression already accesses a specific sub-field
    /// of an AnyValue column (e.g., `col("body").field("str")`).
    pub fn new_df_expr_anyval_as_struct(
        logical_expr: Expr,
        requires_dict_downcast: bool,
    ) -> Result<Self> {
        let projection = Projection::try_new(&logical_expr)?;

        Ok(Self::DatafusionExpr {
            logical_expr,
            physical_expr: None,
            projection,
            projection_opts: ProjectionOptions {
                downcast_dicts: requires_dict_downcast,
                ..Default::default()
            },
            eval_anyval_as_struct: true,
            attr_key_case_sensitive: true,
            missing_data_passes: false,
        })
    }

    /// Create a new `DatafusionExpr` leaf with explicit attribute key case sensitivity.
    pub fn new_df_expr_with_key_case(
        logical_expr: Expr,
        requires_dict_downcast: bool,
        attr_key_case_sensitive: bool,
    ) -> Result<Self> {
        let eval_anyval_as_struct = matches!(logical_expr, Expr::Column(_));
        let missing_data_passes = matches!(logical_expr, Expr::IsNull(_));
        let projection = Projection::try_new(&logical_expr)?;

        Ok(Self::DatafusionExpr {
            logical_expr,
            physical_expr: None,
            projection,
            projection_opts: ProjectionOptions {
                downcast_dicts: requires_dict_downcast,
                ..Default::default()
            },
            eval_anyval_as_struct,
            attr_key_case_sensitive,
            missing_data_passes,
        })
    }
}

/// To evaluate expressions that only produce scalar values, we need to pass some RecordBatch into
/// the call to PhysicalExpr::evaluate. We just pass a static empty record batch.
pub(crate) static SCALAR_RECORD_BATCH_INPUT: LazyLock<RecordBatch> =
    LazyLock::new(|| RecordBatch::new_empty(Arc::new(Schema::new(Vec::<Field>::new()))));

#[cfg(test)]
mod test {

    use arrow::array::{Array, BooleanArray};
    use arrow::buffer::BooleanBuffer;
    use datafusion::common::cast::as_boolean_array;
    use datafusion::logical_expr::{ColumnarValue, Expr, Operator, col, lit};
    use datafusion::scalar::ScalarValue;
    use otel_arrow_dfe_config::SignalType;
    use otel_arrow_dfe_pdata::otap::filter::IdBitmapPool;
    use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
    use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
    use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{AnyValue, KeyValue};
    use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::LogRecord;
    use otel_arrow_dfe_pdata::schema::consts;
    use otel_arrow_dfe_pdata::testing::round_trip::{otlp_to_otap, to_logs_data};

    use crate::pipeline::Pipeline;
    use crate::pipeline::expr::batch::SignalTypePredicate;
    use crate::pipeline::expr::eval::EvalContext;
    use crate::pipeline::expr::{
        ChildRecordKind, DataScope, LeafEval, RecordScope, ScopedExpr, ScopedValue,
        ShortCircuitStrategy, VALUE_COLUMN_NAME, arg_column_name,
    };
    use crate::pipeline::functions::test::always_panic;
    use crate::pipeline::id_mask::IdMask;
    use crate::pipeline::planner::AttributesIdentifier;
    use crate::pipeline::state::ExecutionState;

    /// Helper: create an `Eval(DatafusionExpr)` node for a root-scoped expression.
    fn root_eval(expr: Expr) -> ScopedExpr {
        ScopedExpr::Eval {
            scope: DataScope::Record(RecordScope::Signal),
            eval: LeafEval::new_df_expr(expr, false).unwrap(),
        }
    }

    /// Helper: create an `Eval(DatafusionExpr)` node for an attribute-scoped expression.
    fn attrs_eval(attrs_id: AttributesIdentifier, key: &str, expr: Expr) -> ScopedExpr {
        ScopedExpr::Eval {
            scope: DataScope::Attribute(attrs_id, key.to_string(), Vec::new()),
            eval: LeafEval::new_df_expr(expr, false).unwrap(),
        }
    }

    /// Helper: create an `Eval(DatafusionExpr)` node for an attribute-scoped expression
    /// with dictionary downcast enabled.
    fn attrs_eval_dict_downcast(
        attrs_id: AttributesIdentifier,
        key: &str,
        expr: Expr,
    ) -> ScopedExpr {
        ScopedExpr::Eval {
            scope: DataScope::Attribute(attrs_id, key.to_string(), Vec::new()),
            eval: LeafEval::new_df_expr(expr, true).unwrap(),
        }
    }

    /// Helper: create a `Eval(BatchPredicate)` node for a signal type check.
    fn signal_type_eval(signal_type: SignalType) -> ScopedExpr {
        ScopedExpr::Eval {
            scope: DataScope::Record(RecordScope::Signal),
            eval: LeafEval::BatchEval(Box::new(SignalTypePredicate::new(signal_type))),
        }
    }

    /// Helper: create test log data with severity and attributes.
    fn test_logs_data() -> otel_arrow_dfe_pdata::OtapArrowRecords {
        let logs = to_logs_data(vec![
            LogRecord::build()
                .severity_text("WARN")
                .severity_number(13)
                .attributes(vec![
                    KeyValue::new("code.namespace", AnyValue::new_string("main")),
                    KeyValue::new("code.line.number", AnyValue::new_int(42)),
                ])
                .event_name("e1")
                .finish(),
            LogRecord::build()
                .severity_text("ERROR")
                .severity_number(17)
                .attributes(vec![
                    KeyValue::new("code.namespace", AnyValue::new_string("test")),
                    KeyValue::new("code.line.number", AnyValue::new_int(100)),
                ])
                .event_name("e2")
                .finish(),
            LogRecord::build()
                .severity_text("WARN")
                .severity_number(13)
                .attributes(vec![
                    KeyValue::new("code.namespace", AnyValue::new_string("main")),
                    KeyValue::new("code.line.number", AnyValue::new_int(7)),
                    KeyValue::new(
                        "exception.type",
                        AnyValue::new_string("java.net.IOException"),
                    ),
                ])
                .event_name("e3")
                .finish(),
        ]);
        otlp_to_otap(&OtlpProtoMessage::Logs(logs))
    }

    /// Helper: extract a boolean array from a ScopedValue.
    fn as_bool_arr(sv: &ScopedValue) -> BooleanArray {
        match &sv.values {
            ColumnarValue::Array(arr) => as_boolean_array(arr)
                .cloned()
                .expect("expected boolean array"),
            ColumnarValue::Scalar(ScalarValue::Boolean(Some(b))) => BooleanArray::new(
                if *b {
                    BooleanBuffer::new_set(1)
                } else {
                    BooleanBuffer::new_unset(1)
                },
                None,
            ),
            other => panic!("expected boolean result, got {other:?}"),
        }
    }

    #[test]
    fn test_root_field_eval_as_value() {
        let otap = test_logs_data();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();

        // severity_number > 14
        let mut op = root_eval(col(consts::SEVERITY_NUMBER).gt(lit(14i32)));

        let result = op
            .execute_as_value(&otap, &EvalContext::new(&session_ctx, &exec_state))
            .unwrap()
            .unwrap();
        assert_eq!(result.scope, DataScope::Record(RecordScope::Signal));

        let bool_arr = as_bool_arr(&result);
        // severity_numbers are [13, 17, 13], so only index 1 passes
        assert!(!bool_arr.value(0));
        assert!(bool_arr.value(1));
        assert!(!bool_arr.value(2));
    }

    #[test]
    fn test_root_field_eval_as_id_mask() {
        let otap = test_logs_data();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut pool = IdBitmapPool::new();

        // severity_number > 14
        let mut op = root_eval(col(consts::SEVERITY_NUMBER).gt(lit(14i32)));

        let result = op.execute_as_id_mask(&otap, &eval_ctx, &mut pool).unwrap();

        // exactly one row (index 1) passes
        match &result.mask {
            IdMask::Some(bitmap) => {
                // the root batch should have id values [0, 1, 2]
                // only id=1 (severity_number=17) passes
                assert!(bitmap.contains(1));
                assert!(!bitmap.contains(0));
                assert!(!bitmap.contains(2));
            }
            other => panic!("expected IdMask::Some, got {other:?}"),
        }
    }

    #[test]
    fn test_attribute_eval_as_value() {
        let otap = test_logs_data();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);

        // attributes["code.namespace"] (returns the AnyValue struct as value column)
        let mut op = attrs_eval(
            AttributesIdentifier::Record(RecordScope::Signal),
            "code.namespace",
            col("value"),
        );

        let result = op.execute_as_value(&otap, &eval_ctx).unwrap().unwrap();
        assert_eq!(
            result.scope,
            DataScope::Attribute(
                AttributesIdentifier::Record(RecordScope::Signal),
                "code.namespace".to_string(),
                Vec::new()
            )
        );

        // should have 3 rows (one per log record)
        match &result.values {
            ColumnarValue::Array(arr) => assert_eq!(arr.len(), 3),
            other => panic!("expected array, got {other:?}"),
        }

        // should have parent_ids
        assert!(result.parent_ids.is_some());
    }

    /// Scenario: two true batch predicates are combined and cast over multiple attributes.
    /// Guarantees: both the conjunction and its cast stay scalar until a row consumer needs them.
    #[test]
    fn test_nested_attrs_scalar_predicate_and_cast() {
        let otap = test_logs_data();
        let attrs = otap.get(ArrowPayloadType::LogAttrs).unwrap();
        assert!(attrs.num_rows() > 1);
        let session = Pipeline::create_session_context();
        let state = ExecutionState::default();
        let ctx = EvalContext::new(&session, &state);
        let mut predicate = ScopedExpr::BitmapAnd(
            Box::new(signal_type_eval(SignalType::Logs)),
            Box::new(signal_type_eval(SignalType::Logs)),
        );
        assert!(matches!(
            predicate
                .evaluate_on_attrs_batch(attrs, &otap, &ctx)
                .unwrap(),
            ColumnarValue::Scalar(ScalarValue::Boolean(Some(true)))
        ));

        let mut cast = ScopedExpr::JoinAndEval {
            children: vec![predicate],
            eval: LeafEval::new_df_expr(
                datafusion::logical_expr::cast(
                    col(arg_column_name(0)),
                    arrow::datatypes::DataType::Utf8,
                ),
                false,
            )
            .unwrap(),
            default_null_children: false,
            align_children_to_record: false,
            short_circuit: None,
        };
        assert!(matches!(
            cast.evaluate_on_attrs_batch(attrs, &otap, &ctx).unwrap(),
            ColumnarValue::Scalar(ScalarValue::Utf8(Some(s))) if s == "true"
        ));
    }

    #[test]
    fn test_batch_predicate_logs_true() {
        let otap = test_logs_data();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut pool = IdBitmapPool::new();

        let mut op = signal_type_eval(SignalType::Logs);

        // execute_as_value: should return true scalar
        let result = op.execute_as_value(&otap, &eval_ctx).unwrap().unwrap();
        match &result.values {
            ColumnarValue::Scalar(ScalarValue::Boolean(Some(true))) => {}
            other => panic!("expected true scalar, got {other:?}"),
        }

        // execute_as_id_mask: should return IdMask::All
        let result = op.execute_as_id_mask(&otap, &eval_ctx, &mut pool).unwrap();
        assert_eq!(result.mask, IdMask::All);
    }

    #[test]
    fn test_batch_predicate_wrong_type() {
        let otap = test_logs_data();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut pool = IdBitmapPool::new();

        // checking for Traces on a Logs batch -> false
        let mut op = signal_type_eval(SignalType::Traces);

        let result = op.execute_as_value(&otap, &eval_ctx).unwrap().unwrap();
        match &result.values {
            ColumnarValue::Scalar(ScalarValue::Boolean(Some(false))) => {}
            other => panic!("expected false scalar, got {other:?}"),
        }

        let result = op.execute_as_id_mask(&otap, &eval_ctx, &mut pool).unwrap();
        assert_eq!(result.mask, IdMask::None);
    }

    #[test]
    fn test_join_and_eval_cross_scope() {
        let otap = test_logs_data();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);

        // severity_number > attributes["code.line.number"]
        // This requires joining root (severity_number) with attributes (code.line.number value).
        //
        // Data:
        //   row 0: severity_number=13, code.line.number=42  -> 13 > 42 -> false
        //   row 1: severity_number=17, code.line.number=100 -> 17 > 100 -> false
        //   row 2: severity_number=13, code.line.number=7   -> 13 > 7 -> true
        //
        // Note: severity_number is Int32 on the root batch, but the AnyValue int column is
        // Int64. We cast the left side to Int64 to match.

        use datafusion::logical_expr::cast;

        // Left child: severity_number cast to Int64
        let left_child = ScopedExpr::Eval {
            scope: DataScope::Record(RecordScope::Signal),
            eval: LeafEval::new_df_expr(
                cast(
                    col(consts::SEVERITY_NUMBER),
                    arrow::datatypes::DataType::Int64,
                ),
                true,
            )
            .unwrap(),
        };

        // Right child: the int sub-column of the attributes value (already Int64)
        let right_child = attrs_eval_dict_downcast(
            AttributesIdentifier::Record(RecordScope::Signal),
            "code.line.number",
            col(VALUE_COLUMN_NAME),
        );

        let mut op = ScopedExpr::JoinAndEval {
            children: vec![left_child, right_child],
            default_null_children: false,
            align_children_to_record: false,
            short_circuit: None,
            eval: LeafEval::new_df_expr(
                Expr::BinaryExpr(datafusion::logical_expr::BinaryExpr::new(
                    Box::new(col(arg_column_name(0))),
                    Operator::Gt,
                    Box::new(col(arg_column_name(1))),
                )),
                true,
            )
            .unwrap(),
        };

        let result = op.execute_as_value(&otap, &eval_ctx).unwrap().unwrap();

        let bool_arr = as_bool_arr(&result);
        assert_eq!(bool_arr.len(), 3);
        assert!(!bool_arr.value(0));
        assert!(!bool_arr.value(1));
        assert!(bool_arr.value(2));
    }

    #[test]
    fn test_bitmap_and_root_and_attribute() {
        let otap = test_logs_data();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut pool = IdBitmapPool::new();

        // severity_text == "WARN" AND attributes["code.namespace"] == "main"
        //
        // Data:
        //   row 0: severity_text="WARN", code.namespace="main" -> true AND true -> true
        //   row 1: severity_text="ERROR", code.namespace="test" -> false AND false -> false
        //   row 2: severity_text="WARN", code.namespace="main" -> true AND true -> true
        //
        // Note: attribute str values are dictionary-encoded, so we need dict downcast enabled.

        let left = root_eval(col(consts::SEVERITY_TEXT).eq(lit("WARN")));
        let right = attrs_eval_dict_downcast(
            AttributesIdentifier::Record(RecordScope::Signal),
            "code.namespace",
            col(VALUE_COLUMN_NAME).eq(lit("main")),
        );

        let mut op = ScopedExpr::BitmapAnd(Box::new(left), Box::new(right));

        // test execute_as_id_mask
        let result = op.execute_as_id_mask(&otap, &eval_ctx, &mut pool).unwrap();

        match &result.mask {
            IdMask::Some(bitmap) => {
                assert!(bitmap.contains(0));
                assert!(!bitmap.contains(1));
                assert!(bitmap.contains(2));
            }
            other => panic!("expected IdMask::Some, got {other:?}"),
        }

        // test execute_as_value
        let mut op2 = ScopedExpr::BitmapAnd(
            Box::new(root_eval(col(consts::SEVERITY_TEXT).eq(lit("WARN")))),
            Box::new(attrs_eval_dict_downcast(
                AttributesIdentifier::Record(RecordScope::Signal),
                "code.namespace",
                col(VALUE_COLUMN_NAME).eq(lit("main")),
            )),
        );

        let result = op2.execute_as_value(&otap, &eval_ctx).unwrap().unwrap();
        assert_eq!(result.scope, DataScope::Record(RecordScope::Signal));
        let bool_arr = as_bool_arr(&result);
        assert_eq!(bool_arr.len(), 3);
        assert!(bool_arr.value(0));
        assert!(!bool_arr.value(1));
        assert!(bool_arr.value(2));
    }

    #[test]
    fn test_bitmap_or_with_missing_data() {
        let otap = test_logs_data();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut pool = IdBitmapPool::new();

        // attributes["nonexistent"] == "x" OR severity_text == "WARN"
        //
        // Left side: "nonexistent" attribute doesn't exist -> IdMask::None
        // Right side: severity_text == "WARN" -> rows 0 and 2 pass
        // OR result: should be rows 0 and 2

        let left = attrs_eval(
            AttributesIdentifier::Record(RecordScope::Signal),
            "nonexistent",
            col(VALUE_COLUMN_NAME).eq(lit("x")),
        );
        let right = root_eval(col(consts::SEVERITY_TEXT).eq(lit("WARN")));

        let mut op = ScopedExpr::BitmapOr(Box::new(left), Box::new(right));

        let result = op.execute_as_id_mask(&otap, &eval_ctx, &mut pool).unwrap();

        match &result.mask {
            IdMask::Some(bitmap) => {
                assert!(bitmap.contains(0));
                assert!(!bitmap.contains(1));
                assert!(bitmap.contains(2));
            }
            other => panic!("expected IdMask::Some, got {other:?}"),
        }
    }

    #[test]
    fn test_bitmap_not() {
        let otap = test_logs_data();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut pool = IdBitmapPool::new();

        // NOT(severity_text == "WARN")
        //
        // severity_text == "WARN" matches rows 0 and 2
        // NOT of that should match only row 1

        let inner = root_eval(col(consts::SEVERITY_TEXT).eq(lit("WARN")));
        let mut op = ScopedExpr::BitmapNot(Box::new(inner));

        let result = op.execute_as_id_mask(&otap, &eval_ctx, &mut pool).unwrap();

        match &result.mask {
            IdMask::NotSome(bitmap) => {
                // NotSome means "everything except what's in the bitmap"
                // The inner produced Some({0, 2}), so NOT is NotSome({0, 2})
                assert!(bitmap.contains(0));
                assert!(!bitmap.contains(1));
                assert!(bitmap.contains(2));
            }
            other => panic!("expected IdMask::NotSome, got {other:?}"),
        }

        // Also verify via execute_as_value
        let mut op2 = ScopedExpr::BitmapNot(Box::new(root_eval(
            col(consts::SEVERITY_TEXT).eq(lit("WARN")),
        )));
        let result = op2.execute_as_value(&otap, &eval_ctx).unwrap().unwrap();
        let bool_arr = as_bool_arr(&result);
        assert_eq!(bool_arr.len(), 3);
        assert!(!bool_arr.value(0));
        assert!(bool_arr.value(1));
        assert!(!bool_arr.value(2));
    }

    #[test]
    fn test_compound_bitmap_and_chain() {
        let otap = test_logs_data();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut pool = IdBitmapPool::new();

        // attributes["code.namespace"] == "main"
        //   AND attributes["code.line.number"] == 42  (int comparison)
        //   AND severity_text == "WARN"
        //
        // Data:
        //   row 0: namespace="main", line=42, severity="WARN" -> true
        //   row 1: namespace="test", line=100, severity="ERROR" -> false
        //   row 2: namespace="main", line=7, severity="WARN" -> false (line != 42)

        // Note: attribute str values are dictionary-encoded, so we need dict downcast.
        // Attribute int values are stored in the "int" column (Int64).
        let attr_namespace = attrs_eval_dict_downcast(
            AttributesIdentifier::Record(RecordScope::Signal),
            "code.namespace",
            col(VALUE_COLUMN_NAME).eq(lit("main")),
        );
        let attr_line = attrs_eval_dict_downcast(
            AttributesIdentifier::Record(RecordScope::Signal),
            "code.line.number",
            col(VALUE_COLUMN_NAME).eq(lit(42i64)),
        );
        let severity = root_eval(col(consts::SEVERITY_TEXT).eq(lit("WARN")));

        // Build: (namespace == "main" AND line == 42) AND severity == "WARN"
        let inner_and = ScopedExpr::BitmapAnd(Box::new(attr_namespace), Box::new(attr_line));
        let mut op = ScopedExpr::BitmapAnd(Box::new(inner_and), Box::new(severity));

        let result = op.execute_as_id_mask(&otap, &eval_ctx, &mut pool).unwrap();

        match &result.mask {
            IdMask::Some(bitmap) => {
                assert!(bitmap.contains(0), "row 0 should match");
                assert!(!bitmap.contains(1), "row 1 should not match");
                assert!(!bitmap.contains(2), "row 2 should not match (line != 42)");
            }
            other => panic!("expected IdMask::Some, got {other:?}"),
        }
    }

    /// Scenario: JoinAndEval with And short-circuit skips the right child and join
    /// when the left child evaluates to all-false.
    /// Guarantees: when the left child of a cross-scope AND produces no true values,
    /// the result is all-false without evaluating the right child or performing the join.
    #[test]
    fn test_join_and_eval_and_short_circuit() {
        let otap = test_logs_data();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);

        // Left child: severity_text == "NONEXISTENT" -> all false for all 3 rows
        let left_child = root_eval(col(consts::SEVERITY_TEXT).eq(lit("NONEXISTENT")));

        // Right child: attributes["code.namespace"] == "main"
        let right_child = attrs_eval_dict_downcast(
            AttributesIdentifier::Record(RecordScope::Signal),
            "code.namespace",
            // will panic if actually evaluated
            always_panic().call(vec![col(VALUE_COLUMN_NAME)]),
        );

        let mut op = ScopedExpr::JoinAndEval {
            children: vec![left_child, right_child],
            default_null_children: false,
            align_children_to_record: false,
            short_circuit: Some(ShortCircuitStrategy::And),
            eval: LeafEval::new_df_expr(
                col(arg_column_name(0)).and(col(arg_column_name(1))),
                false,
            )
            .unwrap(),
        };

        let result = op.execute_as_value(&otap, &eval_ctx).unwrap().unwrap();

        // Short-circuit should produce a scalar false
        match &result.values {
            ColumnarValue::Scalar(ScalarValue::Boolean(Some(false))) => {}
            other => panic!("expected scalar false from AND short-circuit, got {other:?}"),
        }
    }

    /// Scenario: JoinAndEval with Or short-circuit skips the right child and join
    /// when the left child evaluates to all-true.
    /// Guarantees: when the left child of a cross-scope OR produces all-true values,
    /// the result is all-true without evaluating the right child or performing the join.
    #[test]
    fn test_join_and_eval_or_short_circuit() {
        let otap = test_logs_data();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);

        // Left child: severity_number > 0 -> all true for all 3 rows
        let left_child = root_eval(col(consts::SEVERITY_NUMBER).gt(lit(0)));

        // Right child: attributes["code.namespace"] == "main"
        let right_child = attrs_eval_dict_downcast(
            AttributesIdentifier::Record(RecordScope::Signal),
            "code.namespace",
            // will panic if actually evaluated
            always_panic().call(vec![col(VALUE_COLUMN_NAME)]),
        );

        let mut op = ScopedExpr::JoinAndEval {
            children: vec![left_child, right_child],
            default_null_children: false,
            align_children_to_record: false,
            short_circuit: Some(ShortCircuitStrategy::Or),
            eval: LeafEval::new_df_expr(col(arg_column_name(0)).or(col(arg_column_name(1))), false)
                .unwrap(),
        };

        let result = op.execute_as_value(&otap, &eval_ctx).unwrap().unwrap();

        // Short-circuit should produce a scalar true
        match &result.values {
            ColumnarValue::Scalar(ScalarValue::Boolean(Some(true))) => {}
            other => panic!("expected scalar true from OR short-circuit, got {other:?}"),
        }
    }

    /// Scenario: JoinAndEval with And short-circuit does not fire when the left
    /// child has mixed true/false values.
    /// Guarantees: when the left child has at least one true value, normal
    /// join-and-eval executes and the combined result reflects both children.
    #[test]
    fn test_join_and_eval_no_short_circuit_on_mixed_values() {
        let otap = test_logs_data();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);

        // Left child: severity_text == "WARN" -> rows 0,2 true, row 1 false (mixed)
        let left_child = root_eval(col(consts::SEVERITY_TEXT).eq(lit("WARN")));

        // Right child: attributes["code.namespace"] == "main" -> rows 0,2 true, row 1 false
        let right_child = attrs_eval_dict_downcast(
            AttributesIdentifier::Record(RecordScope::Signal),
            "code.namespace",
            col(VALUE_COLUMN_NAME).eq(lit("main")),
        );

        let mut op = ScopedExpr::JoinAndEval {
            children: vec![left_child, right_child],
            default_null_children: false,
            align_children_to_record: false,
            short_circuit: Some(ShortCircuitStrategy::And),
            eval: LeafEval::new_df_expr(
                col(arg_column_name(0)).and(col(arg_column_name(1))),
                false,
            )
            .unwrap(),
        };

        let result = op.execute_as_value(&otap, &eval_ctx).unwrap().unwrap();

        // Should NOT short-circuit -- should produce a full array result
        let bool_arr = as_bool_arr(&result);
        assert_eq!(bool_arr.len(), 3);
        // rows 0 and 2 have severity_text="WARN" AND code.namespace="main"
        assert!(bool_arr.value(0));
        assert!(!bool_arr.value(1));
        assert!(bool_arr.value(2));
    }

    #[test]
    /// Scenario: JoinAndEval with Or short circuit does not fire when the left
    /// child has a non-root scope (e.g. attributes)
    /// Guarantees: we don't erroneously interpret "all present attributes" passing
    /// some predicate meaning that all root rows actually have these attributes
    fn test_join_or_eval_no_short_circuit_on_non_root_scoped_left() {
        let otap = test_logs_data();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);

        // something scoped to attributes that will pass for all rows having the attribute
        let left_child = attrs_eval(
            AttributesIdentifier::Record(RecordScope::Signal),
            "exception.type",
            col(VALUE_COLUMN_NAME).eq(lit("java.net.IOException")),
        );

        let right_child = root_eval(col(consts::SEVERITY_TEXT).eq(lit("ERROR")));
        let mut op = ScopedExpr::JoinAndEval {
            children: vec![left_child, right_child],
            default_null_children: false,
            align_children_to_record: false,
            short_circuit: Some(ShortCircuitStrategy::Or),
            eval: LeafEval::new_df_expr(col(arg_column_name(0)).or(col(arg_column_name(1))), false)
                .unwrap(),
        };

        let result = op.execute_as_value(&otap, &eval_ctx).unwrap().unwrap();

        // we should be returning a selection vec, not a scalar (which is returned by short-circuit)
        assert!(!matches!(result.values, ColumnarValue::Scalar(_)));
    }

    /// Scenario: expression with source data scope of data point is evaluated, but the
    /// data point type is not populated on the eval context
    /// Guarantees: the expected error is returned
    #[test]
    fn test_eval_for_data_point_with_missing_data_point_type_in_context() {
        let mut expr = ScopedExpr::Eval {
            scope: DataScope::Record(RecordScope::Child(ChildRecordKind::DataPoint)),
            eval: LeafEval::new_df_expr(col(consts::FLAGS), false).unwrap(),
        };

        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        assert!(eval_ctx.data_point_type().is_none());

        let err = expr
            .execute_as_value(&test_logs_data(), &eval_ctx)
            .unwrap_err();

        let err_msg = err.to_string();
        assert!(
            err_msg.contains("Expr planned with source DataScope Record(Child(DataPoint)) but no data_point_type in eval context"),
            "unexpected error message {err_msg}"
        )
    }
}
