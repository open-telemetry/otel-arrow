// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use arrow_array::types::{UInt8Type, UInt16Type};
use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, DictionaryArray, FixedSizeBinaryArray,
    Float64Array, Int32Array, Int64Array, RecordBatch, RecordBatchOptions, StringArray,
    StructArray, UInt8Array, UInt16Array,
};
use arrow_buffer::NullBuffer;
use arrow_schema::{DataType, Field, Schema};
use otel_arrow_dfe_pdata::otap::{Logs, Metrics, OtapArrowRecords};
use otel_arrow_dfe_pdata::otlp::attributes::AttributeValueType;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{
    AnyValue, InstrumentationScope, KeyValue, any_value,
};
use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::{
    LogRecord, LogsData, ResourceLogs, ScopeLogs,
};
use otel_arrow_dfe_pdata::proto::opentelemetry::resource::v1::Resource;
use otel_arrow_dfe_pdata::schema::{FieldExt, consts, get_field_metadata};

use crate::bitset::{BitsetBufferPool, DenseBitset};
use crate::compile::compile_policies;
use crate::field_eval::{
    DictCborEvalCache, MAX_DICT_CACHE_MATCH_BYTES, MAX_DICT_CACHE_MATCH_ENTRIES,
    MAX_DICT_CACHE_SPARSE_ENTRIES, evaluate_attr_table,
};
use crate::model::{
    Action, AttributePath, CustomPolicy, LogAdd, LogFieldSelector, LogMatcher, LogRecordField,
    LogTargetSelector, LogTransformPolicy, MetricFilterPolicy, NumericValue, Policy,
    PolicyDefinition, PolicyError, Predicate, SamplingConfig, SamplingMode, ScalarValue,
    ScopeField, SpanSamplingPolicy,
};
use crate::otap_ops::{CborReadError, LogsBatchView};
use crate::string_index::StringScanScratch;
use crate::{EvaluationScratch, PolicyEngine, PolicyMatchCount};

use super::helpers::{
    build_attr_batch, build_custom_test_batch, compile_engine, decode_otlp_logs, encode_cbor,
    encode_otlp_logs,
};

/// Scenario: Evaluate a drop policy (`severity_number < 9`) alongside a keep policy (`service.name == "payment"`) on mixed DEBUG/INFO log rows, plus full-drop, empty-batch, and non-Logs batch handling.
/// Guarantees: `ACTION_KEEP` overrides `ACTION_DROP`, `RowSelection` accessors match kept indices, `PolicyEngine::evaluate` returns accurate `kept_rows`/`dropped_rows` (`records == None` on full drop), empty batches pass through cleanly, and non-Logs batches return `PolicyError::Evaluation`.
#[test]
fn test_keep_overrides_drop_precedence_and_evaluate_outputs() {
    let batch = build_custom_test_batch(
        vec![Some("debug payment"), Some("debug cart"), Some("info cart")],
        vec![5, 5, 9],
        vec!["DEBUG", "DEBUG", "INFO"],
        vec![[1u8; 16]; 3],
        vec![[1u8; 8]; 3],
        vec![
            (0, "service.name", ScalarValue::String("payment".into())),
            (1, "service.name", ScalarValue::String("cart".into())),
            (2, "service.name", ScalarValue::String("cart".into())),
        ],
        vec![],
    );

    let policies = vec![
        Policy::log_filter(
            "drop_low_severity",
            vec![LogMatcher {
                field: LogFieldSelector::RecordField(LogRecordField::SeverityNumber),
                predicate: Predicate::Lt(NumericValue::Int(9)),
                negate: false,
            }],
            Action::Drop,
        ),
        Policy::log_filter(
            "keep_payment_service",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::single("service.name")),
                predicate: Predicate::Equals(ScalarValue::String("payment".into())),
                negate: false,
            }],
            Action::Keep,
        ),
    ];

    let engine = compile_engine(&policies);
    let mut scratch = EvaluationScratch::new();
    let kept = engine.evaluate_filter(&batch, &mut scratch, None).unwrap();
    assert_eq!(kept.len(), 2);
    assert!(!kept.is_empty());
    assert!(kept.contains(0));
    assert!(!kept.contains(1));
    assert!(kept.contains(2));
    assert_eq!(kept.iter().collect::<Vec<_>>(), vec![0, 2]);
    assert_eq!(kept.into_bitmap(), DenseBitset::from_indices([0, 2]));

    let out = engine.evaluate(&batch, &mut scratch, None).unwrap();
    assert_eq!(out.kept_rows, 2);
    assert_eq!(out.dropped_rows, 1);
    let filtered = out.records.expect("partial filter keeps records");
    assert_eq!(filtered.get(ArrowPayloadType::Logs).unwrap().num_rows(), 2);

    // Full drop returns `records == None`.
    let drop_all = compile_engine(&[Policy::log_filter(
        "drop_all",
        vec![LogMatcher {
            field: LogFieldSelector::RecordField(LogRecordField::SeverityNumber),
            predicate: Predicate::Gt(NumericValue::Int(0)),
            negate: false,
        }],
        Action::Drop,
    )]);
    let dropped_out = drop_all.evaluate(&batch, &mut scratch, None).unwrap();
    assert!(dropped_out.records.is_none());
    assert_eq!(dropped_out.kept_rows, 0);
    assert_eq!(dropped_out.dropped_rows, 3);

    // Empty Logs batch passes through with 0 kept / 0 dropped.
    let empty_logs = OtapArrowRecords::Logs(Logs::default());
    let empty_sel = engine
        .evaluate_filter(&empty_logs, &mut scratch, None)
        .unwrap();
    assert!(empty_sel.is_empty());
    let empty_out = engine.evaluate(&empty_logs, &mut scratch, None).unwrap();
    assert!(empty_out.records.is_some());
    assert_eq!(empty_out.kept_rows, 0);
    assert_eq!(empty_out.dropped_rows, 0);

    // Non-Logs batch is rejected cleanly.
    let metrics = OtapArrowRecords::Metrics(Metrics::default());
    assert!(matches!(
        engine.evaluate_filter(&metrics, &mut scratch, None),
        Err(PolicyError::Evaluation(_))
    ));
    assert!(matches!(
        engine.evaluate(&metrics, &mut scratch, None),
        Err(PolicyError::Evaluation(_))
    ));
}

/// Scenario: Compile a mixed batch of valid, disabled, malformed, duplicate-ID, and unsupported policies (including `LogTransform`, `MetricFilter`, `SpanSampling`, and `CustomPolicy`), plus canonical duplicate predicates.
/// Guarantees: Invalid/unsupported policies and both copies of duplicate IDs are rejected and kept inert while valid policies compile and execute; disabled policies are skipped silently; wildcard-free `Glob` deduplicates with `Equals(String)` and `-0.0` deduplicates with `+0.0`.
#[test]
fn test_compile_validation_error_isolation_and_dedup() {
    let valid_drop = Policy::log_filter(
        "valid_drop",
        vec![LogMatcher {
            field: LogFieldSelector::RecordField(LogRecordField::SeverityText),
            predicate: Predicate::Equals(ScalarValue::String("DEBUG".into())),
            negate: false,
        }],
        Action::Drop,
    );
    let mut disabled_invalid = Policy::log_filter("", vec![], Action::Unspecified);
    disabled_invalid.enabled = false;
    let mut disabled_tx = Policy::log_transform(
        "disabled_tx",
        LogTransformPolicy {
            matches: vec![],
            rename: vec![],
            add: vec![],
            remove: vec![],
            redact: vec![],
        },
    );
    disabled_tx.enabled = false;

    let policies = vec![
        valid_drop.clone(),
        disabled_invalid,
        disabled_tx,
        Policy::log_filter("", vec![], Action::Unspecified),
        Policy::log_filter(
            "dup_id",
            vec![LogMatcher {
                field: LogFieldSelector::RecordField(LogRecordField::SeverityText),
                predicate: Predicate::Equals(ScalarValue::String("INFO".into())),
                negate: false,
            }],
            Action::Drop,
        ),
        Policy::log_filter(
            "dup_id",
            vec![LogMatcher {
                field: LogFieldSelector::RecordField(LogRecordField::SeverityText),
                predicate: Predicate::Equals(ScalarValue::String("WARN".into())),
                negate: false,
            }],
            Action::Drop,
        ),
        Policy::log_filter(
            "bad_matchers",
            vec![
                LogMatcher {
                    field: LogFieldSelector::RecordField(LogRecordField::Unspecified),
                    predicate: Predicate::Exists,
                    negate: false,
                },
                LogMatcher {
                    field: LogFieldSelector::ScopeField(ScopeField::Unspecified),
                    predicate: Predicate::Exists,
                    negate: false,
                },
                LogMatcher {
                    field: LogFieldSelector::LogAttribute(AttributePath { path: vec![] }),
                    predicate: Predicate::Equals(ScalarValue::Double(f64::NAN)),
                    negate: false,
                },
                LogMatcher {
                    field: LogFieldSelector::ResourceAttribute(AttributePath::nested(["a", ""])),
                    predicate: Predicate::Gt(NumericValue::Double(f64::INFINITY)),
                    negate: false,
                },
                LogMatcher {
                    field: LogFieldSelector::ScopeAttribute(AttributePath { path: vec![] }),
                    predicate: Predicate::Contains(ScalarValue::Double(f64::NEG_INFINITY)),
                    negate: false,
                },
                LogMatcher {
                    field: LogFieldSelector::BodyField(AttributePath::nested([""])),
                    predicate: Predicate::Regex("(?=lookahead)".into()),
                    negate: false,
                },
            ],
            Action::Drop,
        ),
        Policy::log_transform(
            "tx_unsupported",
            LogTransformPolicy {
                matches: vec![],
                rename: vec![],
                add: vec![LogAdd {
                    target: LogTargetSelector::LogAttribute(AttributePath::single("k")),
                    value: ScalarValue::String("v".into()),
                    upsert: true,
                }],
                remove: vec![],
                redact: vec![],
            },
        ),
        Policy {
            id: "metric_unsupported".into(),
            name: "metric_unsupported".into(),
            description: String::new(),
            enabled: true,
            labels: vec![],
            definition: PolicyDefinition::MetricFilter(MetricFilterPolicy {
                action: Action::Drop,
            }),
        },
        Policy {
            id: "span_unsupported".into(),
            name: "span_unsupported".into(),
            description: String::new(),
            enabled: true,
            labels: vec![],
            definition: PolicyDefinition::SpanSampling(SpanSamplingPolicy {
                sampling: Some(SamplingConfig {
                    percentage: Some(10.0),
                    mode: Some(SamplingMode::Equalizing),
                    sampling_precision: Some(4),
                }),
            }),
        },
        Policy {
            id: "custom_unsupported".into(),
            name: "custom_unsupported".into(),
            description: String::new(),
            enabled: true,
            labels: vec![],
            definition: PolicyDefinition::CustomPolicy(CustomPolicy {
                type_url: "type.googleapis.com/example.Custom".into(),
                value: vec![1, 2, 3],
            }),
        },
    ];

    let out = PolicyEngine::compile(&policies).unwrap();
    assert_eq!(out.engine.policy_ids(), &["valid_drop"]);

    let error_ids: Vec<&str> = out.errors.iter().map(|e| e.policy_id.as_str()).collect();
    assert!(error_ids.contains(&""));
    assert_eq!(error_ids.iter().filter(|&&id| id == "dup_id").count(), 2);
    assert!(error_ids.contains(&"bad_matchers"));
    assert!(error_ids.contains(&"tx_unsupported"));
    assert!(error_ids.contains(&"metric_unsupported"));
    assert!(error_ids.contains(&"span_unsupported"));
    assert!(error_ids.contains(&"custom_unsupported"));
    assert!(!error_ids.contains(&"disabled_tx"));

    // Verify `valid_drop` still executes normally while rejected policies are inert.
    let batch = build_custom_test_batch(
        vec![Some("a"), Some("b"), Some("c")],
        vec![5, 9, 13],
        vec!["DEBUG", "INFO", "WARN"],
        vec![[0u8; 16]; 3],
        vec![[0u8; 8]; 3],
        vec![],
        vec![],
    );
    let kept = out
        .engine
        .evaluate_filter(&batch, &mut EvaluationScratch::new(), None)
        .unwrap()
        .into_bitmap();
    assert_eq!(kept, DenseBitset::from_indices([1, 2]));

    // Canonical predicate dedup: wildcard-free Glob == Equals(String), and -0.0 == +0.0.
    let dedup_engine = compile_engine(&[
        Policy::log_filter(
            "d1",
            vec![
                LogMatcher {
                    field: LogFieldSelector::RecordField(LogRecordField::Body),
                    predicate: Predicate::Equals(ScalarValue::String("exact".into())),
                    negate: false,
                },
                LogMatcher {
                    field: LogFieldSelector::LogAttribute(AttributePath::single("ratio")),
                    predicate: Predicate::Equals(ScalarValue::Double(-0.0)),
                    negate: false,
                },
            ],
            Action::Drop,
        ),
        Policy::log_filter(
            "d2",
            vec![
                LogMatcher {
                    field: LogFieldSelector::RecordField(LogRecordField::Body),
                    predicate: Predicate::Glob("exact".into()),
                    negate: true,
                },
                LogMatcher {
                    field: LogFieldSelector::LogAttribute(AttributePath::single("ratio")),
                    predicate: Predicate::Equals(ScalarValue::Double(0.0)),
                    negate: false,
                },
            ],
            Action::Drop,
        ),
        Policy::log_filter(
            "k1",
            vec![LogMatcher {
                field: LogFieldSelector::RecordField(LogRecordField::Body),
                predicate: Predicate::Equals(ScalarValue::String("exact".into())),
                negate: false,
            }],
            Action::Keep,
        ),
    ]);
    assert_eq!(dedup_engine.num_drop_predicates(), 2);
    assert_eq!(dedup_engine.num_keep_predicates(), 1);
    assert_eq!(dedup_engine.num_filter_predicates(), 3);
}

/// Scenario: Evaluate all 9 predicates across `Body` (`StructArray` `AnyValue` covering `Str`, `Int`, `Double`, `Bool`, `Bytes`, `Map`, `Slice`, `default_values_optional`, and null struct/bool), `BodyField`, `SeverityText`, `SeverityNumber`, `EventName`, `ScopeField`, `TraceId`, `SpanId`, and `LogAttrs` (including `""` absence rules, null structs, `2^53+1` precision, all-zero/missing IDs, and streaming CBOR array `Contains`).
/// Guarantees: Every selector and predicate adheres to `policy.md` semantics including RE2 `$` anchoring, cross-row isolation, `""` handling on `Body` vs. scalar string fields, raw-byte and hex `TraceId`/`SpanId` matching, and zero-allocation CBOR array element membership.
#[test]
fn test_all_predicates_and_root_selectors() {
    let mut trace_a = [0u8; 16];
    trace_a[0] = 0xab;
    trace_a[15] = 0xcd;
    let mut span_a = [0u8; 8];
    span_a[0] = 0x12;
    span_a[7] = 0xef;

    let body_map_0 = encode_cbor(&ciborium::Value::Map(vec![(
        ciborium::Value::Text("req".into()),
        ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("method".into()),
                ciborium::Value::Text("POST".into()),
            ),
            (
                ciborium::Value::Text("tags".into()),
                ciborium::Value::Array(vec![
                    ciborium::Value::Null,
                    ciborium::Value::Array(vec![ciborium::Value::Integer(1.into())]),
                    ciborium::Value::Text("pci".into()),
                    ciborium::Value::Integer(42.into()),
                ]),
            ),
            (
                ciborium::Value::Text("nullable".into()),
                ciborium::Value::Null,
            ),
            (
                ciborium::Value::Text("raw".into()),
                ciborium::Value::Bytes(vec![0x01, 0x02, 0x03, 0x04]),
            ),
        ]),
    )]));
    let body_slice_3 = encode_cbor(&ciborium::Value::Array(vec![
        ciborium::Value::Text("alpha".into()),
        ciborium::Value::Integer(7.into()),
    ]));

    // 11 rows covering Map, empty Str, non-empty Str, Slice, Bytes, null body struct,
    // Int (explicit + default_values_optional null->0), Double, and Bool (true + null absent).
    let n_rows = 11usize;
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
                AttributeValueType::Map as u8,    // row 0: Map CBOR
                AttributeValueType::Str as u8, // row 1: "" (absent for Exists, matches Equals(""))
                AttributeValueType::Str as u8, // row 2: "ERROR\n"
                AttributeValueType::Slice as u8, // row 3: Slice CBOR ["alpha", 7]
                AttributeValueType::Bytes as u8, // row 4: Bytes [0xde, 0xad, 0xbe, 0xef]
                AttributeValueType::Str as u8, // row 5: parent struct NULL
                AttributeValueType::Int as u8, // row 6: Int(42)
                AttributeValueType::Int as u8, // row 7: Int(None -> 0 via default_values_optional)
                AttributeValueType::Double as u8, // row 8: Double(3.5)
                AttributeValueType::Bool as u8, // row 9: Bool(true)
                AttributeValueType::Bool as u8, // row 10: Bool(None -> absent)
            ])),
            Arc::new(StringArray::from(vec![
                None,
                Some(""),
                Some("ERROR\n"),
                None,
                None,
                Some("hidden_by_null_struct"),
                None,
                None,
                None,
                None,
                None,
            ])),
            Arc::new(Int64Array::from(vec![
                None,
                None,
                None,
                None,
                None,
                None,
                Some(42),
                None,
                None,
                None,
                None,
            ])),
            Arc::new(Float64Array::from(vec![
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(3.5),
                None,
                None,
            ])),
            Arc::new(BooleanArray::from(vec![
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(true),
                None,
            ])),
            Arc::new(BinaryArray::from_opt_vec(vec![
                None,
                None,
                None,
                None,
                Some(b"\xde\xad\xbe\xef".as_slice()),
                None,
                None,
                None,
                None,
                None,
                None,
            ])),
            Arc::new(BinaryArray::from_opt_vec(vec![
                Some(body_map_0.as_slice()),
                None,
                None,
                Some(body_slice_3.as_slice()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            ])),
        ],
        Some(NullBuffer::from(vec![
            true, true, true, true, true, false, true, true, true, true, true,
        ])),
    );

    let scope_struct = StructArray::new(
        vec![
            Arc::new(Field::new(consts::ID, DataType::UInt16, false).with_plain_encoding()),
            Arc::new(Field::new(consts::NAME, DataType::Utf8, true)),
            Arc::new(Field::new(consts::VERSION, DataType::Utf8, true)),
        ]
        .into(),
        vec![
            Arc::new(UInt16Array::from(vec![0u16; n_rows])),
            Arc::new(StringArray::from(vec![
                Some("svc.auth"),
                Some(""),
                Some("svc.pay"),
                Some("svc.pay"),
                Some("svc.pay"),
                Some("masked_scope"),
                Some("other"),
                Some("other"),
                Some("other"),
                Some("other"),
                Some("other"),
            ])),
            Arc::new(StringArray::from(vec![
                Some("1.0"),
                Some(""),
                Some("2.0"),
                Some("2.0"),
                Some("2.0"),
                Some("9.9"),
                Some("2.0"),
                Some("2.0"),
                Some("2.0"),
                Some("2.0"),
                Some("2.0"),
            ])),
        ],
        Some(NullBuffer::from(vec![
            true, true, true, true, true, false, true, true, true, true, true,
        ])),
    );

    let root_schema = Arc::new(Schema::new(vec![
        Field::new(consts::ID, DataType::UInt16, false).with_plain_encoding(),
        Field::new(consts::BODY, body_struct.data_type().clone(), true),
        Field::new(consts::SEVERITY_NUMBER, DataType::Int32, true),
        Field::new(consts::SEVERITY_TEXT, DataType::Utf8, true),
        Field::new(consts::EVENT_NAME, DataType::Utf8, true),
        Field::new(consts::TRACE_ID, DataType::FixedSizeBinary(16), true),
        Field::new(consts::SPAN_ID, DataType::FixedSizeBinary(8), true),
        Field::new(consts::SCHEMA_URL, DataType::Utf8, true),
        Field::new(consts::SCOPE, scope_struct.data_type().clone(), true),
    ]));
    let root_rb = RecordBatch::try_new(
        root_schema,
        vec![
            Arc::new(UInt16Array::from((0..n_rows as u16).collect::<Vec<_>>())),
            Arc::new(body_struct),
            Arc::new(Int32Array::from(vec![0, 5, 17, 17, 21, 9, 9, 9, 9, 9, 9])),
            Arc::new(StringArray::from(vec![
                "", "DEBUG", "ERROR", "ERROR", "FATAL", "INFO", "INFO", "INFO", "INFO", "INFO",
                "INFO",
            ])),
            Arc::new(StringArray::from(vec![
                "", "ev.1", "ev.2", "ev.3", "ev.4", "ev.5", "ev.6", "ev.7", "ev.8", "ev.9", "ev.10",
            ])),
            Arc::new(
                FixedSizeBinaryArray::try_from_iter(
                    [
                        trace_a, [0u8; 16], [0u8; 16], trace_a, [0u8; 16], [0u8; 16], [0u8; 16],
                        [0u8; 16], [0u8; 16], [0u8; 16], [0u8; 16],
                    ]
                    .iter()
                    .map(|b| b.as_slice()),
                )
                .unwrap(),
            ),
            Arc::new(
                FixedSizeBinaryArray::try_from_iter(
                    [
                        span_a, [0u8; 8], [0u8; 8], [0u8; 8], span_a, [0u8; 8], [0u8; 8], [0u8; 8],
                        [0u8; 8], [0u8; 8], [0u8; 8],
                    ]
                    .iter()
                    .map(|b| b.as_slice()),
                )
                .unwrap(),
            ),
            Arc::new(StringArray::from(vec![
                "",
                "https://otel.io/1",
                "https://otel.io/2",
                "https://otel.io/2",
                "https://otel.io/2",
                "https://otel.io/2",
                "https://otel.io/2",
                "https://otel.io/2",
                "https://otel.io/2",
                "https://otel.io/2",
                "https://otel.io/2",
            ])),
            Arc::new(scope_struct),
        ],
    )
    .unwrap();

    let attr_rb = build_attr_batch(
        vec![
            (0, "big_int", ScalarValue::Int(9_007_199_254_740_993)), // 2^53 + 1
            (1, "big_int", ScalarValue::Int(9_007_199_254_740_992)), // 2^53
        ],
        vec![],
    );
    let mut batch = OtapArrowRecords::Logs(Logs::default());
    batch.set(ArrowPayloadType::Logs, root_rb).unwrap();
    batch.set(ArrowPayloadType::LogAttrs, attr_rb).unwrap();

    let eval_single = |field: LogFieldSelector, predicate: Predicate| -> Vec<u32> {
        let eng = compile_engine(&[Policy::log_filter(
            "drop_match",
            vec![LogMatcher {
                field,
                predicate,
                negate: false,
            }],
            Action::Drop,
        )]);
        let kept = eng
            .evaluate_filter(&batch, &mut EvaluationScratch::new(), None)
            .unwrap();
        (0..n_rows as u32).filter(|r| !kept.contains(*r)).collect()
    };

    // Body Exists: Map(0), Str("ERROR\n")(2), Slice(3), Bytes(4), Int(6,7), Double(8), Bool(9) exist;
    // ""(1), null struct(5), and null Bool(10) do not.
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::Body),
            Predicate::Exists
        ),
        vec![0, 2, 3, 4, 6, 7, 8, 9]
    );
    // Body Int (including default_values_optional null->0), Double, and Bool (null absent).
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::Body),
            Predicate::Equals(ScalarValue::Int(0))
        ),
        vec![7]
    );
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::Body),
            Predicate::Gt(NumericValue::Int(10))
        ),
        vec![6]
    );
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::Body),
            Predicate::Gte(NumericValue::Double(3.5))
        ),
        vec![6, 8]
    );
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::Body),
            Predicate::Equals(ScalarValue::Bool(true))
        ),
        vec![9]
    );
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::Body),
            Predicate::Equals(ScalarValue::Bool(false))
        ),
        Vec::<u32>::new()
    );
    // Body Equals("") matches row 1 even though Exists is false.
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::Body),
            Predicate::Equals(ScalarValue::String(String::new()))
        ),
        vec![1]
    );
    // RE2 `$` must NOT match `"ERROR\n"` on row 2.
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::Body),
            Predicate::Regex("^ERROR$".into())
        ),
        Vec::<u32>::new()
    );
    // Body Bytes subsequence Contains (row 4) and Slice array Contains (row 3).
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::Body),
            Predicate::Contains(ScalarValue::Bytes(vec![0xad, 0xbe]))
        ),
        vec![4]
    );
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::Body),
            Predicate::Contains(ScalarValue::Int(7))
        ),
        vec![3]
    );
    // BodyField nested map: string equals, array element contains (streaming), PresentEmpty Exists, Bytes contains.
    assert_eq!(
        eval_single(
            LogFieldSelector::BodyField(AttributePath::nested(["req", "method"])),
            Predicate::Equals(ScalarValue::String("POST".into()))
        ),
        vec![0]
    );
    assert_eq!(
        eval_single(
            LogFieldSelector::BodyField(AttributePath::nested(["req", "tags"])),
            Predicate::Contains(ScalarValue::String("pci".into()))
        ),
        vec![0]
    );
    assert_eq!(
        eval_single(
            LogFieldSelector::BodyField(AttributePath::nested(["req", "nullable"])),
            Predicate::Exists
        ),
        vec![0]
    );
    assert_eq!(
        eval_single(
            LogFieldSelector::BodyField(AttributePath::nested(["req", "raw"])),
            Predicate::Contains(ScalarValue::Bytes(vec![0x02, 0x03]))
        ),
        vec![0]
    );
    // SeverityNumber 0 is absent (row 0 excluded from Exists and Lte(5)).
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::SeverityNumber),
            Predicate::Lte(NumericValue::Int(5))
        ),
        vec![1]
    );
    // Empty SeverityText/EventName/ScopeField treated as absent for BOTH Exists and Equals("").
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::SeverityText),
            Predicate::Equals(ScalarValue::String(String::new()))
        ),
        Vec::<u32>::new()
    );
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::EventName),
            Predicate::Exists
        ),
        vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
    );
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::EventName),
            Predicate::Equals(ScalarValue::String(String::new()))
        ),
        Vec::<u32>::new()
    );
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::EventName),
            Predicate::Equals(ScalarValue::String("ev.2".into()))
        ),
        vec![2]
    );
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::EventName),
            Predicate::Glob("ev.1*".into())
        ),
        vec![1, 10]
    );
    assert_eq!(
        eval_single(
            LogFieldSelector::ScopeField(ScopeField::Name),
            Predicate::Glob("svc.*".into())
        ),
        vec![0, 2, 3, 4]
    );
    assert_eq!(
        eval_single(
            LogFieldSelector::ScopeField(ScopeField::Version),
            Predicate::Equals(ScalarValue::String("9.9".into()))
        ),
        Vec::<u32>::new() // masked by null scope struct on row 5
    );
    assert_eq!(
        eval_single(
            LogFieldSelector::ScopeField(ScopeField::SchemaUrl),
            Predicate::Exists
        ),
        vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
    );
    // TraceId & SpanId: raw exact match, hex regex, and empty_id_preds matching absent/all-zero rows.
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::TraceId),
            Predicate::Equals(ScalarValue::String(hex::encode(trace_a)))
        ),
        vec![0, 3]
    );
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::TraceId),
            Predicate::Equals(ScalarValue::String(String::new()))
        ),
        vec![1, 2, 4, 5, 6, 7, 8, 9, 10]
    );
    assert_eq!(
        eval_single(
            LogFieldSelector::RecordField(LogRecordField::SpanId),
            Predicate::Regex("^12.*ef$".into())
        ),
        vec![0, 4]
    );
    // 64-bit integer precision above 2^53.
    assert_eq!(
        eval_single(
            LogFieldSelector::LogAttribute(AttributePath::single("big_int")),
            Predicate::Gt(NumericValue::Double(9_007_199_254_740_992.0))
        ),
        vec![0]
    );

    // Missing `body` and `trace_id` columns: absent `body` evaluates `Exists` to false; absent
    // `trace_id` matches `empty_id_preds` (`Regex("^$")`).
    let minimal_rb = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt16, false).with_plain_encoding(),
        ])),
        vec![Arc::new(UInt16Array::from(vec![0u16, 1, 2]))],
    )
    .unwrap();
    let mut minimal_batch = OtapArrowRecords::Logs(Logs::default());
    minimal_batch
        .set(ArrowPayloadType::Logs, minimal_rb)
        .unwrap();

    let missing_body_exists = compile_engine(&[Policy::log_filter(
        "drop_body_exists",
        vec![LogMatcher {
            field: LogFieldSelector::RecordField(LogRecordField::Body),
            predicate: Predicate::Exists,
            negate: false,
        }],
        Action::Drop,
    )]);
    assert_eq!(
        missing_body_exists
            .evaluate_filter(&minimal_batch, &mut EvaluationScratch::new(), None)
            .unwrap()
            .into_bitmap(),
        DenseBitset::from_indices([0, 1, 2])
    );

    let missing_trace_empty = compile_engine(&[Policy::log_filter(
        "drop_missing_trace",
        vec![LogMatcher {
            field: LogFieldSelector::RecordField(LogRecordField::TraceId),
            predicate: Predicate::Regex("^$".into()),
            negate: false,
        }],
        Action::Drop,
    )]);
    assert!(
        missing_trace_empty
            .evaluate_filter(&minimal_batch, &mut EvaluationScratch::new(), None)
            .unwrap()
            .is_empty()
    );
}

/// Scenario: Evaluate dictionary-encoded (`UInt8`, `UInt16`, sliced `offset > 0`, null dict entries, and `> 1024` sparse dicts) root string and attribute columns, plus low-selectivity (`>= 64` rows, `> 20%` key hit) vs. high-selectivity columnar attribute evaluation.
/// Guarantees: Dictionary memoization, sliced-dictionary handling, and the 20% columnar selectivity gate all produce exact matches across `Str`, `Int`, `Double`, `Bool`, `Bytes`, `Slice`, and nested `Map` attributes.
#[test]
fn test_dictionary_memoization_and_attribute_selectivity_paths() {
    // 1. Sliced UInt16 dictionary with >1024 values (triggers sparse cache) and null dict entry.
    let mut dict_vals: Vec<Option<String>> = (0..1100).map(|i| Some(format!("val-{i}"))).collect();
    dict_vals[5] = None;
    let dict_vals_arr = Arc::new(StringArray::from(dict_vals));
    let keys = UInt16Array::from(vec![Some(0), Some(10), Some(5), Some(1050), None]);
    let full_dict = DictionaryArray::<UInt16Type>::new(keys, dict_vals_arr);
    // Slice to offset=1, len=4 -> logical rows: val-10 (0), null-dict-val (1), val-1050 (2), null-key (3).
    let sliced_dict: ArrayRef = Arc::new(full_dict.slice(1, 4));

    let root_rb = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::SEVERITY_TEXT, sliced_dict.data_type().clone(), true),
        ])),
        vec![
            Arc::new(UInt16Array::from(vec![0u16, 1, 2, 3])),
            sliced_dict,
        ],
    )
    .unwrap();
    let mut dict_batch = OtapArrowRecords::Logs(Logs::default());
    dict_batch.set(ArrowPayloadType::Logs, root_rb).unwrap();

    let dict_eng = compile_engine(&[Policy::log_filter(
        "drop_matching_dict",
        vec![LogMatcher {
            field: LogFieldSelector::RecordField(LogRecordField::SeverityText),
            predicate: Predicate::Regex("^val-(10|1050)$".into()),
            negate: false,
        }],
        Action::Drop,
    )]);
    assert_eq!(
        dict_eng
            .evaluate_filter(&dict_batch, &mut EvaluationScratch::new(), None)
            .unwrap()
            .into_bitmap(),
        DenseBitset::from_indices([1, 3])
    );

    // 2. Low-selectivity attribute table (>= 64 rows, > 20% matching key) exercising columnar
    //    SIMD paths across Str (dict), Int, Double, Bool, Bytes (eq + contains), Slice (dict ser),
    //    and nested Map (dict ser).
    let n = 80usize;
    let root_n = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt16, false).with_plain_encoding(),
        ])),
        vec![Arc::new(UInt16Array::from(
            (0..n as u16).collect::<Vec<_>>(),
        ))],
    )
    .unwrap();

    let slice_a = encode_cbor(&ciborium::Value::Array(vec![ciborium::Value::Text(
        "hit".into(),
    )]));
    let slice_b = encode_cbor(&ciborium::Value::Array(vec![ciborium::Value::Text(
        "miss".into(),
    )]));
    let map_a = encode_cbor(&ciborium::Value::Map(vec![(
        ciborium::Value::Text("k".into()),
        ciborium::Value::Text("yes".into()),
    )]));
    let map_b = encode_cbor(&ciborium::Value::Map(vec![(
        ciborium::Value::Text("k".into()),
        ciborium::Value::Text("no".into()),
    )]));

    let key_dict_vals = Arc::new(StringArray::from(vec!["k_attr", "other"]));
    let key_dict_keys = UInt8Array::from(
        (0..n)
            .map(|i| if i < 64 { 0u8 } else { 1u8 })
            .collect::<Vec<_>>(),
    );
    let key_col: ArrayRef = Arc::new(DictionaryArray::<UInt8Type>::new(
        key_dict_keys,
        key_dict_vals,
    ));

    let str_dict_vals = Arc::new(StringArray::from(vec!["prod", "dev"]));
    let mut str_dict_keys: Vec<Option<u16>> = Vec::with_capacity(n);
    let mut types = Vec::with_capacity(n);
    let mut ints = Vec::with_capacity(n);
    let mut doubles = Vec::with_capacity(n);
    let mut bools = Vec::with_capacity(n);
    let mut bytes_vec: Vec<Option<&[u8]>> = Vec::with_capacity(n);
    let mut ser_keys: Vec<Option<u16>> = Vec::with_capacity(n);

    for i in 0..n {
        match i {
            0..=9 => {
                types.push(AttributeValueType::Str as u8);
                str_dict_keys.push(Some(if i % 2 == 0 { 0u16 } else { 1u16 }));
                ints.push(None);
                doubles.push(None);
                bools.push(None);
                bytes_vec.push(None);
                ser_keys.push(None);
            }
            10..=19 => {
                types.push(AttributeValueType::Int as u8);
                str_dict_keys.push(None);
                ints.push(Some(i as i64));
                doubles.push(None);
                bools.push(None);
                bytes_vec.push(None);
                ser_keys.push(None);
            }
            20..=29 => {
                types.push(AttributeValueType::Double as u8);
                str_dict_keys.push(None);
                ints.push(None);
                doubles.push(Some(i as f64 + 0.5));
                bools.push(None);
                bytes_vec.push(None);
                ser_keys.push(None);
            }
            30..=39 => {
                types.push(AttributeValueType::Bool as u8);
                str_dict_keys.push(None);
                ints.push(None);
                doubles.push(None);
                bools.push(Some(i == 35));
                bytes_vec.push(None);
                ser_keys.push(None);
            }
            40..=49 => {
                types.push(AttributeValueType::Bytes as u8);
                str_dict_keys.push(None);
                ints.push(None);
                doubles.push(None);
                bools.push(None);
                bytes_vec.push(Some(if i == 42 { b"abXYZcd" } else { b"none" }));
                ser_keys.push(None);
            }
            50..=56 => {
                types.push(AttributeValueType::Slice as u8);
                str_dict_keys.push(None);
                ints.push(None);
                doubles.push(None);
                bools.push(None);
                bytes_vec.push(None);
                ser_keys.push(Some(if i == 52 {
                    0
                } else if i == 55 || i == 56 {
                    4
                } else {
                    1
                }));
            }
            _ => {
                types.push(AttributeValueType::Map as u8);
                str_dict_keys.push(None);
                ints.push(None);
                doubles.push(None);
                bools.push(None);
                bytes_vec.push(None);
                ser_keys.push(Some(if i == 60 {
                    2
                } else if i == 62 || i == 63 {
                    4
                } else {
                    3
                }));
            }
        }
    }

    let str_col: ArrayRef = Arc::new(DictionaryArray::<UInt16Type>::new(
        UInt16Array::from(str_dict_keys),
        str_dict_vals,
    ));
    let corrupt_ser = [0x82u8, 0x63, b'h', b'i', b't', 0x65, b'a'];
    let ser_dict_vals = Arc::new(BinaryArray::from(vec![
        slice_a.as_slice(),
        slice_b.as_slice(),
        map_a.as_slice(),
        map_b.as_slice(),
        corrupt_ser.as_slice(),
    ]));
    let ser_col: ArrayRef = Arc::new(DictionaryArray::<UInt16Type>::new(
        UInt16Array::from(ser_keys),
        ser_dict_vals,
    ));

    let attr_rb = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::ATTRIBUTE_KEY, key_col.data_type().clone(), false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_STR, str_col.data_type().clone(), true),
            Field::new(consts::ATTRIBUTE_INT, DataType::Int64, true),
            Field::new(consts::ATTRIBUTE_DOUBLE, DataType::Float64, true),
            Field::new(consts::ATTRIBUTE_BOOL, DataType::Boolean, true),
            Field::new(consts::ATTRIBUTE_BYTES, DataType::Binary, true),
            Field::new(consts::ATTRIBUTE_SER, ser_col.data_type().clone(), true),
        ])),
        vec![
            Arc::new(UInt16Array::from((0..n as u16).collect::<Vec<_>>())),
            key_col,
            Arc::new(UInt8Array::from(types)),
            str_col,
            Arc::new(Int64Array::from(ints)),
            Arc::new(Float64Array::from(doubles)),
            Arc::new(BooleanArray::from(bools)),
            Arc::new(BinaryArray::from_opt_vec(bytes_vec)),
            ser_col,
        ],
    )
    .unwrap();

    let mut col_batch = OtapArrowRecords::Logs(Logs::default());
    col_batch.set(ArrowPayloadType::Logs, root_n).unwrap();
    col_batch.set(ArrowPayloadType::LogAttrs, attr_rb).unwrap();

    let policies = vec![
        Policy::log_filter(
            "drop_str_prod",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::single("k_attr")),
                predicate: Predicate::Regex("^pr.*".into()),
                negate: false,
            }],
            Action::Drop,
        ),
        Policy::log_filter(
            "drop_int_18",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::single("k_attr")),
                predicate: Predicate::Gte(NumericValue::Int(18)),
                negate: false,
            }],
            Action::Drop,
        ),
        Policy::log_filter(
            "drop_bool_true",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::single("k_attr")),
                predicate: Predicate::Equals(ScalarValue::Bool(true)),
                negate: false,
            }],
            Action::Drop,
        ),
        Policy::log_filter(
            "drop_bytes_xyz",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::single("k_attr")),
                predicate: Predicate::Contains(ScalarValue::Bytes(b"XYZ".to_vec())),
                negate: false,
            }],
            Action::Drop,
        ),
        Policy::log_filter(
            "drop_slice_hit",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::single("k_attr")),
                predicate: Predicate::Contains(ScalarValue::String("hit".into())),
                negate: false,
            }],
            Action::Drop,
        ),
        Policy::log_filter(
            "drop_nested_yes",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::nested(["k_attr", "k"])),
                predicate: Predicate::Equals(ScalarValue::String("yes".into())),
                negate: false,
            }],
            Action::Drop,
        ),
    ];
    let eng = compile_engine(&policies);
    let kept = eng
        .evaluate_filter(&col_batch, &mut EvaluationScratch::new(), None)
        .unwrap();
    let dropped: Vec<u32> = (0..n as u32).filter(|r| !kept.contains(*r)).collect();
    // Dropped: Str even 0,2,4,6,8; Int 18,19; Double 20..=29 (>= 18); Bool 35; Bytes 42; Slice 52; Map 60.
    // Corrupt CBOR rows 55 (Slice) and 62 (Map) MUST NOT match `Contains("hit")` / `k == "yes"`.
    let mut expected_dropped = vec![0, 2, 4, 6, 8, 18, 19];
    expected_dropped.extend(20..=29);
    expected_dropped.extend([35, 42, 52, 60]);
    assert_eq!(dropped, expected_dropped);

    // Low-selectivity negated CBOR checks must fail open on BOTH rows sharing corrupt dict entry 4
    // (exercising `DictCborEvalCache`'s cached `ERROR_DICT_SLOT` fast path on rows 56 and 63).
    let neg_slice = compile_engine(&[Policy::log_filter(
        "drop_slice_not_hit",
        vec![LogMatcher {
            field: LogFieldSelector::LogAttribute(AttributePath::single("k_attr")),
            predicate: Predicate::Contains(ScalarValue::String("hit".into())),
            negate: true,
        }],
        Action::Drop,
    )]);
    let kept_neg_slice = neg_slice
        .evaluate_filter(&col_batch, &mut EvaluationScratch::new(), None)
        .unwrap();
    assert_eq!(kept_neg_slice.iter().collect::<Vec<_>>(), vec![52, 55, 56]);

    let neg_map = compile_engine(&[Policy::log_filter(
        "drop_map_not_yes",
        vec![LogMatcher {
            field: LogFieldSelector::LogAttribute(AttributePath::nested(["k_attr", "k"])),
            predicate: Predicate::Equals(ScalarValue::String("yes".into())),
            negate: true,
        }],
        Action::Drop,
    )]);
    let kept_neg_map = neg_map
        .evaluate_filter(&col_batch, &mut EvaluationScratch::new(), None)
        .unwrap();
    assert_eq!(kept_neg_map.iter().collect::<Vec<_>>(), vec![60, 62, 63]);

    // 3. Large (`> 1024` entries) dictionary key column with 2 watched keys (`DictKeyLookupCache`)
    //    and plain `StringArray` key column with 3 watched keys (multi-key AHashMap scan).
    let large_key_vals: Vec<String> = (0..1050).map(|i| format!("k_{i}")).collect();
    let large_key_col: ArrayRef = Arc::new(DictionaryArray::<UInt16Type>::new(
        UInt16Array::from(vec![10u16, 20, 1040, 30]),
        Arc::new(StringArray::from(large_key_vals)),
    ));
    let large_root = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt16, false).with_plain_encoding(),
        ])),
        vec![Arc::new(UInt16Array::from(vec![0u16, 1, 2, 3]))],
    )
    .unwrap();
    let large_attr_rb = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(
                consts::ATTRIBUTE_KEY,
                large_key_col.data_type().clone(),
                false,
            ),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ])),
        vec![
            Arc::new(UInt16Array::from(vec![0u16, 1, 2, 3])),
            large_key_col,
            Arc::new(UInt8Array::from(vec![AttributeValueType::Str as u8; 4])),
            Arc::new(StringArray::from(vec!["v0", "v1", "v2", "v3"])),
        ],
    )
    .unwrap();
    let mut large_dict_batch = OtapArrowRecords::Logs(Logs::default());
    large_dict_batch
        .set(ArrowPayloadType::Logs, large_root.clone())
        .unwrap();
    large_dict_batch
        .set(ArrowPayloadType::LogAttrs, large_attr_rb)
        .unwrap();

    let large_dict_eng = compile_engine(&[
        Policy::log_filter(
            "drop_k10",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::single("k_10")),
                predicate: Predicate::Equals(ScalarValue::String("v0".into())),
                negate: false,
            }],
            Action::Drop,
        ),
        Policy::log_filter(
            "drop_k1040",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::single("k_1040")),
                predicate: Predicate::Equals(ScalarValue::String("v2".into())),
                negate: false,
            }],
            Action::Drop,
        ),
    ]);
    assert_eq!(
        large_dict_eng
            .evaluate_filter(&large_dict_batch, &mut EvaluationScratch::new(), None)
            .unwrap()
            .into_bitmap(),
        DenseBitset::from_indices([1, 3])
    );

    let plain_multi_attr = build_attr_batch(
        vec![
            (0, "a", ScalarValue::String("hit".into())),
            (1, "b", ScalarValue::String("hit".into())),
            (2, "c", ScalarValue::String("miss".into())),
            (3, "c", ScalarValue::String("hit".into())),
        ],
        vec![],
    );
    let mut plain_multi_batch = OtapArrowRecords::Logs(Logs::default());
    plain_multi_batch
        .set(ArrowPayloadType::Logs, large_root)
        .unwrap();
    plain_multi_batch
        .set(ArrowPayloadType::LogAttrs, plain_multi_attr)
        .unwrap();
    let plain_multi_eng = compile_engine(&[
        Policy::log_filter(
            "drop_a",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::single("a")),
                predicate: Predicate::Equals(ScalarValue::String("hit".into())),
                negate: false,
            }],
            Action::Drop,
        ),
        Policy::log_filter(
            "drop_b",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::single("b")),
                predicate: Predicate::Equals(ScalarValue::String("hit".into())),
                negate: false,
            }],
            Action::Drop,
        ),
        Policy::log_filter(
            "drop_c",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::single("c")),
                predicate: Predicate::Equals(ScalarValue::String("hit".into())),
                negate: false,
            }],
            Action::Drop,
        ),
    ]);
    assert_eq!(
        plain_multi_eng
            .evaluate_filter(&plain_multi_batch, &mut EvaluationScratch::new(), None)
            .unwrap()
            .into_bitmap(),
        DenseBitset::from_indices([2])
    );
}

/// Scenario: Encode multi-resource, multi-scope OTLP logs into OTAP (with transport-optimized delta IDs) and filter using ResourceAttribute + ScopeAttribute + root conjunctions (including positive, negated, and all-negated ID filters).
/// Guarantees: Transport-optimized IDs are decoded cleanly, resource/scope ID-space conjunctions produce exact OTLP roundtrip output, and root-only engines never build the lazy `log_id_to_row` index.
#[test]
fn test_resource_scope_id_conjunctions_and_otlp_roundtrip() {
    let logs = LogsData::new(vec![
        ResourceLogs::new(
            Resource::build()
                .attributes(vec![
                    KeyValue::new("service.name", AnyValue::new_string("payments")),
                    KeyValue::new("env", AnyValue::new_string("prod")),
                    KeyValue::new("region", AnyValue::new_string("us")),
                ])
                .finish(),
            vec![
                ScopeLogs::new(
                    InstrumentationScope::build()
                        .name("auth.lib")
                        .attributes(vec![KeyValue::new(
                            "tier",
                            AnyValue::new_string("critical"),
                        )])
                        .finish(),
                    vec![
                        LogRecord::build()
                            .severity_text("INFO")
                            .body(AnyValue::new_string("r0"))
                            .attributes(vec![KeyValue::new("log.tag", AnyValue::new_string("t0"))])
                            .finish(),
                    ],
                ),
                ScopeLogs::new(
                    InstrumentationScope::build()
                        .name("noise.lib")
                        .attributes(vec![KeyValue::new("tier", AnyValue::new_string("debug"))])
                        .finish(),
                    vec![
                        LogRecord::build()
                            .severity_text("DEBUG")
                            .body(AnyValue::new_string("r1"))
                            .attributes(vec![KeyValue::new("log.tag", AnyValue::new_string("t1"))])
                            .finish(),
                    ],
                ),
            ],
        ),
        ResourceLogs::new(
            Resource::build()
                .attributes(vec![
                    KeyValue::new("service.name", AnyValue::new_string("analytics")),
                    KeyValue::new("env", AnyValue::new_string("staging")),
                    KeyValue::new("region", AnyValue::new_string("eu")),
                ])
                .finish(),
            vec![ScopeLogs::new(
                InstrumentationScope::build()
                    .name("batch.lib")
                    .attributes(vec![KeyValue::new("tier", AnyValue::new_string("debug"))])
                    .finish(),
                vec![
                    LogRecord::build()
                        .severity_text("INFO")
                        .body(AnyValue::new_string("r2"))
                        .attributes(vec![KeyValue::new("log.tag", AnyValue::new_string("t2"))])
                        .finish(),
                ],
            )],
        ),
    ]);

    let mut otap_batch = encode_otlp_logs(&logs);
    otap_batch.encode_transport_optimized().unwrap();
    let logs_schema = otap_batch.get(ArrowPayloadType::Logs).unwrap().schema();
    assert_eq!(
        get_field_metadata(
            logs_schema.as_ref(),
            consts::ID,
            consts::metadata::COLUMN_ENCODING,
        ),
        Some(consts::metadata::encodings::DELTA)
    );
    for struct_name in [consts::RESOURCE, consts::SCOPE] {
        let DataType::Struct(fields) = logs_schema
            .field_with_name(struct_name)
            .unwrap()
            .data_type()
        else {
            panic!("expected struct field for {struct_name}");
        };
        let (_, id_field) = fields.find(consts::ID).unwrap();
        assert_eq!(
            id_field
                .metadata()
                .get(consts::metadata::COLUMN_ENCODING)
                .map(String::as_str),
            Some(consts::metadata::encodings::DELTA)
        );
    }
    for payload_type in [
        ArrowPayloadType::LogAttrs,
        ArrowPayloadType::ResourceAttrs,
        ArrowPayloadType::ScopeAttrs,
    ] {
        let attr_schema = otap_batch.get(payload_type).unwrap().schema();
        assert_eq!(
            get_field_metadata(
                attr_schema.as_ref(),
                consts::PARENT_ID,
                consts::metadata::COLUMN_ENCODING,
            ),
            Some(consts::metadata::encodings::QUASI_DELTA)
        );
    }
    // Drop logs where resource `env != prod` AND resource `service.name != payments` (all-negated resource filter -> drops r2),
    // AND drop logs where resource `service.name == payments` AND scope `tier != critical` (mixed resource + negated scope -> drops r1).
    let engine = compile_engine(&[
        Policy::log_filter(
            "drop_non_prod_non_payments",
            vec![
                LogMatcher {
                    field: LogFieldSelector::ResourceAttribute(AttributePath::single("env")),
                    predicate: Predicate::Equals(ScalarValue::String("prod".into())),
                    negate: true,
                },
                LogMatcher {
                    field: LogFieldSelector::ResourceAttribute(AttributePath::single(
                        "service.name",
                    )),
                    predicate: Predicate::Equals(ScalarValue::String("payments".into())),
                    negate: true,
                },
            ],
            Action::Drop,
        ),
        Policy::log_filter(
            "drop_payments_non_critical_scope",
            vec![
                LogMatcher {
                    field: LogFieldSelector::ResourceAttribute(AttributePath::single(
                        "service.name",
                    )),
                    predicate: Predicate::Equals(ScalarValue::String("payments".into())),
                    negate: false,
                },
                LogMatcher {
                    field: LogFieldSelector::ScopeAttribute(AttributePath::single("tier")),
                    predicate: Predicate::Equals(ScalarValue::String("critical".into())),
                    negate: true,
                },
            ],
            Action::Drop,
        ),
    ]);

    let mut scratch = EvaluationScratch::new();
    let out = engine.evaluate(&otap_batch, &mut scratch, None).unwrap();
    assert_eq!(out.kept_rows, 1);
    assert_eq!(out.dropped_rows, 2);

    let decoded = decode_otlp_logs(out.records.expect("r0 kept"));
    let kept_bodies: Vec<&str> = decoded
        .resource_logs
        .iter()
        .flat_map(|rl| rl.scope_logs.iter())
        .flat_map(|sl| sl.log_records.iter())
        .filter_map(|lr| match lr.body.as_ref().and_then(|b| b.value.as_ref()) {
            Some(any_value::Value::StringValue(s)) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(kept_bodies, vec!["r0"]);

    // Combined positive-anchored multi-matcher ResourceAttribute (2 positive + 1 negated) +
    // ScopeAttribute + multi-matcher root (positive + negated) conjunction drops only `r0`.
    let combined_conj = compile_engine(&[Policy::log_filter(
        "drop_combined_conjunction",
        vec![
            LogMatcher {
                field: LogFieldSelector::ResourceAttribute(AttributePath::single("service.name")),
                predicate: Predicate::Equals(ScalarValue::String("payments".into())),
                negate: false,
            },
            LogMatcher {
                field: LogFieldSelector::ResourceAttribute(AttributePath::single("env")),
                predicate: Predicate::Equals(ScalarValue::String("prod".into())),
                negate: false,
            },
            LogMatcher {
                field: LogFieldSelector::ResourceAttribute(AttributePath::single("region")),
                predicate: Predicate::Equals(ScalarValue::String("eu".into())),
                negate: true,
            },
            LogMatcher {
                field: LogFieldSelector::ScopeAttribute(AttributePath::single("tier")),
                predicate: Predicate::Equals(ScalarValue::String("critical".into())),
                negate: false,
            },
            LogMatcher {
                field: LogFieldSelector::RecordField(LogRecordField::SeverityText),
                predicate: Predicate::Equals(ScalarValue::String("INFO".into())),
                negate: false,
            },
            LogMatcher {
                field: LogFieldSelector::RecordField(LogRecordField::Body),
                predicate: Predicate::Equals(ScalarValue::String("other".into())),
                negate: true,
            },
        ],
        Action::Drop,
    )]);
    let combined_out = combined_conj
        .evaluate(&otap_batch, &mut scratch, None)
        .unwrap();
    assert_eq!(combined_out.kept_rows, 2);
    assert_eq!(combined_out.dropped_rows, 1);
    let combined_decoded = decode_otlp_logs(combined_out.records.expect("r1 and r2 kept"));
    let combined_bodies: Vec<&str> = combined_decoded
        .resource_logs
        .iter()
        .flat_map(|rl| rl.scope_logs.iter())
        .flat_map(|sl| sl.log_records.iter())
        .filter_map(|lr| match lr.body.as_ref().and_then(|b| b.value.as_ref()) {
            Some(any_value::Value::StringValue(s)) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(combined_bodies, vec!["r1", "r2"]);

    // Root-only engine: (a) partially drops `r1` directly on transport-optimized `otap_batch`
    // (exercising lazy `decode_transport_optimized_ids()` before `filter_otap_logs_by_bitmap`)
    // preserving child resource/scope/log attributes; (b) never builds lazy `log_id_to_row`.
    let root_only = compile_engine(&[Policy::log_filter(
        "drop_debug",
        vec![LogMatcher {
            field: LogFieldSelector::RecordField(LogRecordField::SeverityText),
            predicate: Predicate::Equals(ScalarValue::String("DEBUG".into())),
            negate: false,
        }],
        Action::Drop,
    )]);
    let root_out = root_only.evaluate(&otap_batch, &mut scratch, None).unwrap();
    assert_eq!(root_out.kept_rows, 2);
    assert_eq!(root_out.dropped_rows, 1);
    let root_decoded = decode_otlp_logs(root_out.records.expect("r0 and r2 kept"));
    let root_tags: Vec<(&str, &str)> = root_decoded
        .resource_logs
        .iter()
        .flat_map(|rl| rl.scope_logs.iter())
        .flat_map(|sl| sl.log_records.iter())
        .map(|lr| {
            let body = match lr.body.as_ref().and_then(|b| b.value.as_ref()) {
                Some(any_value::Value::StringValue(s)) => s.as_str(),
                _ => "",
            };
            let tag = lr
                .attributes
                .iter()
                .find(|kv| kv.key == "log.tag")
                .and_then(
                    |kv| match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
                        Some(any_value::Value::StringValue(s)) => Some(s.as_str()),
                        _ => None,
                    },
                )
                .unwrap_or("");
            (body, tag)
        })
        .collect();
    assert_eq!(root_tags, vec![("r0", "t0"), ("r2", "t2")]);

    let mut normalized = otap_batch.clone();
    normalized.decode_transport_optimized_ids().unwrap();
    let view = LogsBatchView::try_new(&normalized).unwrap().unwrap();
    let _ = root_only
        .evaluate_filter_view_for_test(&view, &mut scratch, None)
        .unwrap();
    assert!(!view.is_log_index_built());
}

/// Scenario: Run overlapping Keep and Drop rules in both short-circuit (`stats = None`) and exact stats (`stats = Some`) modes, reuse `EvaluationScratch` across batches (including `StringScanScratch` `u32::MAX` wraparound), and test stale stats rejection.
/// Guarantees: Short-circuit and stats modes select identical rows, `PolicyMatchStats` records exact `evaluated_rows`/`hits`/`misses`, `reset()` zeros counters, mismatched-engine stats return `PolicyError::Evaluation`, bitset buffers recycle cleanly into the scratch pool, and generation wraparound preserves exact string matches.
#[test]
fn test_match_stats_short_circuit_parity_and_scratch_reuse() {
    let batch = build_custom_test_batch(
        vec![
            Some("timeout error payment"),
            Some("timeout error cart"),
            Some("ok cart"),
            Some("debug trace"),
        ],
        vec![17, 17, 9, 5],
        vec!["ERROR", "ERROR", "INFO", "DEBUG"],
        vec![[0u8; 16]; 4],
        vec![[0u8; 8]; 4],
        vec![],
        vec![],
    );

    let policies = vec![
        Policy::log_filter(
            "keep_payment",
            vec![LogMatcher {
                field: LogFieldSelector::RecordField(LogRecordField::Body),
                predicate: Predicate::Contains(ScalarValue::String("payment".into())),
                negate: false,
            }],
            Action::Keep,
        ),
        Policy::log_filter(
            "drop_timeout",
            vec![LogMatcher {
                field: LogFieldSelector::RecordField(LogRecordField::Body),
                predicate: Predicate::Regex("timeout.*error".into()),
                negate: false,
            }],
            Action::Drop,
        ),
        Policy::log_filter(
            "drop_non_info",
            vec![LogMatcher {
                field: LogFieldSelector::RecordField(LogRecordField::SeverityText),
                predicate: Predicate::Equals(ScalarValue::String("INFO".into())),
                negate: true,
            }],
            Action::Drop,
        ),
    ];

    let engine = compile_engine(&policies);
    let mut scratch = EvaluationScratch::new();
    let mut stats = engine.new_match_stats();

    let sel_fast = engine.evaluate_filter(&batch, &mut scratch, None).unwrap();
    assert!(scratch.pooled_bitset_buffers() > 0);
    let sel_stats = engine
        .evaluate_filter(&batch, &mut scratch, Some(&mut stats))
        .unwrap();
    assert_eq!(sel_fast, sel_stats);
    assert_eq!(sel_fast.iter().collect::<Vec<_>>(), vec![0, 2]);

    assert_eq!(stats.evaluated_rows(), 4);
    let by_id: Vec<(&str, PolicyMatchCount)> = stats.iter(&engine).unwrap().collect();
    assert_eq!(
        by_id,
        vec![
            ("keep_payment", PolicyMatchCount { hits: 1, misses: 0 }),
            ("drop_timeout", PolicyMatchCount { hits: 1, misses: 1 }),
            ("drop_non_info", PolicyMatchCount { hits: 2, misses: 1 }),
        ]
    );

    stats.reset();
    assert_eq!(stats.evaluated_rows(), 0);
    assert!(
        stats
            .counts()
            .iter()
            .all(|c| *c == PolicyMatchCount::default())
    );

    // Stale stats from another compiled engine must be rejected.
    let other_engine = compile_engine(&policies);
    assert!(matches!(
        other_engine.evaluate_filter(&batch, &mut scratch, Some(&mut stats)),
        Err(PolicyError::Evaluation(_))
    ));
    assert!(matches!(
        stats.iter(&other_engine),
        Err(PolicyError::Evaluation(_))
    ));

    // Force `StringScanScratch` generation wraparound at `u32::MAX`.
    scratch.set_string_scratch_gen_for_test(0, u32::MAX);
    let sel_wrap = engine.evaluate_filter(&batch, &mut scratch, None).unwrap();
    assert_eq!(sel_wrap, sel_fast);

    // Keep-only engine (0 Drop rules): short-circuit keeps all rows without evaluating Keep,
    // while `Some(&mut stats)` evaluates Keep rules and records exact hits.
    let keep_only = compile_engine(&[policies[0].clone()]);
    assert_eq!(
        keep_only
            .evaluate_filter(&batch, &mut scratch, None)
            .unwrap()
            .iter()
            .collect::<Vec<_>>(),
        vec![0, 1, 2, 3]
    );
    let mut ko_stats = keep_only.new_match_stats();
    let ko_out = keep_only
        .evaluate(&batch, &mut scratch, Some(&mut ko_stats))
        .unwrap();
    assert_eq!(ko_out.kept_rows, 4);
    assert_eq!(ko_out.dropped_rows, 0);
    assert_eq!(ko_stats.evaluated_rows(), 4);
    assert_eq!(
        ko_stats.iter(&keep_only).unwrap().collect::<Vec<_>>(),
        vec![("keep_payment", PolicyMatchCount { hits: 1, misses: 0 })]
    );

    // `keep_all = true` short-circuit: Keep covers 100% of rows alongside a Drop rule.
    // Short-circuit skips Drop; stats mode records Drop misses with identical selection.
    let keep_all_eng = compile_engine(&[
        Policy::log_filter(
            "keep_all_rows",
            vec![LogMatcher {
                field: LogFieldSelector::RecordField(LogRecordField::SeverityNumber),
                predicate: Predicate::Gt(NumericValue::Int(0)),
                negate: false,
            }],
            Action::Keep,
        ),
        policies[1].clone(),
    ]);
    let ka_fast = keep_all_eng
        .evaluate_filter(&batch, &mut scratch, None)
        .unwrap();
    let mut ka_stats = keep_all_eng.new_match_stats();
    let ka_with_stats = keep_all_eng
        .evaluate_filter(&batch, &mut scratch, Some(&mut ka_stats))
        .unwrap();
    assert_eq!(ka_fast, ka_with_stats);
    assert_eq!(ka_fast.iter().collect::<Vec<_>>(), vec![0, 1, 2, 3]);
    assert_eq!(
        ka_stats.iter(&keep_all_eng).unwrap().collect::<Vec<_>>(),
        vec![
            ("keep_all_rows", PolicyMatchCount { hits: 4, misses: 0 }),
            ("drop_timeout", PolicyMatchCount { hits: 0, misses: 2 }),
        ]
    );
}

/// Scenario: Call `PolicyEngine::evaluate` with `Some(&mut stats)` when partial filtering fails (missing `logs.id` while `LogAttrs` is present, and an unrecognized `AttributeValueType` discriminant in non-plain `LogAttrs` during deferred transport-ID decoding), starting from zero and non-zero stats, then succeed on a subsequent batch and reuse `EvaluationScratch` across engines with different policy counts.
/// Guarantees: Caller-provided `PolicyMatchStats` remain completely unchanged whenever `evaluate` returns `Err`, staged counters do not leak into subsequent calls, and `EvaluationScratch` safely resizes staged stats across different `PolicyEngine` instances.
#[test]
fn test_evaluate_leaves_stats_unchanged_on_error() {
    let engine = compile_engine(&[
        Policy::log_filter(
            "drop_debug",
            vec![LogMatcher {
                field: LogFieldSelector::RecordField(LogRecordField::SeverityText),
                predicate: Predicate::Equals(ScalarValue::String("DEBUG".into())),
                negate: false,
            }],
            Action::Drop,
        ),
        Policy::log_filter(
            "keep_info",
            vec![LogMatcher {
                field: LogFieldSelector::RecordField(LogRecordField::SeverityText),
                predicate: Predicate::Equals(ScalarValue::String("INFO".into())),
                negate: false,
            }],
            Action::Keep,
        ),
    ]);

    // 1. 2 rows where 1 matches `drop_debug` and 1 matches `keep_info`; omitting `logs.id` while
    //    `LogAttrs` is populated causes `filter_otap_logs_by_bitmap` to fail after evaluation.
    let no_id_root = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            consts::SEVERITY_TEXT,
            DataType::Utf8,
            false,
        )])),
        vec![Arc::new(StringArray::from(vec!["DEBUG", "INFO"]))],
    )
    .unwrap();
    let mut missing_id_batch = OtapArrowRecords::Logs(Logs::default());
    missing_id_batch
        .set(ArrowPayloadType::Logs, no_id_root)
        .unwrap();
    missing_id_batch
        .set(
            ArrowPayloadType::LogAttrs,
            build_attr_batch(vec![(0, "k", ScalarValue::String("v".into()))], vec![]),
        )
        .unwrap();

    let mut scratch = EvaluationScratch::new();
    let mut stats = engine.new_match_stats();
    assert!(matches!(
        engine.evaluate(&missing_id_batch, &mut scratch, Some(&mut stats)),
        Err(PolicyError::Evaluation(_))
    ));
    assert_eq!(stats.evaluated_rows(), 0);
    assert_eq!(
        stats.counts(),
        &[PolicyMatchCount::default(), PolicyMatchCount::default()]
    );

    // 2. Seed `stats` with a successful batch, then fail in both `filter_otap_logs_by_bitmap` and
    //    deferred `decode_transport_optimized_ids()`, and confirm prior counts stay intact.
    let valid_batch = build_custom_test_batch(
        vec![Some("a"), Some("b")],
        vec![5, 9],
        vec!["DEBUG", "INFO"],
        vec![[0u8; 16]; 2],
        vec![[0u8; 8]; 2],
        vec![(0, "k", ScalarValue::String("v".into()))],
        vec![],
    );
    let ok_out = engine
        .evaluate(&valid_batch, &mut scratch, Some(&mut stats))
        .unwrap();
    assert_eq!(ok_out.kept_rows, 1);
    assert_eq!(ok_out.dropped_rows, 1);
    let snapshot = stats.clone();

    assert!(matches!(
        engine.evaluate(&missing_id_batch, &mut scratch, Some(&mut stats)),
        Err(PolicyError::Evaluation(_))
    ));
    assert_eq!(stats, snapshot);

    // Deferred `decode_transport_optimized_ids()` failure on a schema-valid batch whose `LogAttrs`
    // omits `plain` encoding metadata and carries an unrecognized `AttributeValueType` discriminant.
    let bad_decode_root = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::SEVERITY_TEXT, DataType::Utf8, false),
        ])),
        vec![
            Arc::new(UInt16Array::from(vec![0u16, 1])),
            Arc::new(StringArray::from(vec!["DEBUG", "INFO"])),
        ],
    )
    .unwrap();
    let bad_decode_attrs = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
        ])),
        vec![
            Arc::new(UInt16Array::from(vec![0u16, 0])),
            Arc::new(StringArray::from(vec!["k", "k"])),
            Arc::new(UInt8Array::from(vec![255u8, 255u8])),
        ],
    )
    .unwrap();
    let mut bad_decode_batch = OtapArrowRecords::Logs(Logs::default());
    bad_decode_batch
        .set(ArrowPayloadType::Logs, bad_decode_root)
        .unwrap();
    bad_decode_batch
        .set(ArrowPayloadType::LogAttrs, bad_decode_attrs)
        .unwrap();
    assert!(matches!(
        engine.evaluate(&bad_decode_batch, &mut scratch, Some(&mut stats)),
        Err(PolicyError::Evaluation(_))
    ));
    assert_eq!(stats, snapshot);

    // 3. A subsequent valid call reflects only the 2 successful batches (no leaked staged counts).
    let retry_out = engine
        .evaluate(&valid_batch, &mut scratch, Some(&mut stats))
        .unwrap();
    assert_eq!(retry_out.kept_rows, 1);
    assert_eq!(retry_out.dropped_rows, 1);
    assert_eq!(stats.evaluated_rows(), 4);
    assert_eq!(
        stats.iter(&engine).unwrap().collect::<Vec<_>>(),
        vec![
            ("drop_debug", PolicyMatchCount { hits: 2, misses: 0 }),
            ("keep_info", PolicyMatchCount { hits: 2, misses: 0 }),
        ]
    );

    // 4. Reusing `scratch` with an engine that has a different policy count resets staged sizing.
    let single_engine = compile_engine(&[Policy::log_filter(
        "drop_debug_only",
        vec![LogMatcher {
            field: LogFieldSelector::RecordField(LogRecordField::SeverityText),
            predicate: Predicate::Equals(ScalarValue::String("DEBUG".into())),
            negate: false,
        }],
        Action::Drop,
    )]);
    let mut single_stats = single_engine.new_match_stats();
    let single_out = single_engine
        .evaluate(&valid_batch, &mut scratch, Some(&mut single_stats))
        .unwrap();
    assert_eq!(single_out.kept_rows, 1);
    assert_eq!(single_stats.evaluated_rows(), 2);
    assert_eq!(
        single_stats.counts(),
        &[PolicyMatchCount { hits: 1, misses: 0 }]
    );
}

/// Scenario: Inject malformed CBOR payloads (truncated maps, trailing garbage bytes, and arrays with a matching element followed by corrupt bytes) across all 5 CBOR evaluation sites (`BodyField`, `Body` `Exists`, `Body` `Slice` `Contains`, `LogAttrs` `Slice`/nested `Map`, and `ResourceAttrs`/`ScopeAttrs` nested `Map`) in native and dictionary-encoded `attr_ser`, under both `negate: false` and `negate: true`, `Keep` and `Drop`, short-circuit and stats modes.
/// Guarantees: Every policy whose matcher hits `CborReadError` fails open on the affected row/entity (never dropping via `negate: true` and never leaking partial staged array matches), while CBOR `null` (`0xf6`) on `Body` still counts as absent and unrelated valid policies still execute on the same row.
#[test]
fn test_cbor_read_error_fail_open_across_all_sites() {
    let valid_map = encode_cbor(&ciborium::Value::Map(vec![
        (
            ciborium::Value::Text("k".into()),
            ciborium::Value::Text("ok".into()),
        ),
        (
            ciborium::Value::Text("arr".into()),
            ciborium::Value::Array(vec![ciborium::Value::Text("needle".into())]),
        ),
    ]));
    // Valid key `"k": "ok"` followed by truncated trailing sibling (corrupt map!).
    let mut corrupt_map_after_match = vec![0xa2, 0x61, b'k', 0x62, b'o', b'k'];
    corrupt_map_after_match.extend_from_slice(&[0x61, b'x', 0x65, b'a']); // declares 5-byte text, only 1 byte present
    // Array of 2 elements: element 0 is `"needle"` (matches!), element 1 is truncated string!
    let corrupt_slice_after_match =
        vec![0x82, 0x66, b'n', b'e', b'e', b'd', b'l', b'e', 0x65, b'a'];
    // Map with `"arr": ["needle", <truncated>]`
    let mut corrupt_nested_arr = vec![0xa1, 0x63, b'a', b'r', b'r'];
    corrupt_nested_arr.extend_from_slice(&corrupt_slice_after_match);
    let cbor_null = vec![0xf6]; // valid CBOR null -> Absent for Body Exists
    let valid_slice = encode_cbor(&ciborium::Value::Array(vec![ciborium::Value::Text(
        "needle".into(),
    )]));

    // Dictionary-encoded `body.ser` covering valid map, corrupt map (referenced twice: rows 1 & 6),
    // corrupt nested arr, cbor null, valid slice, and corrupt slice (referenced twice: rows 5 & 7)
    // so `DictCborEvalCache`'s cached `ERROR_DICT_SLOT` fast path is explicitly exercised.
    let ser_dict_vals = Arc::new(BinaryArray::from(vec![
        valid_map.as_slice(),
        corrupt_map_after_match.as_slice(),
        corrupt_nested_arr.as_slice(),
        cbor_null.as_slice(),
        valid_slice.as_slice(),
        corrupt_slice_after_match.as_slice(),
    ]));
    let body_ser: ArrayRef = Arc::new(DictionaryArray::<UInt16Type>::new(
        UInt16Array::from(vec![0u16, 1, 2, 3, 4, 5, 1, 5]),
        ser_dict_vals,
    ));
    let body_struct = StructArray::new(
        vec![
            Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
            Arc::new(Field::new(
                consts::ATTRIBUTE_SER,
                body_ser.data_type().clone(),
                true,
            )),
        ]
        .into(),
        vec![
            Arc::new(UInt8Array::from(vec![
                AttributeValueType::Map as u8,   // row 0: valid_map
                AttributeValueType::Map as u8,   // row 1: corrupt_map_after_match
                AttributeValueType::Map as u8,   // row 2: corrupt_nested_arr
                AttributeValueType::Map as u8,   // row 3: cbor_null (absent body)
                AttributeValueType::Slice as u8, // row 4: valid_slice
                AttributeValueType::Slice as u8, // row 5: corrupt_slice_after_match
                AttributeValueType::Map as u8,   // row 6: duplicate corrupt_map_after_match key
                AttributeValueType::Slice as u8, // row 7: duplicate corrupt_slice_after_match key
            ])),
            body_ser,
        ],
        None,
    );

    let res_struct = StructArray::new(
        vec![Arc::new(
            Field::new(consts::ID, DataType::UInt16, false).with_plain_encoding(),
        )]
        .into(),
        vec![Arc::new(UInt16Array::from(vec![0u16, 1, 2, 0, 1, 2, 0, 0]))],
        None,
    );
    let scope_struct = StructArray::new(
        vec![Arc::new(
            Field::new(consts::ID, DataType::UInt16, false).with_plain_encoding(),
        )]
        .into(),
        vec![Arc::new(UInt16Array::from(vec![0u16, 1, 2, 0, 1, 2, 0, 0]))],
        None,
    );

    let root_rb = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::BODY, body_struct.data_type().clone(), true),
            Field::new(consts::SEVERITY_TEXT, DataType::Utf8, true),
            Field::new(consts::RESOURCE, res_struct.data_type().clone(), true),
            Field::new(consts::SCOPE, scope_struct.data_type().clone(), true),
        ])),
        vec![
            Arc::new(UInt16Array::from(vec![0u16, 1, 2, 3, 4, 5, 6, 7])),
            Arc::new(body_struct),
            Arc::new(StringArray::from(vec![
                "INFO", "DROPME", "INFO", "INFO", "INFO", "INFO", "INFO", "INFO",
            ])),
            Arc::new(res_struct),
            Arc::new(scope_struct),
        ],
    )
    .unwrap();

    // Helper to build an attribute batch with raw CBOR bytes (valid and corrupt) and optional string rows.
    let make_raw_cbor_attr_rb =
        |rows: Vec<(u16, &str, AttributeValueType, Option<&str>, Option<&[u8]>)>| -> RecordBatch {
            let pids: Vec<u16> = rows.iter().map(|r| r.0).collect();
            let keys: Vec<&str> = rows.iter().map(|r| r.1).collect();
            let types: Vec<u8> = rows.iter().map(|r| r.2 as u8).collect();
            let strs: Vec<Option<&str>> = rows.iter().map(|r| r.3).collect();
            let sers: Vec<Option<&[u8]>> = rows.iter().map(|r| r.4).collect();
            RecordBatch::try_new(
                Arc::new(Schema::new(vec![
                    Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
                    Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                    Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                    Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
                    Field::new(consts::ATTRIBUTE_SER, DataType::Binary, true),
                ])),
                vec![
                    Arc::new(UInt16Array::from(pids)),
                    Arc::new(StringArray::from(keys)),
                    Arc::new(UInt8Array::from(types)),
                    Arc::new(StringArray::from(strs)),
                    Arc::new(BinaryArray::from_opt_vec(sers)),
                ],
            )
            .unwrap()
        };

    let log_attrs_rb = make_raw_cbor_attr_rb(vec![
        (0, "meta", AttributeValueType::Map, None, Some(&valid_map)),
        (
            1,
            "meta",
            AttributeValueType::Map,
            None,
            Some(&corrupt_map_after_match),
        ),
        (
            2,
            "meta",
            AttributeValueType::Map,
            None,
            Some(&corrupt_nested_arr),
        ),
        (
            4,
            "tags",
            AttributeValueType::Slice,
            None,
            Some(&valid_slice),
        ),
        (
            5,
            "tags",
            AttributeValueType::Slice,
            None,
            Some(&corrupt_slice_after_match),
        ),
    ]);
    let res_attrs_rb = make_raw_cbor_attr_rb(vec![
        (0, "rtag", AttributeValueType::Str, Some("yes"), None),
        (1, "rtag", AttributeValueType::Str, Some("yes"), None),
        (0, "rmeta", AttributeValueType::Map, None, Some(&valid_map)),
        (
            1,
            "rmeta",
            AttributeValueType::Map,
            None,
            Some(&corrupt_map_after_match),
        ),
    ]);
    let scope_attrs_rb = make_raw_cbor_attr_rb(vec![
        (0, "smeta", AttributeValueType::Map, None, Some(&valid_map)),
        (
            2,
            "smeta",
            AttributeValueType::Map,
            None,
            Some(&corrupt_map_after_match),
        ),
    ]);

    let mut batch = OtapArrowRecords::Logs(Logs::default());
    batch.set(ArrowPayloadType::Logs, root_rb).unwrap();
    batch.set(ArrowPayloadType::LogAttrs, log_attrs_rb).unwrap();
    batch
        .set(ArrowPayloadType::ResourceAttrs, res_attrs_rb)
        .unwrap();
    batch
        .set(ArrowPayloadType::ScopeAttrs, scope_attrs_rb)
        .unwrap();

    let assert_kept_both_modes = |policies: &[Policy], expected_kept: &[u32]| {
        let eng = compile_engine(policies);
        let mut scratch = EvaluationScratch::new();
        let fast = eng.evaluate_filter(&batch, &mut scratch, None).unwrap();
        let mut stats = eng.new_match_stats();
        let with_stats = eng
            .evaluate_filter(&batch, &mut scratch, Some(&mut stats))
            .unwrap();
        assert_eq!(fast, with_stats, "short-circuit vs stats mismatch");
        assert_eq!(fast.iter().collect::<Vec<_>>(), expected_kept);
    };

    // 1. Body Exists (negate: true) Drop:
    //    - row 3 (CBOR null `0xf6`) is Absent -> DROPPED!
    //    - rows 0, 4 (valid Map/Slice) are Present -> KEPT!
    //    - rows 1, 2, 5, 6, 7 (corrupt CBOR, including cached dict hits) -> FAIL OPEN -> KEPT!
    assert_kept_both_modes(
        &[Policy::log_filter(
            "drop_missing_body",
            vec![LogMatcher {
                field: LogFieldSelector::RecordField(LogRecordField::Body),
                predicate: Predicate::Exists,
                negate: true,
            }],
            Action::Drop,
        )],
        &[0, 1, 2, 4, 5, 6, 7],
    );

    // 2. BodyField `k == "ok"` (negate: false AND negate: true):
    //    - negate: false drops ONLY row 0 (rows 1, 6 had `"k":"ok"` before corrupt sibling -> MUST NOT drop!).
    assert_kept_both_modes(
        &[Policy::log_filter(
            "drop_body_k_ok",
            vec![LogMatcher {
                field: LogFieldSelector::BodyField(AttributePath::single("k")),
                predicate: Predicate::Equals(ScalarValue::String("ok".into())),
                negate: false,
            }],
            Action::Drop,
        )],
        &[1, 2, 3, 4, 5, 6, 7],
    );
    //    - negate: true drops rows 3, 4, 5, 7 (absent/non-Map), keeps row 0 (matches), AND keeps
    //      rows 1, 2, 6 (CborReadError, including cached dict entry on row 6 -> fail open!).
    assert_kept_both_modes(
        &[Policy::log_filter(
            "drop_body_k_not_ok",
            vec![LogMatcher {
                field: LogFieldSelector::BodyField(AttributePath::single("k")),
                predicate: Predicate::Equals(ScalarValue::String("ok".into())),
                negate: true,
            }],
            Action::Drop,
        )],
        &[0, 1, 2, 6],
    );

    // 3. BodyField nested array Contains("needle"):
    //    - row 2 has `"needle"` followed by corrupt element -> staged hit discarded, fails open!
    assert_kept_both_modes(
        &[Policy::log_filter(
            "drop_body_arr_contains",
            vec![LogMatcher {
                field: LogFieldSelector::BodyField(AttributePath::single("arr")),
                predicate: Predicate::Contains(ScalarValue::String("needle".into())),
                negate: false,
            }],
            Action::Drop,
        )],
        &[1, 2, 3, 4, 5, 6, 7],
    );
    assert_kept_both_modes(
        &[Policy::log_filter(
            "drop_body_arr_not_contains",
            vec![LogMatcher {
                field: LogFieldSelector::BodyField(AttributePath::single("arr")),
                predicate: Predicate::Contains(ScalarValue::String("needle".into())),
                negate: true,
            }],
            Action::Drop,
        )],
        &[0, 1, 2, 6],
    );

    // 4. Body Slice Contains("needle"):
    //    - negate: false drops ONLY row 4 (rows 5, 7 corrupt -> staged hit discarded).
    //    - negate: true keeps row 4 (matched) and rows 5, 7 (CborReadError, cached on row 7 -> fail open).
    assert_kept_both_modes(
        &[Policy::log_filter(
            "drop_slice_contains",
            vec![LogMatcher {
                field: LogFieldSelector::RecordField(LogRecordField::Body),
                predicate: Predicate::Contains(ScalarValue::String("needle".into())),
                negate: false,
            }],
            Action::Drop,
        )],
        &[0, 1, 2, 3, 5, 6, 7],
    );
    assert_kept_both_modes(
        &[Policy::log_filter(
            "drop_slice_not_contains",
            vec![LogMatcher {
                field: LogFieldSelector::RecordField(LogRecordField::Body),
                predicate: Predicate::Contains(ScalarValue::String("needle".into())),
                negate: true,
            }],
            Action::Drop,
        )],
        &[4, 5, 7],
    );

    // 5. LogAttrs top-level Slice `tags` Exists still matches row 5 (key row exists), while
    //    `tags` Contains("needle") (negate: true) fails open on row 5!
    assert_kept_both_modes(
        &[Policy::log_filter(
            "drop_tags_exists",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::single("tags")),
                predicate: Predicate::Exists,
                negate: false,
            }],
            Action::Drop,
        )],
        &[0, 1, 2, 3, 6, 7],
    );
    assert_kept_both_modes(
        &[Policy::log_filter(
            "drop_tags_not_contains",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::single("tags")),
                predicate: Predicate::Contains(ScalarValue::String("needle".into())),
                negate: true,
            }],
            Action::Drop,
        )],
        &[4, 5],
    );

    // 6. ResourceAttrs & ScopeAttrs nested Map `negate: true` (ID-space fail-open) + per-policy
    //    isolation (an unrelated Drop on SeverityText == "DROPME" still drops row 1!).
    assert_kept_both_modes(
        &[
            Policy::log_filter(
                "drop_res_not_ok",
                vec![LogMatcher {
                    field: LogFieldSelector::ResourceAttribute(AttributePath::nested([
                        "rmeta", "k",
                    ])),
                    predicate: Predicate::Equals(ScalarValue::String("ok".into())),
                    negate: true,
                }],
                Action::Drop,
            ),
            Policy::log_filter(
                "drop_unrelated_sev",
                vec![LogMatcher {
                    field: LogFieldSelector::RecordField(LogRecordField::SeverityText),
                    predicate: Predicate::Equals(ScalarValue::String("DROPME".into())),
                    negate: false,
                }],
                Action::Drop,
            ),
        ],
        &[0, 3, 4, 6, 7],
    );
    assert_kept_both_modes(
        &[Policy::log_filter(
            "drop_scope_not_ok",
            vec![LogMatcher {
                field: LogFieldSelector::ScopeAttribute(AttributePath::nested(["smeta", "k"])),
                predicate: Predicate::Equals(ScalarValue::String("ok".into())),
                negate: true,
            }],
            Action::Drop,
        )],
        &[0, 2, 3, 5, 6, 7],
    );

    // 7. Keep rule hitting CborReadError fails open (does NOT exempt row 1 from valid Drop rule).
    assert_kept_both_modes(
        &[
            Policy::log_filter(
                "keep_on_corrupt_negated",
                vec![LogMatcher {
                    field: LogFieldSelector::LogAttribute(AttributePath::nested(["meta", "k"])),
                    predicate: Predicate::Equals(ScalarValue::String("other".into())),
                    negate: true,
                }],
                Action::Keep,
            ),
            Policy::log_filter(
                "drop_sev_dropme",
                vec![LogMatcher {
                    field: LogFieldSelector::RecordField(LogRecordField::SeverityText),
                    predicate: Predicate::Equals(ScalarValue::String("DROPME".into())),
                    negate: false,
                }],
                Action::Drop,
            ),
        ],
        &[0, 2, 3, 4, 5, 6, 7],
    );

    // 8. Multi-matcher conjunctions with CborReadError on a non-first matcher (both row_matchers
    //    and positive-anchored resource_matchers) must subtract `pred_errors` and fail open.
    assert_kept_both_modes(
        &[Policy::log_filter(
            "drop_info_and_body_k_not_other",
            vec![
                LogMatcher {
                    field: LogFieldSelector::RecordField(LogRecordField::SeverityText),
                    predicate: Predicate::Equals(ScalarValue::String("INFO".into())),
                    negate: false,
                },
                LogMatcher {
                    field: LogFieldSelector::BodyField(AttributePath::single("k")),
                    predicate: Predicate::Equals(ScalarValue::String("other".into())),
                    negate: true,
                },
            ],
            Action::Drop,
        )],
        &[1, 2, 6],
    );
    assert_kept_both_modes(
        &[Policy::log_filter(
            "drop_rtag_yes_and_rmeta_k_not_other",
            vec![
                LogMatcher {
                    field: LogFieldSelector::ResourceAttribute(AttributePath::single("rtag")),
                    predicate: Predicate::Equals(ScalarValue::String("yes".into())),
                    negate: false,
                },
                LogMatcher {
                    field: LogFieldSelector::ResourceAttribute(AttributePath::nested([
                        "rmeta", "k",
                    ])),
                    predicate: Predicate::Equals(ScalarValue::String("other".into())),
                    negate: true,
                },
            ],
            Action::Drop,
        )],
        &[1, 2, 4, 5],
    );

    // 9. Sparse / multi-key `evaluate_attr_row` with dictionary-encoded `attr_ser` (both `Slice`
    //    and nested `Map`, repeating valid and corrupt dict indices across multiple rows) reuses
    //    `AttrEvalCtx::cbor_caches` for both cached hits and cached `ERROR_DICT_SLOT` fail-open.
    let sparse_root = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt16, false).with_plain_encoding(),
        ])),
        vec![Arc::new(UInt16Array::from(vec![0u16, 1, 2, 3, 4, 5]))],
    )
    .unwrap();
    let sparse_ser_vals = Arc::new(BinaryArray::from(vec![
        valid_map.as_slice(),                 // 0
        corrupt_map_after_match.as_slice(),   // 1
        valid_slice.as_slice(),               // 2
        corrupt_slice_after_match.as_slice(), // 3
    ]));
    // Rows 0..6: two valid maps (0,1 -> dict 0), two corrupt maps (2,3 -> dict 1),
    // two valid slices (0,1 -> dict 2), two corrupt slices (4,5 -> dict 3).
    // Uses 2 watched keys (`m`, `s`) in a dict-encoded key column (< 64 rows) so `evaluate_attr_table`
    // dispatches directly into `evaluate_attr_row`.
    let sparse_key_col: ArrayRef = Arc::new(DictionaryArray::<UInt8Type>::new(
        UInt8Array::from(vec![0u8, 0, 0, 0, 1, 1, 1, 1]),
        Arc::new(StringArray::from(vec!["m", "s"])),
    ));
    let sparse_ser_col: ArrayRef = Arc::new(DictionaryArray::<UInt16Type>::new(
        UInt16Array::from(vec![0u16, 0, 1, 1, 2, 2, 3, 3]),
        sparse_ser_vals,
    ));
    let sparse_attr_rb = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(
                consts::ATTRIBUTE_KEY,
                sparse_key_col.data_type().clone(),
                false,
            ),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(
                consts::ATTRIBUTE_SER,
                sparse_ser_col.data_type().clone(),
                true,
            ),
        ])),
        vec![
            Arc::new(UInt16Array::from(vec![0u16, 1, 2, 3, 0, 1, 4, 5])),
            sparse_key_col,
            Arc::new(UInt8Array::from(vec![
                AttributeValueType::Map as u8,
                AttributeValueType::Map as u8,
                AttributeValueType::Map as u8,
                AttributeValueType::Map as u8,
                AttributeValueType::Slice as u8,
                AttributeValueType::Slice as u8,
                AttributeValueType::Slice as u8,
                AttributeValueType::Slice as u8,
            ])),
            sparse_ser_col,
        ],
    )
    .unwrap();
    let mut sparse_batch = OtapArrowRecords::Logs(Logs::default());
    sparse_batch
        .set(ArrowPayloadType::Logs, sparse_root)
        .unwrap();
    sparse_batch
        .set(ArrowPayloadType::LogAttrs, sparse_attr_rb)
        .unwrap();

    // Negated multi-key Drop rules:
    // - `m.k != "ok"` keeps rows 0, 1 (matched, cached on row 1) and rows 2, 3 (corrupt, cached on row 3); drops 4, 5.
    // - `s` not contains `"needle"` keeps rows 0, 1 (matched, cached on row 1) and rows 4, 5 (corrupt, cached on row 5); drops 2, 3.
    // Together they keep ONLY rows 0, 1 (both valid) while each rule individually fails open on its corrupt dict pair.
    let sparse_eng_map = compile_engine(&[
        Policy::log_filter(
            "drop_sparse_m_not_ok",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::nested(["m", "k"])),
                predicate: Predicate::Equals(ScalarValue::String("ok".into())),
                negate: true,
            }],
            Action::Drop,
        ),
        Policy::log_filter(
            "drop_sparse_s_never",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::single("s")),
                predicate: Predicate::Contains(ScalarValue::String("never_present".into())),
                negate: false,
            }],
            Action::Drop,
        ),
    ]);
    assert_eq!(
        sparse_eng_map
            .evaluate_filter(&sparse_batch, &mut EvaluationScratch::new(), None)
            .unwrap()
            .iter()
            .collect::<Vec<_>>(),
        vec![0, 1, 2, 3]
    );

    let sparse_eng_slice = compile_engine(&[
        Policy::log_filter(
            "drop_sparse_m_never",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::nested(["m", "k"])),
                predicate: Predicate::Equals(ScalarValue::String("never_present".into())),
                negate: false,
            }],
            Action::Drop,
        ),
        Policy::log_filter(
            "drop_sparse_s_not_needle",
            vec![LogMatcher {
                field: LogFieldSelector::LogAttribute(AttributePath::single("s")),
                predicate: Predicate::Contains(ScalarValue::String("needle".into())),
                negate: true,
            }],
            Action::Drop,
        ),
    ]);
    assert_eq!(
        sparse_eng_slice
            .evaluate_filter(&sparse_batch, &mut EvaluationScratch::new(), None)
            .unwrap()
            .iter()
            .collect::<Vec<_>>(),
        vec![0, 1, 4, 5]
    );
}

/// Scenario: Overflow `DictStrEvalCache` and `DictCborEvalCache` past both `MAX_DICT_CACHE_MATCH_BYTES` (including an entry straddling the boundary) and `MAX_DICT_CACHE_SPARSE_ENTRIES`, with repeated valid and corrupt CBOR dictionary entries before and after the caps.
/// Guarantees: Cached predicate-ID storage stays within `MAX_DICT_CACHE_MATCH_BYTES`, sparse slot storage stays within `MAX_DICT_CACHE_SPARSE_ENTRIES`, straddling entries are not partially cached, and overflowed entries fall back to direct evaluation with exact `PolicyMatchStats` parity against plain columns and fail-open CBOR handling.
#[test]
fn test_dict_eval_cache_memory_budget_and_fallback() {
    // 1. Direct cache-budget and boundary-rollback checks via `DictCborEvalCache` (shares
    //    `DictMatchCache` with `DictStrEvalCache`).
    let mut cache = DictCborEvalCache::new(8192, 8192);
    let preds_per_entry = 250usize;
    let full_entries = MAX_DICT_CACHE_MATCH_ENTRIES / preds_per_entry; // 65 (65 * 250 = 16_250)
    let expected: Vec<usize> = (0..preds_per_entry).collect();
    let mut eval_calls = 0usize;

    for idx in 0..300usize {
        let mut got = Vec::new();
        cache
            .eval_or_get(
                idx,
                |emit| {
                    eval_calls += 1;
                    for &p in &expected {
                        emit(p);
                    }
                    Ok(())
                },
                |p| got.push(p),
            )
            .unwrap();
        assert_eq!(got, expected);
    }
    assert_eq!(eval_calls, 300);
    // Entry `full_entries` straddles `MAX_DICT_CACHE_MATCH_ENTRIES` and must roll back cleanly.
    assert_eq!(cache.matched_preds_len(), full_entries * preds_per_entry);
    assert!(cache.matched_preds_capacity() * size_of::<u32>() <= MAX_DICT_CACHE_MATCH_BYTES);

    // Cached entry hits without re-running `eval_fn`.
    let mut hit_got = Vec::new();
    cache
        .eval_or_get(0, |_| panic!("expected cache hit"), |p| hit_got.push(p))
        .unwrap();
    assert_eq!(hit_got, expected);

    // Straddling entry was NOT partially cached; re-evaluating falls back directly with all preds.
    let mut miss_got = Vec::new();
    let calls_before = eval_calls;
    cache
        .eval_or_get(
            full_entries,
            |emit| {
                eval_calls += 1;
                for &p in &expected {
                    emit(p);
                }
                Ok(())
            },
            |p| miss_got.push(p),
        )
        .unwrap();
    assert_eq!(eval_calls, calls_before + 1);
    assert_eq!(miss_got, expected);

    // Corrupt CBOR still caches in a free sparse slot (0 match-ID bytes consumed).
    let err_before_cap_idx = 500usize;
    assert_eq!(
        cache.eval_or_get(err_before_cap_idx, |_| Err(CborReadError), |_| {}),
        Err(CborReadError)
    );
    assert_eq!(
        cache.eval_or_get(
            err_before_cap_idx,
            |_| panic!("expected cached error"),
            |_| {},
        ),
        Err(CborReadError)
    );

    // Fill sparse slot table past `MAX_DICT_CACHE_SPARSE_ENTRIES` with 0-match entries.
    for idx in 1000..(1000 + MAX_DICT_CACHE_SPARSE_ENTRIES + 100) {
        let mut got = Vec::new();
        cache.eval_or_get(idx, |_| Ok(()), |p| got.push(p)).unwrap();
        assert!(got.is_empty());
    }
    assert_eq!(cache.sparse_len(), MAX_DICT_CACHE_SPARSE_ENTRIES);
    assert!(cache.matched_preds_capacity() * size_of::<u32>() <= MAX_DICT_CACHE_MATCH_BYTES);

    // Past the sparse cap, matches and errors bypass insertion and still return exact results.
    let err_after_cap_idx = 5000usize;
    let mut err_evals = 0usize;
    for _ in 0..2 {
        assert_eq!(
            cache.eval_or_get(
                err_after_cap_idx,
                |_| {
                    err_evals += 1;
                    Err(CborReadError)
                },
                |_| {},
            ),
            Err(CborReadError)
        );
    }
    assert_eq!(err_evals, 2);
    assert_eq!(cache.sparse_len(), MAX_DICT_CACHE_SPARSE_ENTRIES);

    // 2. End-to-end parity across dictionary-encoded strings and CBOR past the 64 KiB match cap
    //    (300 distinct values * 80 matching globs = 24_000 > 16_384, each value repeated twice).
    let num_distinct = 300usize;
    let num_preds = 80usize;
    let shared_prefix = "a".repeat(num_preds);
    let dict_strings: Vec<String> = (0..num_distinct)
        .map(|i| format!("{shared_prefix}_{i}"))
        .collect();
    let row_keys: Vec<u16> = (0..num_distinct as u16)
        .chain(0..num_distinct as u16)
        .collect();
    let plain_strings: Vec<String> = row_keys
        .iter()
        .map(|&k| dict_strings[k as usize].clone())
        .collect();
    let str_dict_col: ArrayRef = Arc::new(DictionaryArray::<UInt16Type>::new(
        UInt16Array::from(row_keys.clone()),
        Arc::new(StringArray::from(dict_strings.clone())),
    ));
    let str_plain_col: ArrayRef = Arc::new(StringArray::from(plain_strings));

    let str_policies: Vec<Policy> = (0..num_preds)
        .map(|p| {
            Policy::log_filter(
                format!("keep_g_{p}"),
                vec![LogMatcher {
                    field: LogFieldSelector::RecordField(LogRecordField::SeverityText),
                    predicate: Predicate::Glob(format!("{}*", &shared_prefix[..=p])),
                    negate: false,
                }],
                Action::Keep,
            )
        })
        .collect();
    let str_eng = compile_engine(&str_policies);

    let make_sev_batch = |col: ArrayRef| {
        let rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                consts::SEVERITY_TEXT,
                col.data_type().clone(),
                true,
            )])),
            vec![col],
        )
        .unwrap();
        let mut rec = OtapArrowRecords::Logs(Logs::default());
        rec.set(ArrowPayloadType::Logs, rb).unwrap();
        rec
    };
    let mut scratch = EvaluationScratch::new();
    let mut dict_stats = str_eng.new_match_stats();
    let mut plain_stats = str_eng.new_match_stats();
    let dict_sel = str_eng
        .evaluate_filter(
            &make_sev_batch(str_dict_col),
            &mut scratch,
            Some(&mut dict_stats),
        )
        .unwrap();
    let plain_sel = str_eng
        .evaluate_filter(
            &make_sev_batch(str_plain_col),
            &mut scratch,
            Some(&mut plain_stats),
        )
        .unwrap();
    assert_eq!(dict_sel, plain_sel);
    assert_eq!(dict_stats, plain_stats);
    assert_eq!(dict_stats.evaluated_rows(), (num_distinct * 2) as u64);
    assert!(
        dict_stats
            .counts()
            .iter()
            .all(|c| c.hits == (num_distinct * 2) as u64 && c.misses == 0)
    );

    // 3. End-to-end dictionary-encoded CBOR map past the 64 KiB match cap AND sparse entry cap,
    //    including repeated corrupt CBOR entries before and after overflow.
    let corrupt_cbor = vec![0xa1u8, 0x61, b'k', 0x65, b'x'];
    let total_cbor_valid = MAX_DICT_CACHE_SPARSE_ENTRIES + 52; // 2100
    let mut cbor_dict_vals: Vec<Vec<u8>> = Vec::with_capacity(total_cbor_valid + 2);
    cbor_dict_vals.push(corrupt_cbor.clone()); // dict idx 0 (before overflow)
    for s in dict_strings
        .iter()
        .cloned()
        .chain((num_distinct..total_cbor_valid).map(|i| format!("other_{i}")))
    {
        cbor_dict_vals.push(encode_cbor(&ciborium::Value::Map(vec![(
            ciborium::Value::Text("k".into()),
            ciborium::Value::Text(s),
        )])));
    }
    let corrupt_after_idx = cbor_dict_vals.len() as u16;
    cbor_dict_vals.push(corrupt_cbor); // dict idx 2101 (after sparse cap)

    // Repeat the 300 glob-matching entries and both corrupt entries to exercise both cached hits
    // and direct-evaluation fallback; visit all 2100 valid entries once to exceed the sparse cap.
    let mut cbor_keys: Vec<u16> = Vec::new();
    cbor_keys.push(0); // row 0: corrupt (first)
    cbor_keys.push(0); // row 1: corrupt (cached)
    for i in 1..=(num_distinct as u16) {
        cbor_keys.push(i);
    }
    for i in 1..=(num_distinct as u16) {
        cbor_keys.push(i);
    }
    for i in (num_distinct as u16 + 1)..=(total_cbor_valid as u16) {
        cbor_keys.push(i);
    }
    let corrupt_row_a = cbor_keys.len() as u32;
    cbor_keys.push(corrupt_after_idx);
    let corrupt_row_b = cbor_keys.len() as u32;
    cbor_keys.push(corrupt_after_idx);

    let cbor_rows = cbor_keys.len();
    let ser_col: ArrayRef = Arc::new(DictionaryArray::<UInt16Type>::new(
        UInt16Array::from(cbor_keys),
        Arc::new(BinaryArray::from(
            cbor_dict_vals.iter().map(Vec::as_slice).collect::<Vec<_>>(),
        )),
    ));
    let body_struct = StructArray::new(
        vec![
            Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
            Arc::new(Field::new(
                consts::ATTRIBUTE_SER,
                ser_col.data_type().clone(),
                true,
            )),
        ]
        .into(),
        vec![
            Arc::new(UInt8Array::from(vec![
                AttributeValueType::Map as u8;
                cbor_rows
            ])),
            ser_col,
        ],
        None,
    );
    let cbor_root = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            consts::BODY,
            body_struct.data_type().clone(),
            false,
        )])),
        vec![Arc::new(body_struct)],
    )
    .unwrap();
    let mut cbor_batch = OtapArrowRecords::Logs(Logs::default());
    cbor_batch.set(ArrowPayloadType::Logs, cbor_root).unwrap();

    let mut cbor_policies: Vec<Policy> = (0..num_preds)
        .map(|p| {
            Policy::log_filter(
                format!("keep_cbor_{p}"),
                vec![LogMatcher {
                    field: LogFieldSelector::BodyField(AttributePath::single("k")),
                    predicate: Predicate::Glob(format!("{}*", &shared_prefix[..=p])),
                    negate: false,
                }],
                Action::Keep,
            )
        })
        .collect();
    cbor_policies.push(Policy::log_filter(
        "drop_cbor_not_prefix",
        vec![LogMatcher {
            field: LogFieldSelector::BodyField(AttributePath::single("k")),
            predicate: Predicate::Glob("a*".into()),
            negate: true,
        }],
        Action::Drop,
    ));
    let cbor_eng = compile_engine(&cbor_policies);
    let mut cbor_stats = cbor_eng.new_match_stats();
    let cbor_kept = cbor_eng
        .evaluate_filter(&cbor_batch, &mut scratch, Some(&mut cbor_stats))
        .unwrap();
    // Kept: corrupt rows 0, 1, all 600 matching rows (2..602), and post-cap corrupt rows a, b.
    assert!(cbor_kept.contains(0));
    assert!(cbor_kept.contains(1));
    assert!(cbor_kept.contains(corrupt_row_a));
    assert!(cbor_kept.contains(corrupt_row_b));
    assert_eq!(cbor_kept.len(), (num_distinct * 2 + 4) as u64);
    for c in &cbor_stats.counts()[..num_preds] {
        assert_eq!(c.hits, (num_distinct * 2) as u64);
        assert_eq!(c.misses, 0);
    }
    assert_eq!(
        cbor_stats.counts()[num_preds],
        PolicyMatchCount {
            hits: (total_cbor_valid - num_distinct) as u64,
            misses: 0,
        }
    );
}

/// Scenario: Evaluate positive and negated `LogAttribute`, `ResourceAttribute`, and `ScopeAttribute` policies against a zero-column `Logs` batch with an explicit non-zero row count (`num_rows = 3`).
/// Guarantees: Transport-optimized ID decoding succeeds without panicking, positive attribute policies keep all 3 rows with `num_rows() == 3` intact, and negated attribute policies drop all 3 rows with accurate `PolicyMatchStats`.
#[test]
fn test_zero_column_non_empty_logs_batch_with_attribute_policies() {
    let options = RecordBatchOptions::new().with_row_count(Some(3));
    let root_rb =
        RecordBatch::try_new_with_options(Arc::new(Schema::empty()), vec![], &options).unwrap();
    let mut batch = OtapArrowRecords::Logs(Logs::default());
    batch.set(ArrowPayloadType::Logs, root_rb).unwrap();

    for selector in [
        LogFieldSelector::LogAttribute(AttributePath::single("env")),
        LogFieldSelector::ResourceAttribute(AttributePath::single("service.name")),
        LogFieldSelector::ScopeAttribute(AttributePath::single("tier")),
    ] {
        let pos_engine = compile_engine(&[Policy::log_filter(
            "drop_attr_present",
            vec![LogMatcher {
                field: selector.clone(),
                predicate: Predicate::Exists,
                negate: false,
            }],
            Action::Drop,
        )]);
        let mut scratch = EvaluationScratch::new();
        let mut pos_stats = pos_engine.new_match_stats();
        let pos_sel = pos_engine
            .evaluate_filter(&batch, &mut scratch, Some(&mut pos_stats))
            .unwrap();
        assert_eq!(pos_sel.iter().collect::<Vec<_>>(), vec![0, 1, 2]);
        assert_eq!(pos_stats.evaluated_rows(), 3);
        assert_eq!(pos_stats.counts(), &[PolicyMatchCount::default()]);

        let pos_out = pos_engine.evaluate(&batch, &mut scratch, None).unwrap();
        assert_eq!(pos_out.kept_rows, 3);
        assert_eq!(pos_out.dropped_rows, 0);
        assert_eq!(
            pos_out
                .records
                .unwrap()
                .get(ArrowPayloadType::Logs)
                .unwrap()
                .num_rows(),
            3
        );

        let neg_engine = compile_engine(&[Policy::log_filter(
            "drop_attr_absent",
            vec![LogMatcher {
                field: selector,
                predicate: Predicate::Exists,
                negate: true,
            }],
            Action::Drop,
        )]);
        let mut neg_stats = neg_engine.new_match_stats();
        let neg_out = neg_engine
            .evaluate(&batch, &mut scratch, Some(&mut neg_stats))
            .unwrap();
        assert!(neg_out.records.is_none());
        assert_eq!(neg_out.kept_rows, 0);
        assert_eq!(neg_out.dropped_rows, 3);
        assert_eq!(neg_stats.evaluated_rows(), 3);
        assert_eq!(
            neg_stats.counts(),
            &[PolicyMatchCount { hits: 3, misses: 0 }]
        );
    }
}

/// Scenario: Evaluate policies reading a `logs.body` `StructArray` missing its required `type` column (under both negated and positive `Body Exists`, `BodyField`, and an unrelated `SeverityText` rule), check `evaluate_filter` stats atomicity when `keep` matches before `drop` reads the malformed body, and call `evaluate_attr_table` on attribute batches missing `type` or holding a mistyped `str` column.
/// Guarantees: Invalid OTAP `AnyValue` layouts return `Err(PolicyError::Evaluation)` instead of matching negated rules as absent, `evaluate_filter` leaves caller `PolicyMatchStats` unchanged on error, and unrelated policies that do not read the malformed field continue to succeed.
#[test]
fn test_malformed_anyval_schema_returns_evaluation_error() {
    let bad_body = StructArray::new(
        vec![Arc::new(Field::new(
            consts::ATTRIBUTE_STR,
            DataType::Utf8,
            true,
        ))]
        .into(),
        vec![Arc::new(StringArray::from(vec!["hello", "world"]))],
        None,
    );
    let bad_root = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::BODY, bad_body.data_type().clone(), true),
            Field::new(consts::SEVERITY_TEXT, DataType::Utf8, false),
        ])),
        vec![
            Arc::new(bad_body),
            Arc::new(StringArray::from(vec!["INFO", "DEBUG"])),
        ],
    )
    .unwrap();
    let mut bad_batch = OtapArrowRecords::Logs(Logs::default());
    bad_batch.set(ArrowPayloadType::Logs, bad_root).unwrap();

    let mut scratch = EvaluationScratch::new();

    for (id, field, negate) in [
        (
            "drop_missing_body",
            LogFieldSelector::RecordField(LogRecordField::Body),
            true,
        ),
        (
            "drop_present_body",
            LogFieldSelector::RecordField(LogRecordField::Body),
            false,
        ),
        (
            "drop_missing_body_field",
            LogFieldSelector::BodyField(AttributePath::single("k")),
            true,
        ),
    ] {
        let engine = compile_engine(&[Policy::log_filter(
            id,
            vec![LogMatcher {
                field,
                predicate: Predicate::Exists,
                negate,
            }],
            Action::Drop,
        )]);
        assert!(matches!(
            engine.evaluate_filter(&bad_batch, &mut scratch, None),
            Err(PolicyError::Evaluation(_))
        ));
        assert!(matches!(
            engine.evaluate(&bad_batch, &mut scratch, None),
            Err(PolicyError::Evaluation(_))
        ));
    }

    // Unrelated policy does not inspect `body` and succeeds.
    let unrelated = compile_engine(&[Policy::log_filter(
        "drop_debug",
        vec![LogMatcher {
            field: LogFieldSelector::RecordField(LogRecordField::SeverityText),
            predicate: Predicate::Equals(ScalarValue::String("DEBUG".into())),
            negate: false,
        }],
        Action::Drop,
    )]);
    assert_eq!(
        unrelated
            .evaluate_filter(&bad_batch, &mut scratch, None)
            .unwrap()
            .iter()
            .collect::<Vec<_>>(),
        vec![0]
    );

    // `evaluate_filter` leaves caller stats unchanged when `keep` succeeds on `severity_text`
    // and `drop` subsequently fails reading malformed `body`.
    let keep_and_bad_drop = compile_engine(&[
        Policy::log_filter(
            "keep_info",
            vec![LogMatcher {
                field: LogFieldSelector::RecordField(LogRecordField::SeverityText),
                predicate: Predicate::Equals(ScalarValue::String("INFO".into())),
                negate: false,
            }],
            Action::Keep,
        ),
        Policy::log_filter(
            "drop_missing_body",
            vec![LogMatcher {
                field: LogFieldSelector::RecordField(LogRecordField::Body),
                predicate: Predicate::Exists,
                negate: true,
            }],
            Action::Drop,
        ),
    ]);
    let valid_batch = build_custom_test_batch(
        vec![Some("ok")],
        vec![9],
        vec!["INFO"],
        vec![[0u8; 16]],
        vec![[0u8; 8]],
        vec![],
        vec![],
    );
    let mut stats = keep_and_bad_drop.new_match_stats();
    let _ = keep_and_bad_drop
        .evaluate_filter(&valid_batch, &mut scratch, Some(&mut stats))
        .unwrap();
    let snapshot = stats.clone();
    assert!(matches!(
        keep_and_bad_drop.evaluate_filter(&bad_batch, &mut scratch, Some(&mut stats)),
        Err(PolicyError::Evaluation(_))
    ));
    assert_eq!(stats, snapshot);

    // Malformed attribute batches (`AnyValColumns::from_attr_batch`): missing `type` and mistyped `str`.
    let compiled = compile_policies(&[Policy::log_filter(
        "drop_missing_attr",
        vec![LogMatcher {
            field: LogFieldSelector::LogAttribute(AttributePath::single("k")),
            predicate: Predicate::Exists,
            negate: true,
        }],
        Action::Drop,
    )])
    .unwrap();
    let plan = &compiled.drop_plan;

    let missing_type_attr = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ])),
        vec![
            Arc::new(UInt16Array::from(vec![0u16])),
            Arc::new(StringArray::from(vec!["k"])),
            Arc::new(StringArray::from(vec!["v"])),
        ],
    )
    .unwrap();
    let mistyped_str_attr = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Int64, true),
        ])),
        vec![
            Arc::new(UInt16Array::from(vec![0u16])),
            Arc::new(StringArray::from(vec!["k"])),
            Arc::new(UInt8Array::from(vec![AttributeValueType::Str as u8])),
            Arc::new(Int64Array::from(vec![42i64])),
        ],
    )
    .unwrap();

    for bad_attr_rb in [missing_type_attr, mistyped_str_attr] {
        let mut scratches = Vec::new();
        scratches.resize_with(plan.field_evaluators.len(), StringScanScratch::default);
        let mut pool = BitsetBufferPool::default();
        let mut bitmaps = vec![DenseBitset::new(); plan.num_predicates];
        let mut errors = vec![DenseBitset::new(); plan.num_predicates];
        let res = evaluate_attr_table(
            plan,
            &bad_attr_rb,
            &plan.log_attr_evaluators,
            1,
            &mut scratches,
            &mut pool,
            |pid| Some(u32::from(pid)),
            &mut bitmaps,
            &mut errors,
        );
        assert!(matches!(res, Err(PolicyError::Evaluation(_))));
    }
}
