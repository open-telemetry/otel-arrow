// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use arrow_array::types::{UInt8Type, UInt16Type};
use arrow_array::{
    Array, BinaryArray, BooleanArray, DictionaryArray, Float64Array, Int32Array, Int64Array,
    RecordBatch, StringArray, StructArray, UInt8Array, UInt16Array,
};
use arrow_buffer::{Buffer, NullBuffer, OffsetBuffer};
use arrow_schema::{DataType, Field, Schema};
use otel_arrow_dfe_pdata::arrays::ByteArrayAccessor;
use otel_arrow_dfe_pdata::cbor::CBOR_NULL;
use otel_arrow_dfe_pdata::otap::{Logs, OtapArrowRecords};
use otel_arrow_dfe_pdata::otlp::attributes::AttributeValueType;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{AnyValue, KeyValue};
use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::{
    LogRecord, LogsData, ResourceLogs, ScopeLogs,
};
use otel_arrow_dfe_pdata::schema::consts;

use crate::bitset::DenseBitset;
use crate::model::{
    Action, AttributePath, LogAdd, LogAttributeSelector, LogFieldSelector, LogMatcher,
    LogRecordField, LogRedact, LogRemove, LogRename, LogTargetSelector, LogTransformPolicy, Policy,
    PolicyError, Predicate, ScalarValue,
};
use crate::otap_ops::{ExtractedValue, LogsBatchView};
use crate::transform::{
    CompiledTransformPolicy, apply_spec_transforms_masked, validate_attr_editor_for_test,
    validate_root_editors_for_test,
};
use crate::{EvaluationScratch, PolicyEngine, PolicyMatchCount};

use super::helpers::{
    build_attr_batch, build_custom_test_batch, compile_engine, decode_otlp_logs, encode_cbor,
    encode_otlp_logs,
};

fn tx(id: &str, matches: Vec<LogMatcher>, add: Vec<LogAdd>, redact: Vec<LogRedact>) -> Policy {
    Policy::log_transform(
        id,
        LogTransformPolicy {
            matches,
            rename: vec![],
            add,
            remove: vec![],
            redact,
        },
    )
}

fn add_val(field: LogRecordField, value: ScalarValue, upsert: bool) -> LogAdd {
    LogAdd {
        target: LogTargetSelector::RecordField(field),
        value,
        upsert,
    }
}

fn add_str(field: LogRecordField, s: &str, upsert: bool) -> LogAdd {
    add_val(field, ScalarValue::String(s.into()), upsert)
}

fn add_int(field: LogRecordField, i: i64, upsert: bool) -> LogAdd {
    add_val(field, ScalarValue::Int(i), upsert)
}

fn redact_rec(field: LogRecordField, regex: Option<&str>, replacement: Option<&str>) -> LogRedact {
    LogRedact {
        target: LogTargetSelector::RecordField(field),
        regex: regex.map(str::to_owned),
        replacement: replacement.map(str::to_owned),
    }
}

fn eq_str(field: LogFieldSelector, s: &str) -> LogMatcher {
    LogMatcher {
        field,
        predicate: Predicate::Equals(ScalarValue::String(s.into())),
        negate: false,
    }
}

fn simple_batch(bodies: &[Option<&str>], sev_nums: &[i32], sev_texts: &[&str]) -> OtapArrowRecords {
    let n = bodies.len();
    build_custom_test_batch(
        bodies.to_vec(),
        sev_nums.to_vec(),
        sev_texts.to_vec(),
        vec![[1u8; 16]; n],
        vec![[1u8; 8]; n],
        vec![],
        vec![],
    )
}

fn logs_from_rb(root: RecordBatch) -> OtapArrowRecords {
    let mut batch = OtapArrowRecords::Logs(Logs::default());
    batch.set(ArrowPayloadType::Logs, root).unwrap();
    batch
}

fn eval_ok(engine: &PolicyEngine, batch: &OtapArrowRecords) -> OtapArrowRecords {
    engine
        .evaluate(batch, &mut EvaluationScratch::new(), None)
        .expect("evaluate ok")
        .records
        .expect("batch kept")
}

fn rec_field(
    records: &OtapArrowRecords,
    field: LogRecordField,
    row: usize,
) -> Option<ExtractedValue<'_>> {
    LogsBatchView::try_new(records)
        .unwrap()
        .unwrap()
        .extract_field_at_row(&LogFieldSelector::RecordField(field), row)
}

fn assert_str(records: &OtapArrowRecords, field: LogRecordField, row: usize, expected: &str) {
    assert_eq!(
        rec_field(records, field, row),
        Some(ExtractedValue::Str(expected.into()))
    );
}

fn assert_int(records: &OtapArrowRecords, field: LogRecordField, row: usize, expected: i64) {
    assert_eq!(
        rec_field(records, field, row),
        Some(ExtractedValue::Int(expected))
    );
}

fn assert_none(records: &OtapArrowRecords, field: LogRecordField, row: usize) {
    assert_eq!(rec_field(records, field, row), None);
}

fn id_encoding(records: &OtapArrowRecords) -> Option<String> {
    records
        .get(ArrowPayloadType::Logs)?
        .schema()
        .field_with_name(consts::ID)
        .ok()?
        .metadata()
        .get(consts::metadata::COLUMN_ENCODING)
        .cloned()
}

fn otlp_summary(data: &LogsData) -> Vec<(String, i32, String, String, Vec<(String, String)>)> {
    let mut out: Vec<_> = data
        .resource_logs
        .iter()
        .flat_map(|rl| rl.scope_logs.iter())
        .flat_map(|sl| sl.log_records.iter())
        .map(|lr| {
            let mut attrs: Vec<_> = lr
                .attributes
                .iter()
                .map(|kv| (kv.key.clone(), format!("{:?}", kv.value)))
                .collect();
            attrs.sort();
            (
                format!("{:?}", lr.body),
                lr.severity_number,
                lr.severity_text.clone(),
                lr.event_name.clone(),
                attrs,
            )
        })
        .collect();
    out.sort();
    out
}

/// Scenario: Run competing transform policies passed in reverse `Policy.id` order (`z_policy` before `a_policy`) across Stage 2 Add (`upsert=false`/`true`) and Stage 4 Redact (default mask, regex captures `$1`/`${u}`/`$$`, and `replacement=""` clearing string fields).
/// Guarantees: Global Stage 2 Add finishes before Stage 4 Redact across policies, ascending `Policy.id` order breaks ties deterministically, capture templates expand cleanly, and `replacement: Some("")` clears string record fields to null.
#[test]
fn test_stage_order_policy_id_tiebreaking_and_redact_captures() {
    use LogRecordField::*;
    let batch = simple_batch(&[None, Some("user=alice ok")], &[0, 9], &["", "WARN"]);

    let policies = vec![
        tx(
            "z_policy",
            vec![],
            vec![
                add_str(Body, "user=bob", false),
                add_str(SeverityText, "Z_SEV", false),
                add_str(EventName, "z_evt", true),
                add_int(SeverityNumber, 17, false),
            ],
            vec![
                redact_rec(Body, Some(r"MASKED:([a-z]+)"), Some("FINAL:${1}:$$")),
                redact_rec(EventName, None, Some("")),
            ],
        ),
        tx(
            "a_policy",
            vec![],
            vec![
                add_str(SeverityText, "A_SEV", false),
                add_str(EventName, "a_evt", true),
                add_int(SeverityNumber, 13, false),
            ],
            vec![
                redact_rec(Body, Some(r"user=(?P<u>[a-z]+)"), Some("MASKED:${u}")),
                redact_rec(SeverityText, None, None),
            ],
        ),
    ];

    let out = eval_ok(&compile_engine(&policies), &batch);
    assert_str(&out, Body, 0, "FINAL:bob:$");
    assert_str(&out, Body, 1, "FINAL:alice:$ ok");
    assert_int(&out, SeverityNumber, 0, 13);
    assert_int(&out, SeverityNumber, 1, 9);
    assert_str(&out, SeverityText, 0, "[REDACTED]");
    assert_none(&out, EventName, 0);
    assert_none(&out, EventName, 1);
}

/// Scenario: Transform a multi-variant `logs.body` batch (all 7 `AnyValue` types including CBOR `Map`/`Slice` and `Empty`) and batches missing root columns.
/// Guarantees: All 5 `ScalarValue` writes succeed on `body`, untouched CBOR `Map`/`Slice` and scalar body rows are preserved byte-for-byte, and `Add(Body = "")` behaves identically on 1-row and multi-row batches without a prior `body` column.
#[test]
fn test_all_record_field_targets_scalar_variants_and_cbor_preservation() {
    use AttributeValueType as Avt;
    use LogRecordField::*;

    let map_bytes = encode_cbor(&ciborium::Value::Map(vec![(
        ciborium::Value::Text("k".into()),
        ciborium::Value::Integer(7.into()),
    )]));
    let slice_bytes = encode_cbor(&ciborium::Value::Array(vec![ciborium::Value::Text(
        "item".into(),
    )]));

    let body_struct = StructArray::new(
        vec![
            Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
            Arc::new(Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true)),
            Arc::new(Field::new(consts::ATTRIBUTE_INT, DataType::Int64, true)),
            Arc::new(Field::new(
                consts::ATTRIBUTE_DOUBLE,
                DataType::Float64,
                true,
            )),
            Arc::new(Field::new(consts::ATTRIBUTE_BOOL, DataType::Boolean, true)),
            Arc::new(Field::new(consts::ATTRIBUTE_BYTES, DataType::Binary, true)),
            Arc::new(Field::new(consts::ATTRIBUTE_SER, DataType::Binary, true)),
        ]
        .into(),
        vec![
            Arc::new(UInt8Array::from(vec![
                Avt::Str as u8,
                Avt::Int as u8,
                Avt::Double as u8,
                Avt::Bool as u8,
                Avt::Bytes as u8,
                Avt::Map as u8,
                Avt::Slice as u8,
                Avt::Empty as u8,
            ])),
            Arc::new(StringArray::from(vec![
                Some("s"),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            ])),
            Arc::new(Int64Array::from(vec![
                None,
                Some(77),
                None,
                None,
                None,
                None,
                None,
                None,
            ])),
            Arc::new(Float64Array::from(vec![
                None,
                None,
                Some(2.25),
                None,
                None,
                None,
                None,
                None,
            ])),
            Arc::new(BooleanArray::from(vec![
                None,
                None,
                None,
                Some(true),
                None,
                None,
                None,
                None,
            ])),
            Arc::new(BinaryArray::from_opt_vec(vec![
                None,
                None,
                None,
                None,
                Some(&[0xde, 0xad]),
                None,
                None,
                None,
            ])),
            Arc::new(BinaryArray::from_opt_vec(vec![
                None,
                None,
                None,
                None,
                None,
                Some(map_bytes.as_slice()),
                Some(slice_bytes.as_slice()),
                None,
            ])),
        ],
        None,
    );
    let batch = logs_from_rb(
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt16, false),
                Field::new(consts::BODY, body_struct.data_type().clone(), true),
            ])),
            vec![
                Arc::new(UInt16Array::from((0u16..8).collect::<Vec<_>>())),
                Arc::new(body_struct),
            ],
        )
        .unwrap(),
    );

    let policies = vec![tx(
        "fill_empty_and_add_cols",
        vec![],
        vec![
            add_val(Body, ScalarValue::Bytes(vec![0xca, 0xfe]), false),
            add_int(SeverityNumber, 21, true),
            add_str(SeverityText, "FATAL", true),
            add_str(EventName, "audit", true),
        ],
        vec![],
    )];
    let out = eval_ok(&compile_engine(&policies), &batch);
    assert_str(&out, Body, 0, "s");
    assert_int(&out, Body, 1, 77);
    assert_eq!(rec_field(&out, Body, 2), Some(ExtractedValue::Double(2.25)));
    assert_eq!(rec_field(&out, Body, 3), Some(ExtractedValue::Bool(true)));
    assert_eq!(
        rec_field(&out, Body, 4),
        Some(ExtractedValue::Bytes(Cow::Borrowed(&[0xde, 0xad])))
    );
    assert_eq!(
        rec_field(&out, Body, 7),
        Some(ExtractedValue::Bytes(Cow::Borrowed(&[0xca, 0xfe])))
    );
    assert_int(&out, SeverityNumber, 0, 21);
    assert_str(&out, SeverityText, 0, "FATAL");
    assert_str(&out, EventName, 0, "audit");

    let out_root = out.get(ArrowPayloadType::Logs).unwrap();
    assert_eq!(
        out_root
            .column_by_name(consts::SEVERITY_NUMBER)
            .unwrap()
            .data_type(),
        &DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Int32))
    );
    for col_name in [consts::SEVERITY_TEXT, consts::EVENT_NAME] {
        assert_eq!(
            out_root.column_by_name(col_name).unwrap().data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
            "expected dictionary encoding for logs.{col_name}"
        );
    }

    // Untouched CBOR Map (row 5) and Slice (row 6) bodies are preserved byte-for-byte,
    // and `LogsBodyBuilder` / `AnyValuesRecordsBuilder` preserves dictionary encoding.
    let out_body = out
        .get(ArrowPayloadType::Logs)
        .unwrap()
        .column_by_name(consts::BODY)
        .unwrap()
        .as_any()
        .downcast_ref::<StructArray>()
        .unwrap();
    for (col_name, expected_val_ty) in [
        (consts::ATTRIBUTE_STR, DataType::Utf8),
        (consts::ATTRIBUTE_INT, DataType::Int64),
        (consts::ATTRIBUTE_BYTES, DataType::Binary),
        (consts::ATTRIBUTE_SER, DataType::Binary),
    ] {
        assert_eq!(
            out_body.column_by_name(col_name).unwrap().data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt16), Box::new(expected_val_ty)),
            "expected dictionary encoding for logs.body.{col_name}"
        );
    }
    let ser = ByteArrayAccessor::try_new(out_body.column_by_name(consts::ATTRIBUTE_SER).unwrap())
        .unwrap();
    assert_eq!(ser.slice_at(5), Some(map_bytes.as_slice()));
    assert_eq!(ser.slice_at(6), Some(slice_bytes.as_slice()));

    // Remaining scalar variants on Body (`Int`, `Double`, `Bool`, `String`) via upsert=true.
    for (val, expected) in [
        (ScalarValue::Int(-42), ExtractedValue::Int(-42)),
        (ScalarValue::Double(3.5), ExtractedValue::Double(3.5)),
        (ScalarValue::Bool(false), ExtractedValue::Bool(false)),
        (
            ScalarValue::String("hello".into()),
            ExtractedValue::Str("hello".into()),
        ),
    ] {
        let eng = compile_engine(&[tx(
            "set_body",
            vec![],
            vec![add_val(Body, val, true)],
            vec![],
        )]);
        assert_eq!(rec_field(&eval_ok(&eng, &batch), Body, 0), Some(expected));
    }

    // `Add(Body = "")` materializes `body` identically on 1-row and multi-row batches.
    let empty_eng = compile_engine(&[tx(
        "empty_body",
        vec![],
        vec![add_str(Body, "", true)],
        vec![],
    )]);
    for n in [1u16, 2u16] {
        let no_body = logs_from_rb(
            RecordBatch::try_new(
                Arc::new(Schema::new(vec![Field::new(
                    consts::ID,
                    DataType::UInt16,
                    false,
                )])),
                vec![Arc::new(UInt16Array::from((0..n).collect::<Vec<_>>()))],
            )
            .unwrap(),
        );
        let out_n = eval_ok(&empty_eng, &no_body);
        assert!(
            out_n
                .get(ArrowPayloadType::Logs)
                .unwrap()
                .column_by_name(consts::BODY)
                .is_some()
        );
    }
}

/// Scenario: Evaluate `Add(upsert=false)` and `Redact` against empty string `""`, `CBOR_NULL`, `Empty`, and non-string `Int` bodies.
/// Guarantees: Empty string `""`, `CBOR_NULL`, and `Empty` are treated as absent (overwritten by `upsert=false`, skipped by `Redact`); non-string `Int` is skipped by regex `Redact` and replaced by full-value `Redact`.
#[test]
fn test_absent_body_and_non_string_redact_semantics() {
    use AttributeValueType as Avt;
    use LogRecordField::Body;

    let body_struct = StructArray::new(
        vec![
            Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
            Arc::new(Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true)),
            Arc::new(Field::new(consts::ATTRIBUTE_INT, DataType::Int64, true)),
            Arc::new(Field::new(consts::ATTRIBUTE_SER, DataType::Binary, true)),
        ]
        .into(),
        vec![
            Arc::new(UInt8Array::from(vec![
                Avt::Str as u8,
                Avt::Map as u8,
                Avt::Empty as u8,
                Avt::Int as u8,
            ])),
            Arc::new(StringArray::from(vec![Some(""), None, None, None])),
            Arc::new(Int64Array::from(vec![None, None, None, Some(99)])),
            Arc::new(BinaryArray::from_opt_vec(vec![
                None,
                Some(&[CBOR_NULL][..]),
                None,
                None,
            ])),
        ],
        None,
    );
    let batch = logs_from_rb(
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                consts::BODY,
                body_struct.data_type().clone(),
                true,
            )])),
            vec![Arc::new(body_struct)],
        )
        .unwrap(),
    );

    let rx_out = eval_ok(
        &compile_engine(&[tx(
            "rx",
            vec![],
            vec![],
            vec![redact_rec(Body, Some(".*"), Some("X"))],
        )]),
        &batch,
    );
    assert_int(&rx_out, Body, 3, 99);

    let full_out = eval_ok(
        &compile_engine(&[tx(
            "full",
            vec![],
            vec![],
            vec![redact_rec(Body, None, Some("[MASK]"))],
        )]),
        &batch,
    );
    assert_str(&full_out, Body, 0, "");
    assert_none(&full_out, Body, 2);
    assert_str(&full_out, Body, 3, "[MASK]");

    let add_out = eval_ok(
        &compile_engine(&[tx(
            "fill",
            vec![],
            vec![add_str(Body, "filled", false)],
            vec![],
        )]),
        &batch,
    );
    for r in 0..3 {
        assert_str(&add_out, Body, r, "filled");
    }
    assert_int(&add_out, Body, 3, 99);
}

/// Scenario: Compile invalid and not-yet-supported transform policies alongside one valid record-field transform, and invoke `apply_spec_transforms_masked` directly with read-only targets.
/// Guarantees: Invalid ops, read-only fields, nested `LogAttribute` (`path.len() > 1`), and `BodyField` targets are rejected atomically at compile time while valid policies still execute; runtime guards treat read-only/non-finite ops as safe no-ops.
#[test]
fn test_compile_validation_unsupported_targets_and_runtime_guards() {
    use LogRecordField::*;
    let policies = vec![
        tx("empty_ops", vec![], vec![], vec![]),
        tx(
            "add_trace",
            vec![],
            vec![add_str(TraceId, "a", true)],
            vec![],
        ),
        tx("add_span", vec![], vec![add_str(SpanId, "a", true)], vec![]),
        tx(
            "add_unspec",
            vec![],
            vec![add_str(Unspecified, "a", true)],
            vec![],
        ),
        tx(
            "sev_zero",
            vec![],
            vec![add_int(SeverityNumber, 0, true)],
            vec![],
        ),
        tx(
            "sev_high",
            vec![],
            vec![add_int(SeverityNumber, 25, true)],
            vec![],
        ),
        tx(
            "sev_str",
            vec![],
            vec![add_str(SeverityNumber, "9", true)],
            vec![],
        ),
        tx(
            "sev_text_int",
            vec![],
            vec![add_int(SeverityText, 1, true)],
            vec![],
        ),
        tx(
            "event_bool",
            vec![],
            vec![add_val(EventName, ScalarValue::Bool(true), true)],
            vec![],
        ),
        tx(
            "nan_body",
            vec![],
            vec![add_val(Body, ScalarValue::Double(f64::NAN), true)],
            vec![],
        ),
        tx(
            "redact_sev_num",
            vec![],
            vec![],
            vec![redact_rec(SeverityNumber, None, None)],
        ),
        tx(
            "redact_trace",
            vec![],
            vec![],
            vec![redact_rec(TraceId, None, None)],
        ),
        tx(
            "bad_regex",
            vec![],
            vec![],
            vec![redact_rec(Body, Some("(unclosed"), None)],
        ),
        tx(
            "add_nested_attr",
            vec![],
            vec![LogAdd {
                target: LogTargetSelector::LogAttribute(AttributePath::nested(["a", "b"])),
                value: ScalarValue::String("v".into()),
                upsert: true,
            }],
            vec![],
        ),
        tx(
            "redact_body_field",
            vec![],
            vec![],
            vec![LogRedact {
                target: LogTargetSelector::BodyField(AttributePath::single("secret")),
                regex: None,
                replacement: None,
            }],
        ),
        Policy::log_transform(
            "rename_nested_attr",
            LogTransformPolicy {
                matches: vec![],
                rename: vec![LogRename {
                    from: LogAttributeSelector::LogAttribute(AttributePath::nested(["a", "b"])),
                    to: LogAttributeSelector::LogAttribute(AttributePath::single("c")),
                    upsert: false,
                }],
                add: vec![],
                remove: vec![],
                redact: vec![],
            },
        ),
        Policy::log_transform(
            "remove_body_field",
            LogTransformPolicy {
                matches: vec![],
                rename: vec![],
                add: vec![],
                remove: vec![LogRemove {
                    target: LogAttributeSelector::BodyField(AttributePath::single("x")),
                }],
                redact: vec![],
            },
        ),
        tx(
            "valid_tx",
            vec![],
            vec![add_str(EventName, "ok", true)],
            vec![],
        ),
    ];

    let compiled = PolicyEngine::compile(&policies).expect("compile returns CompileOutput");
    let err_ids: Vec<&str> = compiled
        .errors
        .iter()
        .map(|e| e.policy_id.as_str())
        .collect();
    for bad in [
        "empty_ops",
        "add_trace",
        "add_span",
        "add_unspec",
        "sev_zero",
        "sev_high",
        "sev_str",
        "sev_text_int",
        "event_bool",
        "nan_body",
        "redact_sev_num",
        "redact_trace",
        "bad_regex",
        "add_nested_attr",
        "redact_body_field",
        "rename_nested_attr",
        "remove_body_field",
    ] {
        assert!(err_ids.contains(&bad), "missing compile error for {bad}");
    }
    let err_msgs: HashMap<&str, &str> = compiled
        .errors
        .iter()
        .map(|e| (e.policy_id.as_str(), e.message.as_str()))
        .collect();
    assert!(
        err_msgs["redact_sev_num"].contains("non-string record_field cannot be redacted"),
        "unexpected redact_sev_num error: {}",
        err_msgs["redact_sev_num"]
    );
    assert!(
        err_msgs["redact_trace"].contains("read-only record_field cannot be redacted"),
        "unexpected redact_trace error: {}",
        err_msgs["redact_trace"]
    );
    assert_eq!(compiled.engine.policy_ids(), &["valid_tx"]);
    let out = eval_ok(
        &compiled.engine,
        &simple_batch(&[Some("hi")], &[9], &["INFO"]),
    );
    assert_str(&out, EventName, 0, "ok");

    // Direct runtime no-op check when bypassing `compile.rs`.
    let raw_tx = CompiledTransformPolicy::compile(
        "raw".into(),
        &LogTransformPolicy {
            matches: vec![],
            rename: vec![],
            add: vec![
                add_str(TraceId, "dead", true),
                add_val(Body, ScalarValue::Double(f64::INFINITY), true),
            ],
            remove: vec![],
            redact: vec![
                redact_rec(SpanId, None, None),
                redact_rec(SeverityNumber, None, None),
            ],
        },
    )
    .unwrap();
    let mut batch = simple_batch(&[Some("orig")], &[9], &["INFO"]);
    let mut mask = DenseBitset::new();
    mask.insert(0);
    apply_spec_transforms_masked(&mut batch, &[raw_tx], &[mask]).unwrap();
    assert_str(&batch, Body, 0, "orig");
    assert_int(&batch, SeverityNumber, 0, 9);
}

/// Scenario: Evaluate transform policies that match on pre-mutation root values and on flat/nested `LogAttribute` paths, with duplicate predicates across policies.
/// Guarantees: Transform matchers evaluate once against pre-mutation surviving rows, duplicate transform predicates are deduplicated in `transform_plan`, and attribute/nested-CBOR matchers drive record-field transforms.
#[test]
fn test_pre_mutation_matcher_isolation_and_attribute_matched_transforms() {
    use LogFieldSelector::{LogAttribute, RecordField};
    use LogRecordField::{EventName, SeverityText};

    let nested_cbor = ciborium::Value::Map(vec![(
        ciborium::Value::Text("tier".into()),
        ciborium::Value::Text("gold".into()),
    )]);
    let batch = build_custom_test_batch(
        vec![Some("msg-0"), Some("msg-1")],
        vec![9, 9],
        vec!["INFO", "INFO"],
        vec![[1u8; 16]; 2],
        vec![[1u8; 8]; 2],
        vec![(0, "env", ScalarValue::String("prod".into()))],
        vec![(0, "meta", nested_cbor)],
    );

    let eng = compile_engine(&[
        tx(
            "a_mutate_sev",
            vec![
                eq_str(LogAttribute(AttributePath::single("env")), "prod"),
                eq_str(
                    LogAttribute(AttributePath::nested(["meta", "tier"])),
                    "gold",
                ),
            ],
            vec![add_str(SeverityText, "MUTATED", true)],
            vec![],
        ),
        tx(
            "b_match_post",
            vec![eq_str(RecordField(SeverityText), "MUTATED")],
            vec![add_str(EventName, "saw_post", true)],
            vec![],
        ),
        tx(
            "c_match_pre",
            vec![eq_str(RecordField(SeverityText), "INFO")],
            vec![add_str(EventName, "saw_pre", true)],
            vec![],
        ),
        // Shares the identical `SeverityText == "INFO"` predicate with `c_match_pre`.
        tx(
            "d_dedup_pred",
            vec![eq_str(RecordField(SeverityText), "INFO")],
            vec![add_str(EventName, "saw_pre", false)],
            vec![],
        ),
    ]);
    assert_eq!(eng.num_transform_predicates(), 4);

    let out = eval_ok(&eng, &batch);
    assert_str(&out, SeverityText, 0, "MUTATED");
    assert_str(&out, SeverityText, 1, "INFO");
    assert_str(&out, EventName, 0, "saw_pre");
    assert_str(&out, EventName, 1, "saw_pre");
}

/// Scenario: Run root-only transforms and attribute-matched filter+transform pipelines against `encode_transport_optimized()` OTAP batches.
/// Guarantees: Root-only transforms skip `decode_transport_optimized_ids()` (preserving `DELTA` encoding on `logs.id`), while attribute-matched pipelines match plain OTLP output identically.
#[test]
fn test_transport_optimized_parity_and_root_only_fast_path() {
    use LogFieldSelector::{LogAttribute, RecordField};
    use LogRecordField::{Body, EventName};

    let logs_data = LogsData {
        resource_logs: vec![ResourceLogs {
            scope_logs: vec![ScopeLogs {
                log_records: (0..4)
                    .map(|i| {
                        LogRecord::build()
                            .severity_number(9)
                            .severity_text("INFO")
                            .body(AnyValue::new_string(format!("msg secret=val{i} ok")))
                            .attributes(vec![KeyValue::new(
                                "env",
                                AnyValue::new_string(format!("e{i}")),
                            )])
                            .finish()
                    })
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        }],
    };
    let plain = encode_otlp_logs(&logs_data);
    let mut transport = plain.clone();
    transport.encode_transport_optimized().unwrap();
    assert_eq!(
        id_encoding(&transport).as_deref(),
        Some(consts::metadata::encodings::DELTA)
    );

    let root_eng = compile_engine(&[tx(
        "redact_body",
        vec![LogMatcher {
            field: RecordField(Body),
            predicate: Predicate::Contains(ScalarValue::String("secret=".into())),
            negate: false,
        }],
        vec![],
        vec![redact_rec(
            Body,
            Some(r"secret=[a-z0-9]+"),
            Some("secret=[MASKED]"),
        )],
    )]);
    let plain_out = eval_ok(&root_eng, &plain);
    let trans_out = eval_ok(&root_eng, &transport);
    assert_eq!(
        id_encoding(&trans_out).as_deref(),
        Some(consts::metadata::encodings::DELTA)
    );
    assert_eq!(
        otlp_summary(&decode_otlp_logs(plain_out)),
        otlp_summary(&decode_otlp_logs(trans_out))
    );

    let mixed_eng = compile_engine(&[
        Policy::log_filter(
            "drop_e0",
            vec![eq_str(LogAttribute(AttributePath::single("env")), "e0")],
            Action::Drop,
        ),
        tx(
            "tag_e2",
            vec![eq_str(LogAttribute(AttributePath::single("env")), "e2")],
            vec![add_str(EventName, "matched_e2", true)],
            vec![],
        ),
    ]);
    let summary = otlp_summary(&decode_otlp_logs(eval_ok(&mixed_eng, &transport)));
    assert_eq!(
        summary,
        otlp_summary(&decode_otlp_logs(eval_ok(&mixed_eng, &plain)))
    );
    assert_eq!(summary.len(), 3);
    assert!(summary.iter().any(|(_, _, _, ev, _)| ev == "matched_e2"));
}

/// Scenario: Transform a minimal batch with omitted optional columns, dictionary-encoded `severity_number`, and null dictionary values in `logs.body`.
/// Guarantees: Omitted columns survive transforms without panics, dictionary `severity_number` reads/writes cleanly, and null dictionary slots do not leak masked backing bytes.
#[test]
fn test_omitted_columns_dict_severity_and_null_dict_safety() {
    use LogRecordField::{Body, EventName, SeverityNumber};

    let str_parts = ["SECRET_MASKED", "token=abc123"];
    let str_vals = StringArray::try_new(
        OffsetBuffer::from_lengths(str_parts.iter().map(|s| s.len())),
        Buffer::from_slice_ref(str_parts.concat().as_bytes()),
        Some(NullBuffer::from(vec![false, true])),
    )
    .unwrap();
    let body_struct = StructArray::try_new(
        vec![
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(
                consts::ATTRIBUTE_STR,
                DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                true,
            ),
        ]
        .into(),
        vec![
            Arc::new(UInt8Array::from(vec![
                AttributeValueType::Str as u8,
                AttributeValueType::Str as u8,
            ])),
            Arc::new(
                DictionaryArray::<UInt16Type>::try_new(
                    UInt16Array::from(vec![Some(0), Some(1)]),
                    Arc::new(str_vals),
                )
                .unwrap(),
            ),
        ],
        None,
    )
    .unwrap();
    let dict_sev = DictionaryArray::<UInt8Type>::try_new(
        UInt8Array::from(vec![Some(0), Some(1)]),
        Arc::new(Int32Array::from(vec![0, 9])),
    )
    .unwrap();
    let batch = logs_from_rb(
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::BODY, body_struct.data_type().clone(), true),
                Field::new(consts::SEVERITY_NUMBER, dict_sev.data_type().clone(), true),
            ])),
            vec![Arc::new(body_struct), Arc::new(dict_sev)],
        )
        .unwrap(),
    );

    let eng = compile_engine(&[tx(
        "dict_and_omitted",
        vec![],
        vec![
            add_int(SeverityNumber, 13, false),
            add_str(EventName, "ev", true),
        ],
        vec![redact_rec(Body, Some(r"token=[a-z0-9]+"), Some("token=X"))],
    )]);
    let out = eval_ok(&eng, &batch);
    assert_str(&out, Body, 0, "");
    assert_str(&out, Body, 1, "token=X");
    assert_int(&out, SeverityNumber, 0, 13);
    assert_int(&out, SeverityNumber, 1, 9);
    assert_str(&out, EventName, 0, "ev");
}

/// Scenario: Evaluate filter + transform policies with `PolicyMatchStats` enabled across partial survival, full drop, and evaluation error.
/// Guarantees: Transform policies record `hits` only (`misses == 0`) on surviving rows, record 0 hits when all rows are dropped, and leave caller `stats` untouched when evaluation returns `Err`.
#[test]
fn test_transform_match_stats_and_filter_survival() {
    use LogFieldSelector::RecordField;
    use LogRecordField::{EventName, SeverityText};

    let eng = compile_engine(&[
        Policy::log_filter(
            "drop_debug",
            vec![eq_str(RecordField(SeverityText), "DEBUG")],
            Action::Drop,
        ),
        tx(
            "tx_all",
            vec![],
            vec![add_str(EventName, "tagged", true)],
            vec![],
        ),
    ]);
    let mut scratch = EvaluationScratch::new();
    let mut stats = eng.new_match_stats();

    let partial = simple_batch(
        &[Some("a"), Some("b"), Some("c")],
        &[5, 9, 17],
        &["DEBUG", "INFO", "ERROR"],
    );
    let out = eng
        .evaluate(&partial, &mut scratch, Some(&mut stats))
        .unwrap();
    assert_eq!(
        (out.kept_rows, out.dropped_rows, stats.evaluated_rows()),
        (2, 1, 3)
    );
    let map: HashMap<_, _> = stats.iter(&eng).unwrap().collect();
    assert_eq!(map["drop_debug"], PolicyMatchCount { hits: 1, misses: 0 });
    assert_eq!(map["tx_all"], PolicyMatchCount { hits: 2, misses: 0 });

    let all_drop = simple_batch(&[Some("d")], &[5], &["DEBUG"]);
    assert!(
        eng.evaluate(&all_drop, &mut scratch, Some(&mut stats))
            .unwrap()
            .records
            .is_none()
    );
    let map2: HashMap<_, _> = stats.iter(&eng).unwrap().collect();
    assert_eq!(map2["drop_debug"], PolicyMatchCount { hits: 2, misses: 0 });
    assert_eq!(map2["tx_all"], PolicyMatchCount { hits: 2, misses: 0 });

    // Stale stats from a different engine returns Err and leaves `stats` untouched.
    let other_eng = compile_engine(&[tx(
        "other",
        vec![],
        vec![add_str(EventName, "x", true)],
        vec![],
    )]);
    let before = stats.clone();
    assert!(matches!(
        other_eng.evaluate(&partial, &mut scratch, Some(&mut stats)),
        Err(PolicyError::Evaluation(_))
    ));
    assert_eq!(stats, before);
}

/// Scenario: Trigger corrupt CBOR in a negated transform matcher, redaction expansion overflow (`MAX_REDACTION_EXPANSION_BYTES`), and unsupported root column types.
/// Guarantees: Corrupt CBOR fails open per policy (even under `negate: true`), redaction expansion overflow fails open per row while other rows still redact, and invalid column schemas return `PolicyError::Evaluation`.
#[test]
fn test_cbor_fail_open_redaction_overflow_and_schema_errors() {
    use LogRecordField::{Body, EventName};

    let bad_cbor_body = StructArray::new(
        vec![
            Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
            Arc::new(Field::new(consts::ATTRIBUTE_SER, DataType::Binary, true)),
        ]
        .into(),
        vec![
            Arc::new(UInt8Array::from(vec![AttributeValueType::Map as u8])),
            Arc::new(BinaryArray::from_opt_vec(vec![Some(&[0xffu8, 0xff][..])])),
        ],
        None,
    );
    let cbor_batch = logs_from_rb(
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::BODY, bad_cbor_body.data_type().clone(), true),
                Field::new(consts::EVENT_NAME, DataType::Utf8, true),
            ])),
            vec![
                Arc::new(bad_cbor_body),
                Arc::new(StringArray::from(vec![Some("orig")])),
            ],
        )
        .unwrap(),
    );
    let neg_cbor_eng = compile_engine(&[tx(
        "neg_cbor",
        vec![LogMatcher {
            field: LogFieldSelector::BodyField(AttributePath::single("x")),
            predicate: Predicate::Exists,
            negate: true,
        }],
        vec![add_str(EventName, "should_not_apply", true)],
        vec![],
    )]);
    assert_str(&eval_ok(&neg_cbor_eng, &cbor_batch), EventName, 0, "orig");

    // Redaction expansion overflow fails open per row (row 0 untouched, row 1 redacted).
    let huge_body = "a".repeat(5_000);
    let huge_repl = "X".repeat(200);
    let overflow_batch = simple_batch(&[Some(&huge_body), Some("a")], &[9, 9], &["INFO", "INFO"]);
    let overflow_eng = compile_engine(&[tx(
        "overflow",
        vec![],
        vec![],
        vec![redact_rec(Body, Some("a"), Some(&huge_repl))],
    )]);
    let overflow_out = eval_ok(&overflow_eng, &overflow_batch);
    assert_str(&overflow_out, Body, 0, &huge_body);
    assert_str(&overflow_out, Body, 1, &huge_repl);

    // Unsupported root column types (including non-Struct `logs.body`) are rejected cleanly.
    let bad_body = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            consts::BODY,
            DataType::Int32,
            true,
        )])),
        vec![Arc::new(Int32Array::from(vec![Some(1)]))],
    )
    .unwrap();
    assert!(validate_root_editors_for_test(&bad_body, true, false, false).is_err());

    let str_body = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            consts::BODY,
            DataType::Utf8,
            true,
        )])),
        vec![Arc::new(StringArray::from(vec![Some("ok")]))],
    )
    .unwrap();
    assert!(validate_root_editors_for_test(&str_body, true, false, false).is_err());

    let bad_sev_text = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            consts::SEVERITY_TEXT,
            DataType::Int32,
            true,
        )])),
        vec![Arc::new(Int32Array::from(vec![Some(1)]))],
    )
    .unwrap();
    assert!(validate_root_editors_for_test(&bad_sev_text, false, true, false).is_err());

    let bad_sev_num = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            consts::SEVERITY_NUMBER,
            DataType::Utf8,
            true,
        )])),
        vec![Arc::new(StringArray::from(vec![Some("9")]))],
    )
    .unwrap();
    assert!(validate_root_editors_for_test(&bad_sev_num, false, false, true).is_err());

    let int64_sev_num = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            consts::SEVERITY_NUMBER,
            DataType::Int64,
            true,
        )])),
        vec![Arc::new(Int64Array::from(vec![Some(9)]))],
    )
    .unwrap();
    assert!(validate_root_editors_for_test(&int64_sev_num, false, false, true).is_err());
}

/// Scenario: Clear all values of an existing root string column via `Redact(replacement="")` (including on a single-column synthetic batch) and transform a high-cardinality (`>256` distinct values) root string column.
/// Guarantees: An all-null optional root column is omitted from the rebuilt `RecordBatch` without losing `num_rows()`, and `StringArrayBuilder` automatically upgrades dictionary index width from `UInt8` to `UInt16` when cardinality exceeds 256.
#[test]
fn test_root_str_builder_omits_all_null_column_and_upgrades_dict_width() {
    use LogRecordField::EventName;

    // Clearing the only column in a batch omits it while preserving `num_rows()`.
    let single_col_batch = logs_from_rb(
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                consts::EVENT_NAME,
                DataType::Utf8,
                true,
            )])),
            vec![Arc::new(StringArray::from(vec![Some("a"), Some("b")]))],
        )
        .unwrap(),
    );
    let clear_eng = compile_engine(&[tx(
        "clear_events",
        vec![],
        vec![],
        vec![redact_rec(EventName, None, Some(""))],
    )]);
    let cleared = eval_ok(&clear_eng, &single_col_batch);
    let cleared_root = cleared.get(ArrowPayloadType::Logs).unwrap();
    assert_eq!(cleared_root.num_rows(), 2);
    assert!(cleared_root.column_by_name(consts::EVENT_NAME).is_none());
    assert_none(&cleared, EventName, 0);
    assert_none(&cleared, EventName, 1);

    // High-cardinality (>256 distinct values) root string column upgrades to UInt16 dictionary.
    let events: Vec<String> = (0..300).map(|i| format!("evt_{i}")).collect();
    let hi_card_batch = logs_from_rb(
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                consts::EVENT_NAME,
                DataType::Utf8,
                true,
            )])),
            vec![Arc::new(StringArray::from(events))],
        )
        .unwrap(),
    );
    let redact_one = compile_engine(&[tx(
        "redact_one",
        vec![],
        vec![],
        vec![redact_rec(EventName, Some("^evt_0$"), Some("REDACTED"))],
    )]);
    let hi_out = eval_ok(&redact_one, &hi_card_batch);
    assert_eq!(
        hi_out
            .get(ArrowPayloadType::Logs)
            .unwrap()
            .column_by_name(consts::EVENT_NAME)
            .unwrap()
            .data_type(),
        &DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8))
    );
    assert_str(&hi_out, EventName, 0, "REDACTED");
    assert_str(&hi_out, EventName, 299, "evt_299");
}

fn tx4(
    id: &str,
    matches: Vec<LogMatcher>,
    rename: Vec<LogRename>,
    add: Vec<LogAdd>,
    remove: Vec<LogRemove>,
    redact: Vec<LogRedact>,
) -> Policy {
    Policy::log_transform(
        id,
        LogTransformPolicy {
            matches,
            rename,
            add,
            remove,
            redact,
        },
    )
}

fn rename_attr(from: &str, to: &str, upsert: bool) -> LogRename {
    LogRename {
        from: LogAttributeSelector::LogAttribute(AttributePath::single(from)),
        to: LogAttributeSelector::LogAttribute(AttributePath::single(to)),
        upsert,
    }
}

fn add_attr_val(key: &str, value: ScalarValue, upsert: bool) -> LogAdd {
    LogAdd {
        target: LogTargetSelector::LogAttribute(AttributePath::single(key)),
        value,
        upsert,
    }
}

fn add_attr(key: &str, s: &str, upsert: bool) -> LogAdd {
    add_attr_val(key, ScalarValue::String(s.into()), upsert)
}

fn remove_attr(key: &str) -> LogRemove {
    LogRemove {
        target: LogAttributeSelector::LogAttribute(AttributePath::single(key)),
    }
}

fn redact_attr(key: &str, regex: Option<&str>, replacement: Option<&str>) -> LogRedact {
    LogRedact {
        target: LogTargetSelector::LogAttribute(AttributePath::single(key)),
        regex: regex.map(str::to_owned),
        replacement: replacement.map(str::to_owned),
    }
}

fn attr_at<'a>(records: &'a OtapArrowRecords, key: &str, row: usize) -> Option<ExtractedValue<'a>> {
    LogsBatchView::try_new(records)
        .unwrap()
        .unwrap()
        .extract_field_at_row(
            &LogFieldSelector::LogAttribute(AttributePath::single(key)),
            row,
        )
}

fn assert_attr_str(records: &OtapArrowRecords, key: &str, row: usize, expected: &str) {
    assert_eq!(
        attr_at(records, key, row),
        Some(ExtractedValue::Str(expected.into()))
    );
}

fn assert_attr_none(records: &OtapArrowRecords, key: &str, row: usize) {
    assert_eq!(attr_at(records, key, row), None);
}

/// Scenario: Run competing flat-attribute transform policies passed in reverse `Policy.id` order (`z_policy` before `a_policy`) across all 4 stages (`Rename -> Add -> Remove -> Redact`).
/// Guarantees: Global stage order executes Stage 1 Rename before Stage 2 Add, Stage 2 Add before Stage 3 Remove, and Stage 3 Remove before Stage 4 Redact across policies, while ascending `Policy.id` deterministically breaks same-stage ties.
#[test]
fn test_global_4stage_order_and_policy_id_tiebreaking_for_flat_attrs() {
    let batch = build_custom_test_batch(
        vec![Some("login user=alice ok")],
        vec![9],
        vec!["INFO"],
        vec![[1u8; 16]],
        vec![[1u8; 8]],
        vec![
            (0, "a", ScalarValue::String("orig_a".into())),
            (0, "src_a", ScalarValue::String("from_a".into())),
            (0, "src_z", ScalarValue::String("from_z".into())),
            (
                0,
                "gone_before_redact",
                ScalarValue::String("pii=123".into()),
            ),
            (0, "chain", ScalarValue::String("secret=abc".into())),
        ],
        vec![],
    );

    let policies = vec![
        tx4(
            "z_policy",
            vec![],
            vec![
                rename_attr("a", "b", false),
                rename_attr("src_z", "tie_ren", false),
            ],
            vec![
                add_attr("tie_add_no", "from_z", false),
                add_attr("tie_add_yes", "from_z", true),
                add_attr("add_then_del", "ephemeral", true),
            ],
            vec![remove_attr("gone_before_redact")],
            vec![redact_attr(
                "chain",
                Some("MASKED:([a-z]+)"),
                Some("FINAL:$1"),
            )],
        ),
        tx4(
            "a_policy",
            vec![],
            vec![rename_attr("src_a", "tie_ren", false)],
            vec![
                add_attr("b", "added_b", false),
                add_attr("tie_add_no", "from_a", false),
                add_attr("tie_add_yes", "from_a", true),
            ],
            vec![remove_attr("add_then_del")],
            vec![
                redact_attr("gone_before_redact", None, Some("SHOULD_NOT_INSERT")),
                redact_attr("chain", Some("secret=([a-z]+)"), Some("MASKED:$1")),
                redact_rec(
                    LogRecordField::Body,
                    Some("user=([a-z]+)"),
                    Some("user=[MASKED:$1]"),
                ),
            ],
        ),
    ];

    let out = eval_ok(&compile_engine(&policies), &batch);
    assert_str(
        &out,
        LogRecordField::Body,
        0,
        "login user=[MASKED:alice] ok",
    );
    // Stage 1 Rename (`z_policy`: a -> b) ran before Stage 2 Add (`a_policy`: b = "added_b", upsert=false).
    assert_attr_none(&out, "a", 0);
    assert_attr_str(&out, "b", 0, "orig_a");
    // Ascending Policy.id tiebreak: `a_policy` won upsert=false Rename/Add; `z_policy` won upsert=true Add.
    assert_attr_none(&out, "src_a", 0);
    assert_attr_str(&out, "src_z", 0, "from_z");
    assert_attr_str(&out, "tie_ren", 0, "from_a");
    assert_attr_str(&out, "tie_add_no", 0, "from_a");
    assert_attr_str(&out, "tie_add_yes", 0, "from_z");
    // Stage 2 Add -> Stage 3 Remove removed `add_then_del`; Stage 3 Remove -> Stage 4 Redact skipped removed key.
    assert_attr_none(&out, "add_then_del", 0);
    assert_attr_none(&out, "gone_before_redact", 0);
    // Stage 4 chained regex Redact: `a_policy` then `z_policy`.
    assert_attr_str(&out, "chain", 0, "FINAL:abc");
}

/// Scenario: Write all 5 `ScalarValue` types to flat `LogAttribute`s, flat-rename a CBOR `Map` attribute, preserve untouched CBOR `Map`/`Slice` and `Empty` attributes, and round-trip through OTLP decoding.
/// Guarantees: All scalar types round-trip cleanly, renamed and untouched CBOR payloads keep exact bytes, rebuilt `LogAttrs` uses adaptive dictionary encoding on `key` and `PLAIN` encoding on `parent_id`, and `Empty` attributes survive.
#[test]
fn test_flat_attrs_all_scalars_cbor_rename_and_dictionary_encoding() {
    let map_val = ciborium::Value::Map(vec![(
        ciborium::Value::Text("nested".into()),
        ciborium::Value::Integer(42.into()),
    )]);
    let slice_val = ciborium::Value::Array(vec![ciborium::Value::Text("elem".into())]);
    let map_bytes = encode_cbor(&map_val);
    let slice_bytes = encode_cbor(&slice_val);

    let mut batch = build_custom_test_batch(
        vec![Some("m0"), Some("m1")],
        vec![9, 9],
        vec!["INFO", "INFO"],
        vec![[1u8; 16]; 2],
        vec![[1u8; 8]; 2],
        vec![],
        vec![],
    );
    // Build a 4-row LogAttrs batch containing Str, CBOR Map, CBOR Slice, and Empty attributes.
    let attrs_rb = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            Field::new(consts::ATTRIBUTE_SER, DataType::Binary, true),
        ])),
        vec![
            Arc::new(UInt16Array::from(vec![0u16, 0, 0, 1])),
            Arc::new(StringArray::from(vec![
                "keep",
                "old_map",
                "untouched_slice",
                "empty_attr",
            ])),
            Arc::new(UInt8Array::from(vec![
                AttributeValueType::Str as u8,
                AttributeValueType::Map as u8,
                AttributeValueType::Slice as u8,
                AttributeValueType::Empty as u8,
            ])),
            Arc::new(StringArray::from(vec![Some("ok"), None, None, None])),
            Arc::new(BinaryArray::from_opt_vec(vec![
                None,
                Some(map_bytes.as_slice()),
                Some(slice_bytes.as_slice()),
                None,
            ])),
        ],
    )
    .unwrap();
    batch.set(ArrowPayloadType::LogAttrs, attrs_rb).unwrap();

    let eng = compile_engine(&[tx4(
        "scalars_and_cbor_rename",
        vec![],
        vec![rename_attr("old_map", "new_map", true)],
        vec![
            add_attr("a_str", "hello", true),
            add_attr_val("a_int", ScalarValue::Int(-7), true),
            add_attr_val("a_dbl", ScalarValue::Double(1.25), true),
            add_attr_val("a_bool", ScalarValue::Bool(true), true),
            add_attr_val("a_bytes", ScalarValue::Bytes(vec![0xab, 0xcd]), true),
        ],
        vec![],
        vec![],
    )]);

    let out = eval_ok(&eng, &batch);
    assert_attr_str(&out, "keep", 0, "ok");
    assert_attr_str(&out, "a_str", 0, "hello");
    assert_eq!(attr_at(&out, "a_int", 0), Some(ExtractedValue::Int(-7)));
    assert_eq!(
        attr_at(&out, "a_dbl", 0),
        Some(ExtractedValue::Double(1.25))
    );
    assert_eq!(attr_at(&out, "a_bool", 0), Some(ExtractedValue::Bool(true)));
    assert_eq!(
        attr_at(&out, "a_bytes", 0),
        Some(ExtractedValue::Bytes(Cow::Borrowed(&[0xab, 0xcd])))
    );
    assert_attr_none(&out, "old_map", 0);

    // Verify exact CBOR bytes on renamed `new_map` and untouched `untouched_slice`, plus adaptive dict key and PLAIN parent_id.
    let out_attrs = out.get(ArrowPayloadType::LogAttrs).unwrap();
    let out_schema = out_attrs.schema();
    let pid_field = out_schema.field_with_name(consts::PARENT_ID).unwrap();
    assert_eq!(
        pid_field
            .metadata()
            .get(consts::metadata::COLUMN_ENCODING)
            .map(String::as_str),
        Some(consts::metadata::encodings::PLAIN)
    );
    assert_eq!(
        out_attrs
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .data_type(),
        &DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8))
    );
    let keys_acc = otel_arrow_dfe_pdata::arrays::StringArrayAccessor::try_new(
        out_attrs.column_by_name(consts::ATTRIBUTE_KEY).unwrap(),
    )
    .unwrap();
    let ser_acc =
        ByteArrayAccessor::try_new(out_attrs.column_by_name(consts::ATTRIBUTE_SER).unwrap())
            .unwrap();
    let mut saw_new_map = false;
    let mut saw_slice = false;
    let mut saw_empty = false;
    let type_arr = out_attrs
        .column_by_name(consts::ATTRIBUTE_TYPE)
        .unwrap()
        .as_any()
        .downcast_ref::<UInt8Array>()
        .unwrap();
    for r in 0..out_attrs.num_rows() {
        match keys_acc.str_at(r) {
            Some("new_map") => {
                assert_eq!(ser_acc.slice_at(r), Some(map_bytes.as_slice()));
                saw_new_map = true;
            }
            Some("untouched_slice") => {
                assert_eq!(ser_acc.slice_at(r), Some(slice_bytes.as_slice()));
                saw_slice = true;
            }
            Some("empty_attr") => {
                assert_eq!(type_arr.value(r), AttributeValueType::Empty as u8);
                saw_empty = true;
            }
            _ => {}
        }
    }
    assert!(saw_new_map && saw_slice && saw_empty);

    // Round-trip through OTLP decoding succeeds cleanly.
    let decoded = decode_otlp_logs(out);
    assert_eq!(decoded.resource_logs[0].scope_logs[0].log_records.len(), 2);
}

/// Scenario: Exercise duplicate input attribute keys, `Rename` no-ops/overwrites, `Redact` on non-string/missing/empty-replacement flat attrs, and regex expansion overflow on a flat attribute.
/// Guarantees: Duplicate keys follow last-write-wins dedup, `Rename(upsert=false)` preserves source on collision, `Redact` never inserts missing keys, `replacement=""` writes `""` without deleting the attribute, and expansion overflow fails open per row.
#[test]
fn test_flat_attrs_dedup_rename_and_redact_edge_cases() {
    let huge_val = "a".repeat(5_000);
    let huge_repl = "X".repeat(200);
    let batch = build_custom_test_batch(
        vec![Some("r0"), Some("r1")],
        vec![9, 9],
        vec!["INFO", "INFO"],
        vec![[1u8; 16]; 2],
        vec![[1u8; 8]; 2],
        vec![
            (0, "dup", ScalarValue::String("old".into())),
            (0, "dup", ScalarValue::String("latest".into())),
            (0, "same", ScalarValue::String("stay".into())),
            (0, "src_keep", ScalarValue::String("s".into())),
            (0, "dst_keep", ScalarValue::String("d".into())),
            (0, "src_over", ScalarValue::String("s2".into())),
            (0, "dst_over", ScalarValue::String("d2".into())),
            (0, "num_attr", ScalarValue::Int(7)),
            (0, "clear_me", ScalarValue::String("secret".into())),
            (0, "overflow", ScalarValue::String(huge_val.clone())),
            (1, "overflow", ScalarValue::String("a".into())),
        ],
        vec![],
    );

    let eng = compile_engine(&[tx4(
        "edges",
        vec![],
        vec![
            rename_attr("same", "same", true),
            rename_attr("missing_src", "never_created", true),
            rename_attr("src_keep", "dst_keep", false),
            rename_attr("src_over", "dst_over", true),
            rename_attr("dup", "dup_renamed", true),
        ],
        vec![],
        vec![],
        vec![
            redact_attr("missing_redact", None, Some("NOPE")),
            redact_attr("num_attr", Some(".*"), Some("NOPE")),
            redact_attr("clear_me", None, Some("")),
            redact_attr("overflow", Some("a"), Some(&huge_repl)),
        ],
    )]);

    let out = eval_ok(&eng, &batch);
    assert_attr_none(&out, "dup", 0);
    assert_attr_str(&out, "dup_renamed", 0, "latest");
    assert_attr_str(&out, "same", 0, "stay");
    assert_attr_none(&out, "never_created", 0);
    assert_attr_str(&out, "src_keep", 0, "s");
    assert_attr_str(&out, "dst_keep", 0, "d");
    assert_attr_none(&out, "src_over", 0);
    assert_attr_str(&out, "dst_over", 0, "s2");
    assert_attr_none(&out, "missing_redact", 0);
    assert_eq!(attr_at(&out, "num_attr", 0), Some(ExtractedValue::Int(7)));
    // Empty replacement writes `""` on flat LogAttribute without deleting the key.
    assert_attr_str(&out, "clear_me", 0, "");
    // Expansion overflow fails open on row 0 while row 1 redacts normally.
    assert_attr_str(&out, "overflow", 0, &huge_val);
    assert_attr_str(&out, "overflow", 1, &huge_repl);
}

/// Scenario: Add/redact flat attributes on rows with null `logs.id`, missing `logs.id` column, colliding existing `LogAttrs.parent_id`, and exhausted `u16` ID space (all 65,536 IDs occupied).
/// Guarantees: `Add` allocates unused `u16` IDs without colliding, `Redact` (`UpdateExistingOnly`) never allocates an ID for a null-ID row, and `u16` exhaustion fails open without dirtying `logs.id`.
#[test]
fn test_flat_attrs_u16_log_id_allocation_and_exhaustion_fail_open() {
    // 1. Null `logs.id` avoids collision with orphan `parent_id = 0` in `LogAttrs`, and Redact does not allocate an ID.
    let root_with_null_id = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt16, true),
            Field::new(consts::SEVERITY_TEXT, DataType::Utf8, true),
        ])),
        vec![
            Arc::new(UInt16Array::from(vec![None, Some(1), None])),
            Arc::new(StringArray::from(vec![
                Some("ADD"),
                Some("KEEP"),
                Some("REDACT"),
            ])),
        ],
    )
    .unwrap();
    let mut batch = logs_from_rb(root_with_null_id);
    batch
        .set(
            ArrowPayloadType::LogAttrs,
            build_attr_batch(vec![(0, "orphan", ScalarValue::String("x".into()))], vec![]),
        )
        .unwrap();

    let eng = compile_engine(&[
        tx4(
            "add_on_add",
            vec![eq_str(
                LogFieldSelector::RecordField(LogRecordField::SeverityText),
                "ADD",
            )],
            vec![],
            vec![add_attr("added", "yes", true)],
            vec![],
            vec![],
        ),
        tx4(
            "redact_on_redact",
            vec![eq_str(
                LogFieldSelector::RecordField(LogRecordField::SeverityText),
                "REDACT",
            )],
            vec![],
            vec![],
            vec![],
            vec![redact_attr("missing", None, Some("MASK"))],
        ),
    ]);
    let out = eval_ok(&eng, &batch);
    let out_ids = out
        .get(ArrowPayloadType::Logs)
        .unwrap()
        .column_by_name(consts::ID)
        .unwrap()
        .as_any()
        .downcast_ref::<UInt16Array>()
        .unwrap();
    assert_eq!(out_ids.value(0), 2);
    assert_eq!(out_ids.value(1), 1);
    assert!(
        out_ids.is_null(2),
        "UpdateExistingOnly redact must not allocate a log ID"
    );
    assert_attr_str(&out, "added", 0, "yes");

    // 2. Missing `logs.id` column allocates ID 0 cleanly when adding an attribute.
    let no_id_batch = logs_from_rb(
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                consts::SEVERITY_TEXT,
                DataType::Utf8,
                true,
            )])),
            vec![Arc::new(StringArray::from(vec![Some("INFO")]))],
        )
        .unwrap(),
    );
    let add_eng = compile_engine(&[tx4(
        "add_all",
        vec![],
        vec![],
        vec![add_attr("k", "v", true)],
        vec![],
        vec![],
    )]);
    let no_id_out = eval_ok(&add_eng, &no_id_batch);
    assert_attr_str(&no_id_out, "k", 0, "v");

    // 3. Exhausted `u16` ID space (0..=65535 all used) + extra null-ID row fails open without dirtying `logs.id`.
    let mut full_ids: Vec<Option<u16>> = (0..=u16::MAX).map(Some).collect();
    full_ids.push(None);
    let full_root = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            consts::ID,
            DataType::UInt16,
            true,
        )])),
        vec![Arc::new(UInt16Array::from(full_ids))],
    )
    .unwrap();
    let mut full_batch = logs_from_rb(full_root);
    let raw_tx = CompiledTransformPolicy::compile(
        "add_exhausted".into(),
        &LogTransformPolicy {
            matches: vec![],
            rename: vec![],
            add: vec![add_attr("k", "v", true)],
            remove: vec![],
            redact: vec![],
        },
    )
    .unwrap();
    let mut mask = DenseBitset::new();
    mask.insert(u32::from(u16::MAX) + 1);
    apply_spec_transforms_masked(&mut full_batch, &[raw_tx], &[mask]).unwrap();
    let ids_after = full_batch
        .get(ArrowPayloadType::Logs)
        .unwrap()
        .column_by_name(consts::ID)
        .unwrap()
        .as_any()
        .downcast_ref::<UInt16Array>()
        .unwrap();
    assert!(ids_after.is_null(usize::from(u16::MAX) + 1));
    assert!(full_batch.get(ArrowPayloadType::LogAttrs).is_none());
}

/// Scenario: Remove all attributes from `LogAttrs`, and mutate a subset of attributes on a `LogAttrs` batch carrying `SORT_COLUMNS` plus custom schema metadata.
/// Guarantees: Removing every attribute removes `ArrowPayloadType::LogAttrs` entirely, while partial mutation strips `SORT_COLUMNS` and preserves other schema metadata.
#[test]
fn test_flat_attrs_remove_all_drops_payload_and_strips_sort_columns() {
    let mut batch = build_custom_test_batch(
        vec![Some("m0")],
        vec![9],
        vec!["INFO"],
        vec![[1u8; 16]],
        vec![[1u8; 8]],
        vec![(0, "only", ScalarValue::String("bye".into()))],
        vec![],
    );
    let remove_all_eng = compile_engine(&[tx4(
        "rm_only",
        vec![],
        vec![],
        vec![],
        vec![remove_attr("only")],
        vec![],
    )]);
    let empty_out = eval_ok(&remove_all_eng, &batch);
    assert!(empty_out.get(ArrowPayloadType::LogAttrs).is_none());

    // Partial mutation strips SORT_COLUMNS while preserving custom schema metadata.
    let attrs = batch.get(ArrowPayloadType::LogAttrs).unwrap();
    let mut meta = HashMap::new();
    let _ = meta.insert(consts::metadata::SORT_COLUMNS.to_owned(), "key".to_owned());
    let _ = meta.insert("custom_meta".to_owned(), "keep_me".to_owned());
    let tagged_attrs = RecordBatch::try_new(
        Arc::new(Schema::new_with_metadata(
            attrs.schema().fields().clone(),
            meta,
        )),
        attrs.columns().to_vec(),
    )
    .unwrap();
    batch.set(ArrowPayloadType::LogAttrs, tagged_attrs).unwrap();

    let add_eng = compile_engine(&[tx4(
        "add_second",
        vec![],
        vec![],
        vec![add_attr("second", "v2", true)],
        vec![],
        vec![],
    )]);
    let partial_out = eval_ok(&add_eng, &batch);
    let out_meta = partial_out
        .get(ArrowPayloadType::LogAttrs)
        .unwrap()
        .schema()
        .metadata()
        .clone();
    assert!(!out_meta.contains_key(consts::metadata::SORT_COLUMNS));
    assert_eq!(
        out_meta.get("custom_meta").map(String::as_str),
        Some("keep_me")
    );
}

/// Scenario: Run a root-only matcher with flat `LogAttribute` transforms against an `encode_transport_optimized()` batch, and validate malformed `logs.id` / `LogAttrs` schemas.
/// Guarantees: `touches_log_attributes()` forces `decode_transport_optimized_ids()` so transformed attributes match plain OTLP output identically, and invalid `logs.id` / `LogAttrs` schemas return `PolicyError::Evaluation`.
#[test]
fn test_flat_attrs_transport_optimized_parity_and_schema_errors() {
    let logs_data = LogsData {
        resource_logs: vec![ResourceLogs {
            scope_logs: vec![ScopeLogs {
                log_records: (0..4)
                    .map(|i| {
                        LogRecord::build()
                            .severity_number(9)
                            .severity_text("INFO")
                            .body(AnyValue::new_string(format!("log-{i}")))
                            .attributes(vec![
                                KeyValue::new("old_k", AnyValue::new_string(format!("v{i}"))),
                                KeyValue::new("drop_k", AnyValue::new_string("bye")),
                            ])
                            .finish()
                    })
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        }],
    };
    let plain = encode_otlp_logs(&logs_data);
    let mut transport = plain.clone();
    transport.encode_transport_optimized().unwrap();
    assert_eq!(
        id_encoding(&transport).as_deref(),
        Some(consts::metadata::encodings::DELTA)
    );

    // Empty matcher (no attribute predicates), but ops mutate LogAttrs -> must decode transport IDs!
    let eng = compile_engine(&[tx4(
        "attr_ops_only",
        vec![],
        vec![rename_attr("old_k", "new_k", true)],
        vec![add_attr("added", "ok", true)],
        vec![remove_attr("drop_k")],
        vec![redact_attr("new_k", Some("v([0-9]+)"), Some("m$1"))],
    )]);
    let plain_summary = otlp_summary(&decode_otlp_logs(eval_ok(&eng, &plain)));
    let trans_summary = otlp_summary(&decode_otlp_logs(eval_ok(&eng, &transport)));
    assert_eq!(trans_summary, plain_summary);
    assert!(trans_summary.iter().all(|(_, _, _, _, attrs)| {
        attrs.iter().any(|(k, _)| k == "new_k")
            && attrs.iter().any(|(k, _)| k == "added")
            && attrs.iter().all(|(k, _)| k != "old_k" && k != "drop_k")
    }));

    // Malformed `logs.id` and `LogAttrs` schemas rejected cleanly.
    let bad_id_root = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            consts::ID,
            DataType::Int32,
            false,
        )])),
        vec![Arc::new(Int32Array::from(vec![0]))],
    )
    .unwrap();
    assert!(validate_attr_editor_for_test(&bad_id_root, None, true, false).is_err());

    let missing_key_attrs = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
        ])),
        vec![
            Arc::new(UInt16Array::from(vec![0u16])),
            Arc::new(UInt8Array::from(vec![AttributeValueType::Empty as u8])),
        ],
    )
    .unwrap();
    assert!(
        validate_attr_editor_for_test(&bad_id_root, Some(&missing_key_attrs), false, true).is_err()
    );

    let missing_pid_attrs = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
        ])),
        vec![
            Arc::new(StringArray::from(vec!["k"])),
            Arc::new(UInt8Array::from(vec![AttributeValueType::Empty as u8])),
        ],
    )
    .unwrap();
    assert!(
        validate_attr_editor_for_test(&bad_id_root, Some(&missing_pid_attrs), false, true).is_err()
    );
}
