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
    CompiledTransformPolicy, apply_spec_transforms_masked, validate_root_editors_for_test,
};
use crate::{EvaluationScratch, PolicyEngine, PolicyMatchCount};

use super::helpers::{
    build_custom_test_batch, compile_engine, decode_otlp_logs, encode_cbor, encode_otlp_logs,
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
/// Guarantees: Invalid ops, read-only fields, `LogAttribute`/`BodyField` targets, and `rename`/`remove` ops are rejected atomically at compile time while valid policies still execute; runtime guards treat read-only/non-finite ops as safe no-ops.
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
            "add_flat_attr",
            vec![],
            vec![LogAdd {
                target: LogTargetSelector::LogAttribute(AttributePath::single("env")),
                value: ScalarValue::String("prod".into()),
                upsert: true,
            }],
            vec![],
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
            "rename_attr",
            LogTransformPolicy {
                matches: vec![],
                rename: vec![LogRename {
                    from: LogAttributeSelector::LogAttribute(AttributePath::single("a")),
                    to: LogAttributeSelector::LogAttribute(AttributePath::single("b")),
                    upsert: false,
                }],
                add: vec![],
                remove: vec![],
                redact: vec![],
            },
        ),
        Policy::log_transform(
            "remove_attr",
            LogTransformPolicy {
                matches: vec![],
                rename: vec![],
                add: vec![],
                remove: vec![LogRemove {
                    target: LogAttributeSelector::LogAttribute(AttributePath::single("a")),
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
        "add_flat_attr",
        "add_nested_attr",
        "redact_body_field",
        "rename_attr",
        "remove_attr",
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

    // Unsupported root column types rejected cleanly by root editors, while String body and Int64 severity are accepted.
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
    assert!(validate_root_editors_for_test(&str_body, true, false, false).is_ok());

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
    assert!(validate_root_editors_for_test(&int64_sev_num, false, false, true).is_ok());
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
