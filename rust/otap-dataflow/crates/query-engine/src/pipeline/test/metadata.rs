// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! This test suite contains tests exercising the function library that accesses batch metadata.
//!
//! Note that the tests in this module compile a context fixture pipeline whose query node reads
//! one transport header, then take that node's `NodeBindings` (required to be populated on
//! `PipelineOptions` for planning) and form the `Metadata` (required to be populated on the
//! execution state) from the same compile. Because of this, these test cases only cover the
//! evaluation of the pipeline. Some Additional test coverage must exist on the DFE node
//! implementations to ensure that these are properly populated when the query-engine is embedded
//! within some pipeline component.
//!

use std::sync::Arc;

use otel_arrow_contrib_data_engine_kql_parser::Parser;
use otel_arrow_dfe_config::ContextEntryName;
use otel_arrow_dfe_config::context::transport_headers::{
    TransportHeader, TransportHeaders, ValueKind,
};
use otel_arrow_dfe_engine::pdata_context::{
    ContextDomain, ContextEntrySelector, ContextEntrySelectorForm, ContextEntryTake,
    ContextEntryTarget, ContextNameMatching, Metadata, NodeBindings,
};
use otel_arrow_dfe_engine::testing::context::ContextFixture;
use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::*;
use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::*;
use otel_arrow_dfe_pdata::proto::opentelemetry::resource::v1::*;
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

/// Node id of the compile-only query node that reads the transport header.
const QUERY_NODE: &str = "query";

/// Compiled context in which the query node reads one transport header.
struct HeaderContext {
    fixture: ContextFixture,
    header_name: String,
}

impl HeaderContext {
    /// Compiles a pipeline that captures `header_name` as text at arrival and whose query node
    /// reads it with `take`.
    fn text(header_name: &str, take: ContextEntryTake) -> Self {
        Self::new(header_name, ValueKind::Text, take)
    }

    /// Like [`HeaderContext::text`], but captures the header value as binary.
    fn binary(header_name: &str, take: ContextEntryTake) -> Self {
        Self::new(header_name, ValueKind::Binary, take)
    }

    fn new(header_name: &str, kind: ValueKind, take: ContextEntryTake) -> Self {
        let name = ContextEntryName::try_from(header_name).unwrap();
        let context_entry_selector = ContextEntrySelector {
            target: ContextEntryTarget::Primitive {
                domain: ContextDomain::TransportHeader,
                name: name.clone(),
                matching: ContextNameMatching::Exact,
            },
            form: ContextEntrySelectorForm::StoredKeyValue,
            take,
        };
        let mut captured = TransportHeaders::new();
        captured.push(match kind {
            ValueKind::Text => TransportHeader::text(name, Vec::new()),
            ValueKind::Binary => TransportHeader::binary(name, Vec::new()),
        });
        let fixture = ContextFixture::builder()
            .capture(&captured)
            .consumer(QUERY_NODE, [context_entry_selector])
            .compile_standalone();
        Self {
            fixture,
            header_name: header_name.to_owned(),
        }
    }

    /// Returns the query node's bindings, which read the header.
    fn node_bindings(&self) -> Arc<NodeBindings> {
        self.fixture.node_bindings(QUERY_NODE)
    }

    /// Returns context in which the header arrived once per value, in order.
    fn with_values(&self, values: &[&[u8]]) -> Metadata {
        let name = ContextEntryName::try_from(self.header_name.as_str()).unwrap();
        let mut headers = TransportHeaders::new();
        for value in values {
            headers.push(TransportHeader::binary(name.clone(), value.to_vec()));
        }
        self.fixture.form_captured(&headers, None)
    }

    /// Returns context in which the header arrived once per text value, in order.
    fn with_text(&self, values: &[&str]) -> Metadata {
        let values: Vec<&[u8]> = values.iter().map(|value| value.as_bytes()).collect();
        self.with_values(&values)
    }

    /// Returns context formed without any headers.
    fn without_header(&self) -> Metadata {
        self.fixture.form_empty()
    }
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
    let context = HeaderContext::text(header_name, ContextEntryTake::First);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };
    let metadata = context.with_text(&[header_val]);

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
    let result_empty = execute_pipeline(
        query,
        pipeline_options,
        input_batch,
        context.without_header(),
    )
    .await;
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
    let context = HeaderContext::text(header_name, ContextEntryTake::First);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };
    let metadata = context.with_text(&[header_val]);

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
    let result_empty = execute_pipeline(
        query,
        pipeline_options,
        input_batch,
        context.without_header(),
    )
    .await;
    assert_eq!(result_empty.num_items(), 1);
}

/// Scenario: a complex predicate is evaluated combining invocation of metadata-oriented function
/// and other logical expressions
/// Guarantees: the predicate correctly filters the result batches
#[tokio::test]
async fn test_complex_filter_batches_by_metadata() {
    let header_name = "foo";
    let header_val = "bar";
    let context = HeaderContext::text(header_name, ContextEntryTake::First);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };
    let query =
        "signals | where attributes[\"attr.1\"] == \"val\" or has_transport_header(\"foo\")";

    // this should match on the metadata
    let metadata = context.with_text(&[header_val]);
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        create_single_row_log_batch(vec![KeyValue::new("attr.1", AnyValue::new_string("no"))]),
        metadata,
    )
    .await;
    assert_eq!(result.num_items(), 1);

    // this should match on the attribute, but not the header
    let metadata = context.without_header();
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        create_single_row_log_batch(vec![KeyValue::new("attr.1", AnyValue::new_string("val"))]),
        metadata,
    )
    .await;
    assert_eq!(result.num_items(), 1);

    // this should not match because it has neither attr nor header
    let metadata = context.without_header();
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
    let context = HeaderContext::text(header_name, ContextEntryTake::First);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };

    // assert it assigns "true" when it has the header
    let metadata = context.with_text(&[header_val]);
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
        context.without_header(),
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
    let context = HeaderContext::text(header_name, ContextEntryTake::First);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        signal_context: SignalContext::Single(SignalKind::Logs),
        ..Default::default()
    };

    // this should return a non-null "true", the result from coalesce will not be "false"
    let query = "logs | where coalesce(has_transport_header(\"foo\"), false)";

    let metadata = context.with_text(&[header_val]);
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

    let metadata = context.with_text(&[header_val]);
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

    let metadata = context.with_text(&[header_val]);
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
    let context = HeaderContext::text(header_name, ContextEntryTake::First);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        signal_context: SignalContext::Single(SignalKind::Logs),
        ..Default::default()
    };

    let metadata = context.with_text(&[header_val]);

    let input_batch = create_single_row_log_batch(Default::default());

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
        pipeline_options.clone(),
        input_batch.clone(),
        context.without_header(),
    )
    .await;

    // assert eliminated because right did not pass predicate
    assert!(result.is_empty());

    // assert only some rows are kept when transport header matches but other side matches
    // selectively
    let result = execute_pipeline(
        "logs | where event_name == \"event.1\" and has_transport_header(\"foo\")",
        pipeline_options.clone(),
        create_multi_row_log_batch(3),
        metadata.clone(),
    )
    .await;

    assert_eq!(result.num_items(), 1);
    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("invalid signal type");
    };

    assert_eq!(
        result.resource_logs[0].scope_logs[0].log_records[0].event_name,
        "event.1"
    )
}

/// Scenario: Use the value of the metadata access function as one side of an "or" expression
/// Guarantees: this type of expression correctly evaluates
#[tokio::test]
async fn test_metadata_access_function_result_used_in_or_expr() {
    let header_name = "foo";
    let header_val = "bar";
    let context = HeaderContext::text(header_name, ContextEntryTake::First);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        signal_context: SignalContext::Single(SignalKind::Logs),
        ..Default::default()
    };

    let metadata = context.with_text(&[header_val]);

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
        context.without_header(),
    )
    .await;

    // assert kept because the left side passes the predicate
    assert_eq!(result.num_items(), 1);

    let result = execute_pipeline(
        "logs | where event_name == \"goodbye.world\" or has_transport_header(\"foo\")",
        pipeline_options,
        input_batch.clone(),
        context.without_header(),
    )
    .await;

    // assert eliminated because left & right of predicate are both false
    assert!(result.is_empty());
}

// -- is_transport_header_string tests --

/// Scenario: is_transport_header_string returns true when a text header is present
/// Guarantees: correctly identifies a single text-valued transport header as a string
#[tokio::test]
async fn test_is_transport_header_string_true_when_text_header_present() {
    let header_name = "foo";
    let context = HeaderContext::text(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };

    let metadata = context.with_text(&["bar"]);

    let result = execute_pipeline(
        "signals | set attributes[\"is_str\"] = is_transport_header_string(\"foo\")",
        pipeline_options,
        create_single_row_log_batch(Default::default()),
        metadata,
    )
    .await;

    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("wrong signal type")
    };
    let attr = &result.resource_logs[0].scope_logs[0].log_records[0].attributes[0];
    assert_eq!(attr, &KeyValue::new("is_str", AnyValue::new_bool(true)));
}

/// Scenario: is_transport_header_string returns false when the header is absent
/// Guarantees: correctly returns false for missing headers
#[tokio::test]
async fn test_is_transport_header_string_false_when_absent() {
    let header_name = "foo";
    let context = HeaderContext::text(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };

    let result = execute_pipeline(
        "signals | set attributes[\"is_str\"] = is_transport_header_string(\"foo\")",
        pipeline_options,
        create_single_row_log_batch(Default::default()),
        context.without_header(),
    )
    .await;

    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("wrong signal type")
    };
    let attr = &result.resource_logs[0].scope_logs[0].log_records[0].attributes[0];
    assert_eq!(attr, &KeyValue::new("is_str", AnyValue::new_bool(false)));
}

/// Scenario: is_transport_header_string returns false when the header has a binary value
/// Guarantees: correctly distinguishes binary-valued headers from string-valued ones
#[tokio::test]
async fn test_is_transport_header_string_false_when_binary() {
    let header_name = "foo";
    let context = HeaderContext::binary(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };

    let metadata = context.with_values(&[&[0xDE, 0xAD, 0xBE, 0xEF]]);

    let result = execute_pipeline(
        "signals | set attributes[\"is_str\"] = is_transport_header_string(\"foo\")",
        pipeline_options,
        create_single_row_log_batch(Default::default()),
        metadata,
    )
    .await;

    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("wrong signal type")
    };
    let attr = &result.resource_logs[0].scope_logs[0].log_records[0].attributes[0];
    assert_eq!(attr, &KeyValue::new("is_str", AnyValue::new_bool(false)));
}

/// Scenario: is_transport_header_string returns false when there are duplicate headers
/// Guarantees: duplicate headers are not treated as a scalar string
#[tokio::test]
async fn test_is_transport_header_string_false_when_duplicate_headers() {
    let header_name = "foo";
    let context = HeaderContext::text(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };

    let metadata = context.with_text(&["bar", "baz"]);

    let result = execute_pipeline(
        "signals | set attributes[\"is_str\"] = is_transport_header_string(\"foo\")",
        pipeline_options,
        create_single_row_log_batch(Default::default()),
        metadata,
    )
    .await;

    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("wrong signal type")
    };
    let attr = &result.resource_logs[0].scope_logs[0].log_records[0].attributes[0];
    assert_eq!(attr, &KeyValue::new("is_str", AnyValue::new_bool(false)));
}

/// Scenario: is_transport_header_string used as a filter predicate
/// Guarantees: filter correctly keeps batches where the header is a string
#[tokio::test]
async fn test_filter_by_is_transport_header_string() {
    let header_name = "foo";
    let context = HeaderContext::text(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };

    let input_batch = create_single_row_log_batch(Default::default());
    let query = "signals | where is_transport_header_string(\"foo\")";

    // with text header present -- should keep rows
    let metadata = context.with_text(&["bar"]);
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        metadata,
    )
    .await;
    assert_eq!(result.num_items(), 1);

    // without header -- should filter out
    let result = execute_pipeline(
        query,
        pipeline_options,
        input_batch,
        context.without_header(),
    )
    .await;
    assert!(result.is_empty());
}

/// Scenario: assign the value of asserting that the transport header value is null the resource
/// attribute in the case where the resource IDs are not aligned with the log IDs. This is a
/// regression against a case where if the value of the source expression had the wrong scope,
/// it could be joined to the resource using the wrong ID space
/// Guarantees: header value properly assigned to attribute
#[tokio::test]
async fn test_assign_resource_attribute_from_metadata_null_assertion_with_ids_not_aligned() {
    let header_name = "foo";
    let context = HeaderContext::text(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };

    let mut logs_data1 = to_logs_data(vec![
        LogRecord::build()
            .event_name("hello.world")
            .attributes(vec![KeyValue::new("foo", AnyValue::new_string("baz"))])
            .finish(),
        LogRecord::build()
            .event_name("hello.world")
            .attributes(vec![KeyValue::new("foo", AnyValue::new_string("baz"))])
            .finish(),
        LogRecord::build()
            .attributes(vec![KeyValue::new("foo", AnyValue::new_string("baz"))])
            .event_name("hello.world")
            .finish(),
    ]);

    logs_data1.resource_logs[0].resource = Some(
        Resource::build()
            .attributes(vec![KeyValue::new("x", AnyValue::new_string("baz1"))])
            .finish(),
    );
    let mut logs_data2 = to_logs_data(vec![
        LogRecord::build()
            .event_name("hello.world")
            .attributes(vec![KeyValue::new("foo", AnyValue::new_string("baz"))])
            .finish(),
        LogRecord::build()
            .attributes(vec![KeyValue::new("foo", AnyValue::new_string("baz"))])
            .event_name("hello.world")
            .finish(),
    ]);

    logs_data2.resource_logs[0].resource = Some(
        Resource::build()
            .attributes(vec![KeyValue::new("x", AnyValue::new_string("baz2"))])
            .finish(),
    );
    let batch = LogsData {
        resource_logs: vec![
            logs_data1.resource_logs.pop().unwrap(),
            logs_data2.resource_logs.pop().unwrap(),
        ],
    };

    let batch = otlp_to_otap(&OtlpProtoMessage::Logs(batch));

    let query = r#"signals | 
        // filter out some logs to cause an possible Id misalignment
        where resource.attributes["x"] == "baz2" |
        // assign what should result to "true" because the header doesn't exist
        set resource.attributes["missing"] = transport_header_string_value("foo") == null"#;

    let result =
        execute_pipeline(query, pipeline_options.clone(), batch, Metadata::default()).await;

    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("wrong signal type")
    };

    assert_eq!(result.resource_logs.len(), 1);

    for resource_log in result.resource_logs {
        let header = resource_log
            .resource
            .as_ref()
            .unwrap()
            .attributes
            .iter()
            .find(|attr| attr == &&KeyValue::new("missing", AnyValue::new_bool(true)));
        assert!(header.is_some())
    }
}

// -- transport_header_string_value tests --

/// Scenario: transport_header_string_value returns the string value when a text header is present
/// Guarantees: correctly retrieves the text value of a single transport header
#[tokio::test]
async fn test_transport_header_string_value_returns_value() {
    let header_name = "foo";
    let header_val = "my-header-value";
    let context = HeaderContext::text(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };

    let metadata = context.with_text(&[header_val]);

    let query = "signals | set attributes[\"hdr_val\"] = transport_header_string_value(\"foo\")";

    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        create_single_row_log_batch(Default::default()),
        metadata.clone(),
    )
    .await;

    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("wrong signal type")
    };
    let attr = &result.resource_logs[0].scope_logs[0].log_records[0].attributes[0];
    assert_eq!(
        attr,
        &KeyValue::new("hdr_val", AnyValue::new_string("my-header-value"))
    );

    // test it also works when the batch has multiple rows
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        create_multi_row_log_batch(3),
        metadata.clone(),
    )
    .await;

    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("wrong signal type")
    };
    let log_records = &result.resource_logs[0].scope_logs[0].log_records;
    assert_eq!(log_records.len(), 3);

    for log_record in log_records {
        let attr = &log_record.attributes[0];
        assert_eq!(
            attr,
            &KeyValue::new("hdr_val", AnyValue::new_string("my-header-value"))
        );
    }
}

/// Scenario: transport_header_string_value returns the string that is assigned to a resource
/// attribute
/// Guarantees: correctly assigns the value to this attribute
#[tokio::test]
async fn test_assign_transport_header_value_to_resource_attr() {
    let header_name = "foo";
    let header_val = "my-header-value";
    let context = HeaderContext::text(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };

    let metadata = context.with_text(&[header_val]);

    let query =
        "signals | set resource.attributes[\"hdr_val\"] = transport_header_string_value(\"foo\")";

    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        create_single_row_log_batch(Default::default()),
        metadata.clone(),
    )
    .await;

    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("wrong signal type")
    };
    let attr = &result.resource_logs[0]
        .resource
        .as_ref()
        .unwrap()
        .attributes[0];
    assert_eq!(
        attr,
        &KeyValue::new("hdr_val", AnyValue::new_string("my-header-value"))
    );

    // test it also works when the batch has multiple rows
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        create_multi_row_log_batch(3),
        metadata.clone(),
    )
    .await;

    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("wrong signal type")
    };
    assert_eq!(result.resource_logs.len(), 1);

    for resource_log in result.resource_logs {
        let attr = &resource_log.resource.as_ref().unwrap().attributes[0];
        assert_eq!(
            attr,
            &KeyValue::new("hdr_val", AnyValue::new_string("my-header-value"))
        );
    }
}

/// Scenario: transport_header_string_value returns null when the header is absent
/// Guarantees: missing headers produce null, which filters out the batch
#[tokio::test]
async fn test_transport_header_string_value_null_when_absent() {
    let header_name = "foo";
    let context = HeaderContext::text(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };

    // Use a filter predicate to verify the value is null: comparing null to a string should
    // not match, so the batch is filtered out.
    let query = "signals | where transport_header_string_value(\"foo\") == \"anything\"";

    let result = execute_pipeline(
        query,
        pipeline_options,
        create_single_row_log_batch(Default::default()),
        context.without_header(),
    )
    .await;

    assert!(result.is_empty());
}

/// Scenario: transport_header_string_value returns null when the header has a binary value
/// Guarantees: binary-valued headers are not returned as strings
#[tokio::test]
async fn test_transport_header_string_value_null_when_binary() {
    let header_name = "foo";
    let context = HeaderContext::binary(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };

    let metadata = context.with_values(&[&[0xDE, 0xAD, 0xBE, 0xEF]]);

    // Binary header should not match a string comparison, verifying null is returned.
    let query = "signals | where transport_header_string_value(\"foo\") == \"anything\"";

    let result = execute_pipeline(
        query,
        pipeline_options,
        create_single_row_log_batch(Default::default()),
        metadata,
    )
    .await;

    assert!(result.is_empty());
}

/// Scenario: transport_header_string_value returns null when there are duplicate headers
/// Guarantees: duplicate headers are not treated as a scalar and return null
#[tokio::test]
async fn test_transport_header_string_value_null_when_duplicate_headers() {
    let header_name = "foo";
    let context = HeaderContext::text(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };

    let metadata = context.with_text(&["bar", "baz"]);

    // Duplicate headers should yield null, so this comparison should not match.
    let query = "signals | where transport_header_string_value(\"foo\") == \"bar\"";

    let result = execute_pipeline(
        query,
        pipeline_options,
        create_single_row_log_batch(Default::default()),
        metadata,
    )
    .await;

    assert!(result.is_empty());
}

/// Scenario: transport header value function call result is used as an argument to a function
/// has another arg with a different scope of attributes where some attributes are missing. This
/// will cause the function to get evaluated but null will be propagated for the row with the
/// missing attribute which will get compared with == null deciding the row should be retained.
/// Guarantees: this type of expression is correctly evaluated
#[tokio::test]
async fn test_filter_result_of_function_call_with_func_result_as_arg_is_null_as_filter_predicate() {
    let header_name = "foo";
    let context = HeaderContext::text(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };

    let query = "signals | where replace(attributes[\"k\"], transport_header_string_value(\"foo\"), \"z\") == null";

    let input_logs = vec![
        LogRecord::build()
            .event_name("log1")
            .attributes(vec![
                KeyValue::new("k", AnyValue::new_string("foo.bar.foo")),
                KeyValue::new("v", AnyValue::new_string("foo")),
            ])
            .finish(),
        LogRecord::build()
            .event_name("log2")
            .attributes(vec![
                KeyValue::new("l", AnyValue::new_string("foo.bar.foo")),
                KeyValue::new("v", AnyValue::new_string("foo")),
            ])
            .finish(),
    ];
    let input_batch = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(input_logs)));

    // matching header value -- should keep rows
    let metadata = context.with_text(&["bar"]);
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        metadata,
    )
    .await;

    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("invalid signal type");
    };

    assert_eq!(
        result.resource_logs[0].scope_logs[0].log_records[0].event_name,
        "log2"
    );
}

// Scenario: transport_header_string_value used in a filter comparison predicate
/// Guarantees: the string value can be compared against a literal in a where clause
#[tokio::test]
async fn test_filter_by_transport_header_string_value() {
    let header_name = "foo";
    let context = HeaderContext::text(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };

    let input_batch = create_multi_row_log_batch(3);
    let query = "signals | where transport_header_string_value(\"foo\") == \"bar\"";

    // matching header value -- should keep rows
    let metadata = context.with_text(&["bar"]);
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        metadata,
    )
    .await;
    assert_eq!(result.num_items(), 3);

    // non-matching header value -- should filter out
    let metadata = context.with_text(&["not-bar"]);
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        metadata,
    )
    .await;
    assert!(result.is_empty());

    // no header -- should filter out (null != "bar")
    let result = execute_pipeline(
        query,
        pipeline_options,
        input_batch,
        context.without_header(),
    )
    .await;
    assert!(result.is_empty());
}

/// Scenario: transport_header_string_value used in a comparison is assigned to the value of an
/// attribute
/// Guarantees: the attribute successfully is assigned the value of the  comparison expression
#[tokio::test]
async fn test_assign_transport_header_value_comparison_result_to_attribute() {
    let header_name = "foo";
    let context = HeaderContext::text(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        signal_context: SignalContext::Single(SignalKind::Logs),
        ..Default::default()
    };

    let input_batch = create_multi_row_log_batch(3);

    let metadata = context.with_text(&["bar"]);
    let query =
        "signals | set attributes[\"x\"] = transport_header_string_value(\"foo\") == \"bar\"";
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        metadata.clone(),
    )
    .await;
    assert_eq!(result.num_items(), 3);
    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("invalid signal type")
    };
    let log_records = &result.resource_logs[0].scope_logs[0].log_records;
    // allowing needless range loop here to ensure there really are three log records
    #[allow(clippy::needless_range_loop)]
    for i in 0..3 {
        let attr = log_records[i]
            .attributes
            .iter()
            .find(|kv| kv.key == "x")
            .unwrap();
        assert_eq!(attr, &KeyValue::new("x", AnyValue::new_bool(true)));
    }

    // ensure the attribute is false when the header is present but the value doesn't match
    let query =
        "signals | set attributes[\"x\"] = transport_header_string_value(\"foo\") == \"not-bar\"";
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        metadata.clone(),
    )
    .await;
    assert_eq!(result.num_items(), 3);
    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("invalid signal type")
    };
    let log_records = &result.resource_logs[0].scope_logs[0].log_records;
    // allowing needless range loop here to ensure there really are three log records
    #[allow(clippy::needless_range_loop)]
    for i in 0..3 {
        let attr = log_records[i]
            .attributes
            .iter()
            .find(|kv| kv.key == "x")
            .unwrap();
        assert_eq!(attr, &KeyValue::new("x", AnyValue::new_bool(false)));
    }

    // ensure the attribute is null when the header is missing (due to null propagation)
    let query =
        "signals | set attributes[\"x\"] = transport_header_string_value(\"foo\") == \"not-bar\"";
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        context.without_header(),
    )
    .await;
    assert_eq!(result.num_items(), 3);
    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("invalid signal type")
    };
    let log_records = &result.resource_logs[0].scope_logs[0].log_records;
    // allowing needless range loop here to ensure there really are three log records
    #[allow(clippy::needless_range_loop)]
    for i in 0..3 {
        let attr = log_records[i]
            .attributes
            .iter()
            .find(|kv| kv.key == "x")
            .unwrap();
        assert_eq!(attr, &KeyValue::new("x", AnyValue { value: None }))
    }
}

/// Scenario: use the result of a text transformation of a transport header's value and assign this
/// to the value of an attribute
/// Guarantees: the value of the attribute has been successfully assigned
#[tokio::test]
async fn test_assign_transport_header_value_transormed_text_to_attribute() {
    let header_name = "foo";
    let context = HeaderContext::text(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };

    let input_batch = create_multi_row_log_batch(3);

    let metadata = context.with_text(&["bar"]);

    let query = "signals | set attributes[\"x\"] = concat(transport_header_string_value(\"foo\"), \"-suffix\")";
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        metadata.clone(),
    )
    .await;
    assert_eq!(result.num_items(), 3);
    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("invalid signal type")
    };
    let log_records = &result.resource_logs[0].scope_logs[0].log_records;
    // allowing needless range loop here to ensure there really are three log records
    #[allow(clippy::needless_range_loop)]
    for i in 0..3 {
        let attr = log_records[i]
            .attributes
            .iter()
            .find(|kv| kv.key == "x")
            .unwrap();
        assert_eq!(
            attr,
            &KeyValue::new("x", AnyValue::new_string("bar-suffix"))
        );
    }

    // ensure that the value is null when there is no such attribute
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        context.without_header(),
    )
    .await;
    assert_eq!(result.num_items(), 3);
    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("invalid signal type")
    };
    let log_records = &result.resource_logs[0].scope_logs[0].log_records;
    // allowing needless range loop here to ensure there really are three log records
    #[allow(clippy::needless_range_loop)]
    for i in 0..3 {
        let attr = log_records[i]
            .attributes
            .iter()
            .find(|kv| kv.key == "x")
            .unwrap();
        assert_eq!(attr, &KeyValue::new("x", AnyValue { value: None }));
    }
}

/// Scenario: use the result of transport header lookup as the argument to a scalar UDF and assign
/// the return value to an attribute
/// Guarantees: the value is correctly assigned
#[tokio::test]
async fn test_assign_tranport_header_as_arg_to_udf_to_attribute() {
    let header_name = "foo";
    let context = HeaderContext::text(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };

    let input_batch = create_multi_row_log_batch(3);

    let metadata = context.with_text(&["bar"]);

    let query =
        "signals | set attributes[\"x\"] = upper_case(transport_header_string_value(\"foo\"))";
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        metadata.clone(),
    )
    .await;
    assert_eq!(result.num_items(), 3);
    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
        panic!("invalid signal type")
    };
    let log_records = &result.resource_logs[0].scope_logs[0].log_records;
    // allowing needless range loop here to ensure there really are three log records
    #[allow(clippy::needless_range_loop)]
    for i in 0..3 {
        let attr = log_records[i]
            .attributes
            .iter()
            .find(|kv| kv.key == "x")
            .unwrap();
        assert_eq!(attr, &KeyValue::new("x", AnyValue::new_string("BAR")));
    }
}

/// Scenario: the value of a transport header is used as the argument to text contains in filter
/// Guarantees: the value is correctly filtered by the value of the header
#[tokio::test]
async fn test_filter_by_transport_header_contains() {
    let header_name = "foo";
    let context = HeaderContext::text(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        signal_context: SignalContext::Single(SignalKind::Logs),
        ..Default::default()
    };

    let input_batch = create_multi_row_log_batch(3);

    // matching header value -- should keep rows
    let metadata = context.with_text(&["bar"]);
    let query = "signals | where contains(transport_header_string_value(\"foo\"), \"ar\")";
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        metadata.clone(),
    )
    .await;
    assert_eq!(result.num_items(), 3);

    // ensure all logs dropped when the batch's header doesn't contain the target text
    let metadata = context.with_text(&["bar"]);
    let query = "signals | where contains(transport_header_string_value(\"foo\"), \"baz\")";
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        metadata.clone(),
    )
    .await;
    assert_eq!(result.num_items(), 0);

    // ensure all logs are dropped when the header isn't present
    let query = "signals | where contains(transport_header_string_value(\"foo\"), \"ar\")";
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        context.without_header(),
    )
    .await;
    assert_eq!(result.num_items(), 0);

    // test does not contain
    let metadata = context.with_text(&["bar"]);
    let query = "signals | where not(contains(transport_header_string_value(\"foo\"), \"ar\"))";
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        metadata.clone(),
    )
    .await;
    assert_eq!(result.num_items(), 0);
    let metadata = context.with_text(&["baz"]);
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        metadata.clone(),
    )
    .await;
    assert_eq!(result.num_items(), 3);
}

/// Scenario: the value of a transport header is used as the haystack of a regex match in a filter
/// predicate
/// Guarantees: the batch is correctly filtered by whether the header value matches the pattern
#[tokio::test]
async fn test_filter_by_transport_header_matches_regex() {
    let header_name = "foo";
    let context = HeaderContext::text(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        signal_context: SignalContext::Single(SignalKind::Logs),
        ..Default::default()
    };

    let input_batch = create_multi_row_log_batch(3);

    // matching header value -- should keep all rows
    let metadata = context.with_text(&["bar"]);
    let query = "signals | where matches(transport_header_string_value(\"foo\"), \"^b.*r$\")";
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        metadata.clone(),
    )
    .await;
    assert_eq!(result.num_items(), 3);

    // non-matching header value -- should drop all rows
    let metadata = context.with_text(&["baz"]);
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        metadata.clone(),
    )
    .await;
    assert_eq!(result.num_items(), 0);

    // missing header -- should drop all rows (null does not match)
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        context.without_header(),
    )
    .await;
    assert_eq!(result.num_items(), 0);

    // inverted predicate -- should keep all rows when the value does not match
    let metadata = context.with_text(&["baz"]);
    let query = "signals | where not(matches(transport_header_string_value(\"foo\"), \"^b.*r$\"))";
    let result = execute_pipeline(
        query,
        pipeline_options.clone(),
        input_batch.clone(),
        metadata.clone(),
    )
    .await;
    assert_eq!(result.num_items(), 3);
}

/// Scenario: a transport header access function is compared against null in a filter predicate,
/// with the null literal on either side of the comparison
/// Guarantees: the batch is kept only when the header value is null (absent or non-scalar) and
/// dropped when a scalar value is present
#[tokio::test]
async fn test_filter_by_transport_header_null_comparison() {
    let header_name = "foo";
    let context = HeaderContext::text(header_name, ContextEntryTake::All);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        signal_context: SignalContext::Single(SignalKind::Logs),
        ..Default::default()
    };

    for query in [
        "signals | where transport_header_string_value(\"foo\") == null",
        "signals | where null == transport_header_string_value(\"foo\")",
    ] {
        // header present with a scalar value -- value is not null, so predicate is false
        let metadata = context.with_text(&["bar"]);
        let result = execute_pipeline(
            query,
            pipeline_options.clone(),
            create_multi_row_log_batch(3),
            metadata,
        )
        .await;
        assert_eq!(result.num_items(), 0, "query: {query}");

        // header absent -- value is null, so predicate is true and all rows are kept
        let result = execute_pipeline(
            query,
            pipeline_options.clone(),
            create_multi_row_log_batch(3),
            context.without_header(),
        )
        .await;
        assert_eq!(result.num_items(), 3, "query: {query}");

        // duplicate headers -- value is null (not a scalar), so predicate is true
        let metadata = context.with_text(&["bar", "baz"]);
        let result = execute_pipeline(
            query,
            pipeline_options.clone(),
            create_multi_row_log_batch(3),
            metadata,
        )
        .await;
        assert_eq!(result.num_items(), 3, "query: {query}");
    }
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
    execute_on_log_attrs_with_header(query, attributes, with_header, ContextEntryTake::First).await
}

async fn execute_on_log_attrs_with_header(
    query: &str,
    attributes: Vec<KeyValue>,
    with_header: bool,
    take: ContextEntryTake,
) -> Vec<KeyValue> {
    let context = HeaderContext::text("foo", take);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };
    let metadata = if with_header {
        context.with_text(&["bar"])
    } else {
        context.without_header()
    };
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

    let query =
        r#"signals | where is Log | apply attributes { where has_transport_header("foo") }"#;
    assert_eq!(execute_on_log_attrs(query, true).await, all_attrs);
    assert_eq!(execute_on_log_attrs(query, false).await, vec![]);

    let query = "signals | apply attributes { where not(has_transport_header(\"foo\")) }";
    assert_eq!(execute_on_log_attrs(query, true).await, vec![]);
    assert_eq!(execute_on_log_attrs(query, false).await, all_attrs);
}

/// Scenario: a nested filter compares an optional header value to null.
/// Guarantees: a missing header keeps both attributes, while a present one keeps only key "a".
#[tokio::test]
async fn test_nested_attrs_optional_header_value() {
    let a = KeyValue::new("a", AnyValue::new_string("1"));
    let b = KeyValue::new("b", AnyValue::new_string("2"));
    let attrs = vec![a.clone(), b];
    let query = r#"signals | apply attributes {
        where transport_header_string_value("foo") == null or key == "a"
    }"#;
    for (with_header, expected) in [(false, attrs.clone()), (true, vec![a])] {
        let result = execute_on_log_attrs_with_header(
            query,
            attrs.clone(),
            with_header,
            ContextEntryTake::All,
        )
        .await;
        assert_eq!(result, expected);
    }
}

/// Scenario: a string header is compared to string, integer and null attributes.
/// Guarantees: a missing header matches only the null attribute, in either operand order.
#[tokio::test]
async fn test_nested_attrs_missing_header_mixed_values() {
    let number = KeyValue::new("n", AnyValue::new_int(5));
    let string = KeyValue::new("s", AnyValue::new_string("bar"));
    let null = KeyValue::new("z", AnyValue::default());
    let attrs = vec![number.clone(), string.clone(), null.clone()];
    for predicate in [
        r#"value == transport_header_string_value("foo")"#,
        r#"transport_header_string_value("foo") == value"#,
    ] {
        let query = format!("signals | apply attributes {{ where {predicate} }}");
        for (with_header, expected) in [(false, &null), (true, &string)] {
            let result = execute_on_log_attrs_with_header(
                &query,
                attrs.clone(),
                with_header,
                ContextEntryTake::All,
            )
            .await;
            assert_eq!(
                result,
                vec![expected.clone()],
                "{query}, with_header={with_header}"
            );
        }
        let query = format!("signals | apply attributes {{ where not({predicate}) }}");
        let result =
            execute_on_log_attrs_with_header(&query, attrs.clone(), false, ContextEntryTake::All)
                .await;
        assert_eq!(result, vec![number.clone(), string.clone()], "{query}");
    }
}

/// Scenario: the batch has no string column, with or without a default empty string.
/// Guarantees: a missing header matches neither the integer nor the empty string, and
/// another OR operand can still match the integer.
#[tokio::test]
async fn test_nested_attrs_missing_header_absent_string_column() {
    let number = KeyValue::new("n", AnyValue::new_int(5));
    let empty = KeyValue::new("s", AnyValue::new_string(""));
    let query =
        r#"signals | apply attributes { where value == transport_header_string_value("foo") }"#;
    let or_query = r#"signals | apply attributes {
        where value == transport_header_string_value("foo") or key == "n"
    }"#;
    for attrs in [vec![number.clone()], vec![number.clone(), empty.clone()]] {
        let result =
            execute_on_log_attrs_with_header(query, attrs.clone(), false, ContextEntryTake::All)
                .await;
        assert!(result.is_empty(), "{result:?}");
        let result =
            execute_on_log_attrs_with_header(or_query, attrs, false, ContextEntryTake::All).await;
        assert_eq!(result, vec![number.clone()]);
    }

    // Restoring the omitted empty string must leave an actual null untouched.
    let null = KeyValue::new("z", AnyValue::default());
    let attrs = vec![empty, number, null.clone()];
    let result = execute_on_log_attrs_with_header(query, attrs, false, ContextEntryTake::All).await;
    assert_eq!(result, vec![null]);
}

/// Scenario: an attribute assignment casts an OR that short-circuits for a present header.
/// Guarantees: the cast produces strings on both paths and only null matches a missing header.
#[tokio::test]
async fn test_nested_attrs_missing_header_assignment() {
    let query = r#"signals | apply attributes {
        set value = (transport_header_string_value("foo") == "bar"
            or value == transport_header_string_value("foo")) as String
    }"#;
    let attrs = vec![
        KeyValue::new("n", AnyValue::new_int(5)),
        KeyValue::new("s", AnyValue::new_string("other")),
        KeyValue::new("z", AnyValue::default()),
    ];
    for (with_header, expected) in [(true, "true"), (false, "false")] {
        let result = execute_on_log_attrs_with_header(
            query,
            attrs.clone(),
            with_header,
            ContextEntryTake::All,
        )
        .await;
        assert_eq!(
            result,
            vec![
                KeyValue::new("n", AnyValue::new_string(expected)),
                KeyValue::new("s", AnyValue::new_string(expected)),
                KeyValue::new("z", AnyValue::new_string("true")),
            ]
        );
    }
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

const STRING_PREDICATES: [(&str, bool); 3] = [
    (r#"value == "1""#, false),
    (r#"value == "1" and has_transport_header("foo")"#, true),
    (r#"value == "1" or has_transport_header("foo")"#, false),
];

/// Scenario: a string comparison has a null slot for the integer attribute.
/// Guarantees: the integer matches only after negation, with or without a header check.
#[tokio::test]
async fn test_filter_nested_attrs_null_result_combined_with_header() {
    let attr_a = KeyValue::new("a", AnyValue::new_string("1"));
    let attr_n = KeyValue::new("n", AnyValue::new_int(5));
    let attrs = vec![attr_a.clone(), attr_n.clone()];

    for (predicate, with_header) in STRING_PREDICATES {
        let query = format!("signals | apply attributes {{ where {predicate} }}");
        assert_eq!(
            execute_on_given_log_attrs(&query, attrs.clone(), with_header).await,
            vec![attr_a.clone()],
            "unexpected result for {query}"
        );

        let query = format!("signals | apply attributes {{ where not({predicate}) }}");
        assert_eq!(
            execute_on_given_log_attrs(&query, attrs.clone(), with_header).await,
            vec![attr_n.clone()],
            "unexpected result for {query}"
        );
    }
}

/// Scenario: an integer-only batch has no string column.
/// Guarantees: the missing comparison is a non-match and a matching header still wins under OR.
#[tokio::test]
async fn test_filter_nested_attrs_absent_column_combined_with_header() {
    let attrs = vec![KeyValue::new("n", AnyValue::new_int(5))];

    let query =
        r#"signals | apply attributes { where value == "1" or has_transport_header("foo") }"#;
    assert_eq!(
        execute_on_given_log_attrs(query, attrs.clone(), true).await,
        attrs
    );

    for (predicate, with_header) in STRING_PREDICATES {
        let query = format!("signals | apply attributes {{ where {predicate} }}");
        assert_eq!(
            execute_on_given_log_attrs(&query, attrs.clone(), with_header).await,
            vec![],
            "unexpected result for {query}"
        );

        let query = format!("signals | apply attributes {{ where not({predicate}) }}");
        assert_eq!(
            execute_on_given_log_attrs(&query, attrs.clone(), with_header).await,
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

/// Scenario: a header filters resource attributes and the attributes of two log records.
/// Guarantees: all parent records remain and their attributes follow the header predicate.
#[tokio::test]
async fn test_nested_attrs_batch_predicate_preserves_multiple_records() {
    let context = HeaderContext::text("foo", ContextEntryTake::First);
    let pipeline_options = PipelineOptions {
        node_bindings: context.node_bindings(),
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
    let mut logs = to_logs_data(records);
    logs.resource_logs[0]
        .resource
        .get_or_insert_default()
        .attributes = vec![KeyValue::new("x", AnyValue::new_string("v"))];
    let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs));
    for with_header in [true, false] {
        let metadata = if with_header {
            context.with_text(&["bar"])
        } else {
            context.without_header()
        };
        let result = execute_pipeline(
            r#"signals | apply attributes { where has_transport_header("foo") }
                       | apply resource.attributes { where has_transport_header("foo") }"#,
            pipeline_options.clone(),
            input.clone(),
            metadata,
        )
        .await;
        let OtlpProtoMessage::Logs(logs) = otap_to_otlp(&result) else {
            panic!("wrong signal type")
        };
        let resource = &logs.resource_logs[0];
        assert_eq!(
            resource.resource.as_ref().map_or(0, |r| r.attributes.len()),
            usize::from(with_header)
        );
        let records = &resource.scope_logs[0].log_records;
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
    let context = HeaderContext::text("foo", ContextEntryTake::First);
    let options = PipelineOptions {
        node_bindings: context.node_bindings(),
        ..Default::default()
    };
    let result = execute_pipeline(
        r#"signals | apply attributes { where has_transport_header("foo") }"#,
        options,
        create_single_row_log_batch(vec![]),
        context.without_header(),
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
        r#"value == "1" or (key == "n" or has_transport_header("foo"))"#,
        r#"(value == "1" or key == "n") or has_transport_header("foo")"#,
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
/// Guarantees: adding a missing header check preserves the assigned String value and type.
#[tokio::test]
async fn test_nested_attrs_cast_absent() {
    for predicate in [
        r#"not(value == "1" or has_transport_header("foo"))"#,
        r#"not(value == "1")"#,
    ] {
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
/// Guarantees: adding a missing header check preserves both String results.
#[tokio::test]
async fn test_nested_attrs_cast_nullable() {
    for predicate in [
        r#"not(value == "1" or has_transport_header("foo"))"#,
        r#"not(value == "1")"#,
    ] {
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
