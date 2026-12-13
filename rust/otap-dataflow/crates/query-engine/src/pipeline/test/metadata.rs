// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! This test suite contains tests exercising the function library that accesses batch metadata.
//!
//! Note that many of the tests in this module are manually creating both the `Metadata` (required
//! to be populated on the execution state) and the `NodeBindings` (required to be populated on
//! `PipelineOptions` for planning). Because of this, these test cases only cover the evaluation of
//! the pipeline. Some Additional test coverage must exist on the DFE node implementations to
//! ensure that these are properly populated when the query-engine is embedded within some
//! pipeline component.
//!

use std::sync::Arc;

use otel_arrow_contrib_data_engine_kql_parser::Parser;
use otel_arrow_dfe_config::ContextEntryName;
use otel_arrow_dfe_config::context::transport_headers::{TransportHeader, ValueKind};
use otel_arrow_dfe_engine::pdata_context::{
    ContextDomain, ContextEntrySelector, ContextEntrySelectorForm, ContextEntryTake,
    ContextEntryTarget, ContextMaterializationPlan, ContextNameMatching, Metadata, NodeBindings,
    ValueRead,
};
use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::*;
use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::*;
use otel_arrow_dfe_pdata::testing::round_trip::{otap_to_otlp, otlp_to_otap, to_logs_data};
use otel_arrow_dfe_pdata::{OtapArrowRecords, OtapPayloadHelpers};
use otel_arrow_dfe_query_engine_languages::opl::parser::OplParser;

use crate::parser::default_parser_options;
use crate::pipeline::state::ExecutionState;
use crate::pipeline::{Pipeline, PipelineOptions, SignalContext, SignalKind};

/// create a simple logs batch with one record
fn create_single_row_log_batch(attributes: Vec<KeyValue>) -> OtapArrowRecords {
    otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(vec![
        LogRecord::build()
            .event_name("hello.world")
            .attributes(attributes)
            .finish(),
    ])))
}

/// create a logs batch with multiple records
fn create_multi_row_log_batch(num_records: usize) -> OtapArrowRecords {
    let records: Vec<LogRecord> = (0..num_records)
        .map(|i| LogRecord::build().event_name(format!("event.{i}")).finish())
        .collect();
    otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(records)))
}

/// create node bindings with a selector for the given header name
fn node_bindings_for_transport_header(header_name: &str) -> NodeBindings {
    let context_entry_selector = ContextEntrySelector {
        target: ContextEntryTarget::Primitive {
            domain: ContextDomain::TransportHeader,
            name: ContextEntryName::try_from(header_name).unwrap(),
            matching: ContextNameMatching::Exact,
        },
        form: ContextEntrySelectorForm::StoredKeyValue,
        take: ContextEntryTake::First,
    };

    let context_materialization_plan = ContextMaterializationPlan::default();
    let value_read =
        ValueRead::compile_for_test(&context_entry_selector, &context_materialization_plan)
            .unwrap();
    let mut node_bindings = NodeBindings::default();
    node_bindings.set_value_reads(vec![value_read]);

    node_bindings
}

/// insert a new transport header into the metadata
///
/// note: does not replace existing with same name, so duplicates may be created.
fn add_transport_header(metadata: &mut Metadata, header_name: &str, header_value: &str) {
    let transport_header = TransportHeader::new(
        ContextEntryName::try_from(header_name).unwrap(),
        ValueKind::Text,
        header_value.as_bytes().to_vec().into_boxed_slice(),
    );

    let mut transport_headers = metadata.take_transport_headers().unwrap_or_default();
    transport_headers.push(transport_header);
    metadata.set_transport_headers(transport_headers);
}

async fn execute_pipeline(
    query: &str,
    pipeline_options: PipelineOptions,
    batch: OtapArrowRecords,
    metadata: Metadata,
) -> OtapArrowRecords {
    let mut exec_state = ExecutionState::new();
    exec_state.set_metadata(metadata);

    let parser_result = OplParser::parse_with_options(query, default_parser_options()).unwrap();
    let mut pipeline = Pipeline::new_with_options(parser_result.pipeline, pipeline_options);
    pipeline
        .execute_with_state(batch, &mut exec_state)
        .await
        .unwrap()
}

/// Scenario: a metadata access function is used as the predicate in the filter operator call to
/// keep/discard batches based on presence of a metadata transport header
/// Guarantees: the predicate correctly filters the result batches
#[tokio::test]
async fn test_simple_filter_batches_having_transport_header() {
    let header_name = "foo";
    let header_val = "bar";
    let pipeline_options = PipelineOptions {
        node_bindings: Arc::new(node_bindings_for_transport_header(header_name)),
        ..Default::default()
    };
    let mut metadata = Metadata::default();
    add_transport_header(&mut metadata, header_name, header_val);

    let input_batch = create_single_row_log_batch(Default::default());
    let query = "signals | where has_transport_header(\"foo\")";
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        metadata,
    )
    .await;

    // assert we kept all the rows:
    assert_eq!(result.num_items(), 1);

    // assert we return an empty batch (all rows filtered out) when the header isn't present
    let result_empty =
        execute_pipeline(query, pipeline_options, input_batch, Metadata::default()).await;
    assert!(result_empty.is_empty())
}

/// Scenario: a metadata access function is used as the predicate in the filter operator call to
/// keep/discard batches based on presence of a metadata transport header, and then the predicate
/// is inverted using "not".
/// Guarantees: the predicate correctly filters the result batches
#[tokio::test]
async fn test_filter_batches_not_having_transport_header() {
    let header_name = "foo";
    let header_val = "bar";
    let pipeline_options = PipelineOptions {
        node_bindings: Arc::new(node_bindings_for_transport_header(header_name)),
        ..Default::default()
    };
    let mut metadata = Metadata::default();
    add_transport_header(&mut metadata, header_name, header_val);

    let input_batch = create_single_row_log_batch(Default::default());
    let query = "signals | where not(has_transport_header(\"foo\"))";
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        metadata,
    )
    .await;

    // assert we kept all the rows:
    assert!(result.is_empty());

    // assert we return an empty batch (all rows filtered out) when the header isn't present
    let result_empty =
        execute_pipeline(query, pipeline_options, input_batch, Metadata::default()).await;
    assert_eq!(result_empty.num_items(), 1);
}

/// Scenario: a complex predicate is evaluated combining invocation of metadata-oriented function
/// and other logical expressions
/// Guarantees: the predicate correctly filters the result batches
#[tokio::test]
async fn test_complex_filter_batches_by_metadata() {
    let header_name = "foo";
    let header_val = "bar";
    let pipeline_options = PipelineOptions {
        node_bindings: Arc::new(node_bindings_for_transport_header(header_name)),
        ..Default::default()
    };
    let query =
        "signals | where attributes[\"attr.1\"] == \"val\" or has_transport_header(\"foo\")";

    // this should match on the metadata
    let mut metadata = Metadata::default();
    add_transport_header(&mut metadata, header_name, header_val);
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        create_single_row_log_batch(vec![KeyValue::new("attr.1", AnyValue::new_string("no"))]),
        metadata,
    )
    .await;
    assert_eq!(result.num_items(), 1);

    // this should match on the attribute, but not the header
    let metadata = Metadata::default();
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        create_single_row_log_batch(vec![KeyValue::new("attr.1", AnyValue::new_string("val"))]),
        metadata,
    )
    .await;
    assert_eq!(result.num_items(), 1);

    // this should not match because it has neither attr nor header
    let metadata = Metadata::default();
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        create_single_row_log_batch(vec![KeyValue::new("attr.1", AnyValue::new_string("no"))]),
        metadata,
    )
    .await;
    assert!(result.is_empty())
}

/// Scenario: Assign the value of the metadata access function (has_transport_header) invocation to
/// an attribute
/// Guarantees: this type of expression correctly assigns the attribute
#[tokio::test]
async fn test_simple_assign_transport_header_presence_as_property() {
    let header_name = "foo";
    let header_val = "bar";
    let pipeline_options = PipelineOptions {
        node_bindings: Arc::new(node_bindings_for_transport_header(header_name)),
        ..Default::default()
    };

    // assert it assigns "true" when it has the header
    let mut metadata = Metadata::default();
    add_transport_header(&mut metadata, header_name, header_val);
    let result = execute_pipeline(
        "signals | set attributes[\"has_header\"] = has_transport_header(\"foo\")",
        pipeline_options.clone(),
        create_single_row_log_batch(Default::default()),
        metadata,
    )
    .await;

    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("wrong signal type")
    };
    let attr = &result.resource_logs[0].scope_logs[0].log_records[0].attributes[0];
    assert_eq!(attr, &KeyValue::new("has_header", AnyValue::new_bool(true)));

    // assert it returns false when we don't have the header
    let result = execute_pipeline(
        "signals | set attributes[\"has_header\"] = has_transport_header(\"foo\")",
        pipeline_options,
        create_single_row_log_batch(Default::default()),
        Metadata::default(),
    )
    .await;

    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("wrong signal type")
    };
    let attr = &result.resource_logs[0].scope_logs[0].log_records[0].attributes[0];
    assert_eq!(
        attr,
        &KeyValue::new("has_header", AnyValue::new_bool(false))
    );
}

#[tokio::test]
async fn test_batch_metadata_function_result_used_as_function_argument() {
    let header_name = "foo";
    let header_val = "bar";
    let pipeline_options = PipelineOptions {
        node_bindings: Arc::new(node_bindings_for_transport_header(header_name)),
        signal_context: SignalContext::Single(SignalKind::Logs),
        ..Default::default()
    };

    // this should return a non-null "true", the result from coalesce will not be "false"
    let query = "logs | where coalesce(has_transport_header(\"foo\"), false)";

    let mut metadata = Metadata::default();
    add_transport_header(&mut metadata, header_name, header_val);
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        create_multi_row_log_batch(3),
        metadata,
    )
    .await;

    // assert we kept all the rows:
    assert_eq!(result.num_items(), 3);

    // do the same test, this time with more args... body should be null on the input batch,
    // so the first arg will resolve to null and the from coalesce will be the "true" from the
    // call to has_transport_header
    let query = "logs | where coalesce(body, has_transport_header(\"foo\"), false)";

    let mut metadata = Metadata::default();
    add_transport_header(&mut metadata, header_name, header_val);
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        create_multi_row_log_batch(3),
        metadata,
    )
    .await;

    // assert we kept all the rows:
    assert_eq!(result.num_items(), 3);

    // same test as above, but just with a different argument order. The arguments
    // it will have to "join" to call the function are swapped, but it should stil
    // evaluate correctly
    let query = "logs | where coalesce(has_transport_header(\"foo\"), body, false)";

    let mut metadata = Metadata::default();
    add_transport_header(&mut metadata, header_name, header_val);
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        create_multi_row_log_batch(3),
        metadata,
    )
    .await;

    // assert we kept all the rows:
    assert_eq!(result.num_items(), 3);
}

/// Scenario: Use the value of the metadata access function as one side of an "and" expression
/// Guarantees: this type of expression correctly evaluates
#[tokio::test]
async fn test_metadata_access_function_result_used_in_and_expr() {
    let header_name = "foo";
    let header_val = "bar";
    let pipeline_options = PipelineOptions {
        node_bindings: Arc::new(node_bindings_for_transport_header(header_name)),
        signal_context: SignalContext::Single(SignalKind::Logs),
        ..Default::default()
    };

    let mut metadata = Metadata::default();
    add_transport_header(&mut metadata, header_name, header_val);

    let input_batch =
        create_single_row_log_batch(vec![KeyValue::new("x", AnyValue::new_string("y"))]);

    let result = execute_pipeline(
        "logs | where event_name == \"hello.world\" and has_transport_header(\"foo\")",
        pipeline_options.clone(),
        input_batch.clone(),
        metadata.clone(),
    )
    .await;

    // assert kept all results are kept
    assert_eq!(result.num_items(), 1);

    let result = execute_pipeline(
        "logs | where event_name == \"goodbye.world\" and has_transport_header(\"foo\")",
        pipeline_options.clone(),
        input_batch.clone(),
        metadata.clone(),
    )
    .await;

    // assert eliminated because left did not pass predicate
    assert!(result.is_empty());

    let result = execute_pipeline(
        "logs | where event_name == \"hello.world\" and has_transport_header(\"foo\")",
        pipeline_options,
        input_batch.clone(),
        Metadata::default(),
    )
    .await;

    // assert eliminated because right did not pass predicate
    assert!(result.is_empty());
}

/// Scenario: Use the value of the metadata access function as one side of an "or" expression
/// Guarantees: this type of expression correctly evaluates
#[tokio::test]
async fn test_metadata_access_function_result_used_in_or_expr() {
    let header_name = "foo";
    let header_val = "bar";
    let pipeline_options = PipelineOptions {
        node_bindings: Arc::new(node_bindings_for_transport_header(header_name)),
        signal_context: SignalContext::Single(SignalKind::Logs),
        ..Default::default()
    };

    let mut metadata = Metadata::default();
    add_transport_header(&mut metadata, header_name, header_val);

    let input_batch =
        create_single_row_log_batch(vec![KeyValue::new("x", AnyValue::new_string("y"))]);

    let result = execute_pipeline(
        "logs | where event_name == \"hello.world\" or has_transport_header(\"foo\")",
        pipeline_options.clone(),
        input_batch.clone(),
        metadata.clone(),
    )
    .await;

    // assert kept all results are kept
    assert_eq!(result.num_items(), 1);

    let result = execute_pipeline(
        "logs | where event_name == \"goodbye.world\" or has_transport_header(\"foo\")",
        pipeline_options.clone(),
        input_batch.clone(),
        metadata.clone(),
    )
    .await;

    // assert kept because right side passes predicate
    assert_eq!(result.num_items(), 1);

    let result = execute_pipeline(
        "logs | where event_name == \"hello.world\" or has_transport_header(\"foo\")",
        pipeline_options.clone(),
        input_batch.clone(),
        Metadata::default(),
    )
    .await;

    // assert kept because the left side passes the predicate
    assert_eq!(result.num_items(), 1);

    let result = execute_pipeline(
        "logs | where event_name == \"goodbye.world\" or has_transport_header(\"foo\")",
        pipeline_options,
        input_batch.clone(),
        Metadata::default(),
    )
    .await;

    // assert eliminated because left & right of predicate are both false
    assert!(result.is_empty());
}

/// Execute the query on a log record having the attributes `a = "1"` and `b = "2"`, with or
/// without the transport header "foo" in the batch metadata, and return the attributes of the
/// log record in the result, sorted by key.
async fn execute_on_log_attrs(query: &str, with_header: bool) -> Vec<KeyValue> {
    execute_on_given_log_attrs(
        query,
        vec![
            KeyValue::new("a", AnyValue::new_string("1")),
            KeyValue::new("b", AnyValue::new_string("2")),
        ],
        with_header,
    )
    .await
}

/// Execute the query on a log record having the given attributes, with or without the transport
/// header "foo" in the batch metadata, and return the attributes of the log record in the
/// result, sorted by key.
async fn execute_on_given_log_attrs(
    query: &str,
    attributes: Vec<KeyValue>,
    with_header: bool,
) -> Vec<KeyValue> {
    let pipeline_options = PipelineOptions {
        node_bindings: Arc::new(node_bindings_for_transport_header("foo")),
        ..Default::default()
    };
    let mut metadata = Metadata::default();
    if with_header {
        add_transport_header(&mut metadata, "foo", "bar");
    }
    let input_batch = create_single_row_log_batch(attributes);

    let result = execute_pipeline(query, pipeline_options, input_batch, metadata).await;
    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("wrong signal type")
    };
    let log_records = &result.resource_logs[0].scope_logs[0].log_records;
    assert_eq!(log_records.len(), 1, "the log record should not be removed");
    let mut attrs = log_records[0].attributes.clone();
    attrs.sort_by(|left, right| left.key.cmp(&right.key));
    attrs
}

/// Scenario: a metadata access function is the predicate of a filter in a nested attributes
/// pipeline, on its own and inverted with "not"
/// Guarantees: all of the attributes are kept or removed depending on whether the batch has the
/// transport header, and the log record itself is kept
#[tokio::test]
async fn test_filter_nested_attrs_by_transport_header() {
    let all_attrs = vec![
        KeyValue::new("a", AnyValue::new_string("1")),
        KeyValue::new("b", AnyValue::new_string("2")),
    ];

    let query = "signals | apply attributes { where has_transport_header(\"foo\") }";
    assert_eq!(execute_on_log_attrs(query, true).await, all_attrs);
    assert_eq!(execute_on_log_attrs(query, false).await, vec![]);

    let query = "signals | apply attributes { where not(has_transport_header(\"foo\")) }";
    assert_eq!(execute_on_log_attrs(query, true).await, vec![]);
    assert_eq!(execute_on_log_attrs(query, false).await, all_attrs);
}

/// Scenario: coalesce uses a transport header as the fallback for an untyped or Boolean null.
/// Guarantees: each form keeps the selected attribute when the header exists and otherwise
/// removes it while preserving the parent record.
#[tokio::test]
async fn test_filter_nested_attrs_coalesce_null_with_header() {
    for with_header in [true, false] {
        let expected = if with_header {
            vec![KeyValue::new("b", AnyValue::new_string("2"))]
        } else {
            vec![]
        };
        for arg in ["null as Boolean", "null"] {
            let query = format!(
                r#"signals | apply attributes {{ where key == "b" | where coalesce({arg}, has_transport_header("foo")) }}"#
            );
            assert_eq!(
                execute_on_log_attrs(&query, with_header).await,
                expected,
                "{query}"
            );
        }
    }
}

/// Scenario: a string comparison passed to coalesce is null for individual attribute rows
/// or reads a string column absent from the whole batch.
/// Guarantees: only missing comparison values use the header fallback, even when it is true.
#[tokio::test]
async fn test_filter_nested_attrs_coalesce_nullable_comparison() {
    let query = r#"signals | apply attributes { where coalesce(value == "1", has_transport_header("foo")) }"#;
    let a = KeyValue::new("a", AnyValue::new_string("1"));
    let b = KeyValue::new("b", AnyValue::new_string("2"));
    let n = KeyValue::new("n", AnyValue::new_int(5));
    let mixed = vec![a.clone(), b, n.clone()];
    assert_eq!(
        execute_on_given_log_attrs(query, mixed.clone(), false).await,
        vec![a.clone()]
    );
    assert_eq!(
        execute_on_given_log_attrs(query, mixed, true).await,
        vec![a, n.clone()]
    );
    assert_eq!(
        execute_on_given_log_attrs(query, vec![n.clone()], true).await,
        vec![n]
    );
}

/// Scenario: a metadata access function is combined with a predicate on the attribute key using
/// "and"/"or" in the filter of a nested attributes pipeline
/// Guarantees: the combined predicate is planned and evaluated per attribute, with the metadata
/// function's result applying to every attribute
#[tokio::test]
async fn test_filter_nested_attrs_by_transport_header_and_key() {
    let attr_a = KeyValue::new("a", AnyValue::new_string("1"));
    let attr_b = KeyValue::new("b", AnyValue::new_string("2"));

    let query =
        "signals | apply attributes { where key == \"a\" and has_transport_header(\"foo\") }";
    assert_eq!(
        execute_on_log_attrs(query, true).await,
        vec![attr_a.clone()]
    );
    assert_eq!(execute_on_log_attrs(query, false).await, vec![]);

    let query =
        "signals | apply attributes { where key == \"a\" or has_transport_header(\"foo\") }";
    assert_eq!(
        execute_on_log_attrs(query, true).await,
        vec![attr_a.clone(), attr_b]
    );
    assert_eq!(execute_on_log_attrs(query, false).await, vec![attr_a]);
}

/// Scenario: a metadata access function is the condition of an "if" in a nested attributes
/// pipeline, and its result is assigned to the attribute values
/// Guarantees: the branch is applied to every attribute only when the batch has the transport
/// header, and the assigned value is the function's result for every attribute
#[tokio::test]
async fn test_conditional_and_assign_nested_attrs_by_transport_header() {
    let query =
        "signals | apply attributes { if (has_transport_header(\"foo\")) { set value = \"x\" } }";
    assert_eq!(
        execute_on_log_attrs(query, true).await,
        vec![
            KeyValue::new("a", AnyValue::new_string("x")),
            KeyValue::new("b", AnyValue::new_string("x")),
        ]
    );
    assert_eq!(
        execute_on_log_attrs(query, false).await,
        vec![
            KeyValue::new("a", AnyValue::new_string("1")),
            KeyValue::new("b", AnyValue::new_string("2")),
        ]
    );

    let query = "signals | apply attributes { set value = has_transport_header(\"foo\") }";
    for with_header in [true, false] {
        assert_eq!(
            execute_on_log_attrs(query, with_header).await,
            vec![
                KeyValue::new("a", AnyValue::new_bool(with_header)),
                KeyValue::new("b", AnyValue::new_bool(with_header)),
            ]
        );
    }
}

/// Scenario: an attribute assignment casts a disjunction of a batch predicate and a key check.
/// Guarantees: every assigned value is a string, including when the batch predicate makes
/// the disjunction true for every attribute.
#[tokio::test]
async fn test_cast_short_circuit_result_in_nested_attrs() {
    let query = r#"signals | apply attributes { set value = (has_transport_header("foo") or key == "a") as String }"#;
    for (with_header, expected_b) in [(true, "true"), (false, "false")] {
        assert_eq!(
            execute_on_log_attrs(query, with_header).await,
            vec![
                KeyValue::new("a", AnyValue::new_string("true")),
                KeyValue::new("b", AnyValue::new_string(expected_b)),
            ]
        );
    }
}

/// Scenario: the signal type check ("is Log"/"is Span") is the predicate of a filter in a nested
/// attributes pipeline, on its own and combined with a predicate on the attribute key
/// Guarantees: the check is evaluated on the signal type of the batch containing the attributes
#[tokio::test]
async fn test_filter_nested_attrs_by_signal_type() {
    let attr_a = KeyValue::new("a", AnyValue::new_string("1"));
    let attr_b = KeyValue::new("b", AnyValue::new_string("2"));

    let query = "signals | apply attributes { where is Log }";
    assert_eq!(
        execute_on_log_attrs(query, false).await,
        vec![attr_a.clone(), attr_b.clone()]
    );

    let query = "signals | apply attributes { where is Span }";
    assert_eq!(execute_on_log_attrs(query, false).await, vec![]);

    let query = "signals | apply attributes { where key == \"a\" and is Log }";
    assert_eq!(
        execute_on_log_attrs(query, false).await,
        vec![attr_a.clone()]
    );

    let query = "signals | apply attributes { where key == \"a\" or is Span }";
    assert_eq!(execute_on_log_attrs(query, false).await, vec![attr_a]);
}

/// Scenario: "not" is applied to a predicate on the attribute key combined with a metadata
/// access function using "and"/"or" in the filter of a nested attributes pipeline
/// Guarantees: the combined predicate is inverted per attribute, with the metadata function's
/// result applying to every attribute
#[tokio::test]
async fn test_filter_nested_attrs_by_negated_transport_header_and_key() {
    let attr_a = KeyValue::new("a", AnyValue::new_string("1"));
    let attr_b = KeyValue::new("b", AnyValue::new_string("2"));

    let query =
        "signals | apply attributes { where not(key == \"a\" and has_transport_header(\"foo\")) }";
    assert_eq!(
        execute_on_log_attrs(query, true).await,
        vec![attr_b.clone()]
    );
    assert_eq!(
        execute_on_log_attrs(query, false).await,
        vec![attr_a, attr_b.clone()]
    );

    let query =
        "signals | apply attributes { where not(key == \"a\" or has_transport_header(\"foo\")) }";
    assert_eq!(execute_on_log_attrs(query, true).await, vec![]);
    assert_eq!(execute_on_log_attrs(query, false).await, vec![attr_b]);
}

/// Scenario: a negated Boolean comparison runs on Boolean and string attributes.
/// Guarantees: both comparisons keep the string attribute whose Boolean value is null.
#[tokio::test]
async fn test_filter_nested_attrs_negated_boolean_comparison() {
    let false_attr = KeyValue::new("f", AnyValue::new_bool(false));
    let string_attr = KeyValue::new("s", AnyValue::new_string("x"));
    let true_attr = KeyValue::new("t", AnyValue::new_bool(true));
    let attrs = vec![false_attr.clone(), string_attr.clone(), true_attr.clone()];

    for (literal, expected) in [
        (false, vec![string_attr.clone(), true_attr]),
        (true, vec![false_attr, string_attr]),
    ] {
        let query = format!("signals | apply attributes {{ where not(value == {literal}) }}");
        assert_eq!(
            execute_on_given_log_attrs(&query, attrs.clone(), false).await,
            expected,
            "{query}"
        );
    }
}

/// Scenario: a predicate whose result is null for some attributes (comparing the value of an int
/// attribute to a string) is combined with a signal type check that is always true ("and is
/// Log") or always false ("or is Span"), on its own and inverted with "not"
/// Guarantees: combining the predicate with the signal type check does not change which
/// attributes pass it. A null result does not match the predicate, so it passes once inverted.
#[tokio::test]
async fn test_filter_nested_attrs_null_result_combined_with_signal_type() {
    let attr_a = KeyValue::new("a", AnyValue::new_string("1"));
    let attr_n = KeyValue::new("n", AnyValue::new_int(5));
    let attrs = vec![attr_a.clone(), attr_n.clone()];

    for predicate in [
        r#"value == "1""#,
        r#"value == "1" and is Log"#,
        r#"value == "1" or is Span"#,
    ] {
        let query = format!("signals | apply attributes {{ where {predicate} }}");
        assert_eq!(
            execute_on_given_log_attrs(&query, attrs.clone(), false).await,
            vec![attr_a.clone()],
            "unexpected result for {query}"
        );

        let query = format!("signals | apply attributes {{ where not({predicate}) }}");
        assert_eq!(
            execute_on_given_log_attrs(&query, attrs.clone(), false).await,
            vec![attr_n.clone()],
            "unexpected result for {query}"
        );
    }
}

/// Scenario: the same predicates as above on a batch whose attributes are all ints, so the
/// string value column the predicate compares is absent from the attributes batch
/// Guarantees: the absent data does not match the predicate, so no attribute passes it and all
/// of them pass once inverted, including when combined with a signal type check by "or"
#[tokio::test]
async fn test_filter_nested_attrs_absent_column_combined_with_signal_type() {
    let attrs = vec![KeyValue::new("n", AnyValue::new_int(5))];

    let query = r#"signals | apply attributes { where value == "1" or is Log }"#;
    assert_eq!(
        execute_on_given_log_attrs(query, attrs.clone(), false).await,
        attrs
    );

    for predicate in [
        r#"value == "1""#,
        r#"value == "1" and is Log"#,
        r#"value == "1" or is Span"#,
    ] {
        let query = format!("signals | apply attributes {{ where {predicate} }}");
        assert_eq!(
            execute_on_given_log_attrs(&query, attrs.clone(), false).await,
            vec![],
            "unexpected result for {query}"
        );

        let query = format!("signals | apply attributes {{ where not({predicate}) }}");
        assert_eq!(
            execute_on_given_log_attrs(&query, attrs.clone(), false).await,
            attrs,
            "unexpected result for {query}"
        );
    }
}

/// Scenario: the value of attributes of different types is compared to the result of a metadata
/// access function, with and without a bool attribute in the batch, on its own and inverted with
/// "not"
/// Guarantees: only bool attributes can be equal to the function's result. The comparison does
/// not match the attributes of other types, so they pass once it is inverted.
#[tokio::test]
async fn test_filter_nested_attrs_value_compared_to_batch_expr() {
    let attr_b = KeyValue::new("b", AnyValue::new_bool(false));
    let attr_n = KeyValue::new("n", AnyValue::new_int(5));
    let attr_s = KeyValue::new("s", AnyValue::new_string("x"));
    let query = r#"signals | apply attributes { where value == has_transport_header("foo") }"#;
    let negated_query =
        r#"signals | apply attributes { where not(value == has_transport_header("foo")) }"#;

    let attrs = vec![attr_b.clone(), attr_n.clone(), attr_s.clone()];
    assert_eq!(
        execute_on_given_log_attrs(query, attrs.clone(), false).await,
        vec![attr_b.clone()]
    );
    assert_eq!(
        execute_on_given_log_attrs(query, attrs.clone(), true).await,
        vec![]
    );
    assert_eq!(
        execute_on_given_log_attrs(negated_query, attrs.clone(), false).await,
        vec![attr_n.clone(), attr_s.clone()]
    );
    assert_eq!(
        execute_on_given_log_attrs(negated_query, attrs, true).await,
        vec![attr_b, attr_n.clone(), attr_s.clone()]
    );

    // without a bool attribute, the bool value column is absent from the attributes batch
    let attrs = vec![attr_n, attr_s];
    assert_eq!(
        execute_on_given_log_attrs(query, attrs.clone(), false).await,
        vec![]
    );
    assert_eq!(
        execute_on_given_log_attrs(negated_query, attrs.clone(), false).await,
        attrs
    );
}

/// Scenario: an earlier attribute filter removes a row before a mixed batch predicate runs.
/// Guarantees: the later stage evaluates the current attributes without restoring removed rows.
#[tokio::test]
async fn test_nested_attrs_batch_predicate_uses_current_rows() {
    let query = r#"signals | apply attributes {
        where key == "a"
        | where key == "b" or has_transport_header("foo")
    }"#;
    assert_eq!(
        execute_on_log_attrs(query, true).await,
        vec![KeyValue::new("a", AnyValue::new_string("1"))]
    );
    assert!(execute_on_log_attrs(query, false).await.is_empty());
}

/// Scenario: a batch predicate filters attributes belonging to multiple log records.
/// Guarantees: all parent records remain and their attributes follow the header predicate.
#[tokio::test]
async fn test_nested_attrs_batch_predicate_preserves_multiple_records() {
    let pipeline_options = PipelineOptions {
        node_bindings: Arc::new(node_bindings_for_transport_header("foo")),
        ..Default::default()
    };
    let records = (0..2)
        .map(|i| {
            LogRecord::build()
                .event_name(format!("event.{i}"))
                .attributes(vec![KeyValue::new("a", AnyValue::new_string("1"))])
                .finish()
        })
        .collect();
    let input = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(records)));
    for with_header in [true, false] {
        let mut metadata = Metadata::default();
        if with_header {
            add_transport_header(&mut metadata, "foo", "bar");
        }
        let result = execute_pipeline(
            r#"signals | apply attributes { where has_transport_header("foo") }"#,
            pipeline_options.clone(),
            input.clone(),
            metadata,
        )
        .await;
        let OtlpProtoMessage::Logs(logs) = otap_to_otlp(&result) else {
            panic!("wrong signal type")
        };
        let records = &logs.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(records.len(), 2);
        for record in records {
            assert_eq!(record.attributes.len(), usize::from(with_header));
        }
    }
}

/// Scenario: a batch predicate is applied to a log record without attributes.
/// Guarantees: the record remains present with no attributes.
#[tokio::test]
async fn test_nested_attrs_batch_predicate_without_attributes() {
    let options = PipelineOptions {
        node_bindings: Arc::new(node_bindings_for_transport_header("foo")),
        ..Default::default()
    };
    let result = execute_pipeline(
        r#"signals | apply attributes { where has_transport_header("foo") }"#,
        options,
        create_single_row_log_batch(vec![]),
        Metadata::default(),
    )
    .await;
    let OtlpProtoMessage::Logs(logs) = otap_to_otlp(&result) else {
        panic!("wrong signal type")
    };
    let records = &logs.resource_logs[0].scope_logs[0].log_records;
    assert_eq!(records.len(), 1);
    assert!(records[0].attributes.is_empty());
}

/// Scenario: a string comparison has no input column, but a sibling key matches.
/// Guarantees: both groupings keep exactly the matching key on a log batch.
#[tokio::test]
async fn test_nested_attrs_or_grouping() {
    let n = KeyValue::new("n", AnyValue::new_int(5));
    let attrs = vec![n.clone(), KeyValue::new("m", AnyValue::new_int(2))];
    for predicate in [
        r#"value == "1" or (key == "n" or is Span)"#,
        r#"(value == "1" or key == "n") or is Span"#,
    ] {
        let query = format!("signals | apply attributes {{ where {predicate} }}");
        let result = execute_on_given_log_attrs(&query, attrs.clone(), false).await;
        assert_eq!(result, vec![n.clone()], "{query}");
    }
}

/// Scenario: a batch expression replaces both strings with a Boolean before a filter.
/// Guarantees: the filter cannot match an obsolete string and the parent record survives.
#[tokio::test]
async fn test_nested_attrs_filter_after_type_change() {
    let query = r#"signals | apply attributes {
        set value = has_transport_header("foo")
        | where value == "1"
    }"#;
    let result = execute_on_log_attrs(query, true).await;
    assert!(result.is_empty());
}

/// Scenario: a conditional replaces one of two strings with a Boolean and a later
/// filter compares both the old and new types.
/// Guarantees: only the updated key matches the Boolean and only the other key retains its string.
#[tokio::test]
async fn test_nested_attrs_conditional_type_change() {
    for (predicate, expected) in [
        (r#"value == "1""#, vec![]),
        (
            r#"value == "2""#,
            vec![KeyValue::new("b", AnyValue::new_string("2"))],
        ),
        (
            "value == true",
            vec![KeyValue::new("a", AnyValue::new_bool(true))],
        ),
    ] {
        let query = format!(
            r#"signals | apply attributes {{
            if (key == "a") {{ set value = has_transport_header("foo") }}
            | where {predicate}
        }}"#
        );
        assert_eq!(
            execute_on_log_attrs(&query, true).await,
            expected,
            "{query}"
        );
    }
}

/// Scenario: a negated comparison reads an absent string column on a log batch.
/// Guarantees: adding a false signal check preserves the assigned String value and type.
#[tokio::test]
async fn test_nested_attrs_cast_absent() {
    for predicate in [r#"not(value == "1" or is Span)"#, r#"not(value == "1")"#] {
        let query = format!("signals | apply attributes {{ set value = ({predicate}) as String }}");
        let attrs = vec![KeyValue::new("n", AnyValue::new_int(5))];
        let result = execute_on_given_log_attrs(&query, attrs, false).await;
        assert_eq!(
            result,
            vec![KeyValue::new("n", AnyValue::new_string("true"))],
            "{query}"
        );
    }
}

/// Scenario: a negated string comparison reads a null slot in a mixed batch.
/// Guarantees: adding a false signal check preserves both String results.
#[tokio::test]
async fn test_nested_attrs_cast_nullable() {
    for predicate in [r#"not(value == "1" or is Span)"#, r#"not(value == "1")"#] {
        let query = format!("signals | apply attributes {{ set value = ({predicate}) as String }}");
        let attrs = vec![
            KeyValue::new("n", AnyValue::new_int(5)),
            KeyValue::new("s", AnyValue::new_string("1")),
        ];
        let result = execute_on_given_log_attrs(&query, attrs, false).await;
        assert_eq!(
            result,
            vec![
                KeyValue::new("n", AnyValue::new_string("true")),
                KeyValue::new("s", AnyValue::new_string("false")),
            ],
            "{query}"
        );
    }
}

/// Scenario: AND and OR combine two row predicates, one of which has a null slot.
/// Guarantees: the cast sees the completed Boolean result on both rows.
#[tokio::test]
async fn test_nested_attrs_row_predicates() {
    for (predicate, expected) in [
        (r#"value == "1" and key == "s""#, "false"),
        (r#"value == "1" or key == "n""#, "true"),
    ] {
        let query = format!("signals | apply attributes {{ set value = ({predicate}) as String }}");
        let attrs = vec![
            KeyValue::new("n", AnyValue::new_int(5)),
            KeyValue::new("s", AnyValue::new_string("1")),
        ];
        assert_eq!(
            execute_on_given_log_attrs(&query, attrs, false).await,
            vec![
                KeyValue::new("n", AnyValue::new_string(expected)),
                KeyValue::new("s", AnyValue::new_string("true")),
            ],
            "{query}"
        );
    }
}
