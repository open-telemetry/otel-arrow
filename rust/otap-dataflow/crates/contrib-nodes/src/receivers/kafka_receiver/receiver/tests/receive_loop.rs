// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Receive-loop integration tests: end-to-end consume and topic routing per signal and encoding.

use super::*;

/// Scenario: Kafka documents with and without a matching resource header cross a topic boundary with different subscriber selectors.
/// Guarantees: Both deliveries retain the publisher's two selected events; only the header-bearing delivery gains a resource attribute.
#[tokio::test(flavor = "local")]
async fn test_kafka_receiver_json_selection_survives_topic_boundary() {
    use otel_arrow_dfe_config::{TopicName, codecs::CodecsConfig, node::NodeUserConfig};
    use otel_arrow_dfe_core_nodes::exporters::topic_exporter::{
        TOPIC_EXPORTER, TOPIC_EXPORTER_URN,
    };
    use otel_arrow_dfe_engine::{
        config::ExporterConfig,
        control::{
            Controllable, NodeControlMsg, pipeline_completion_msg_channel, runtime_ctrl_msg_channel,
        },
        local::message::LocalReceiver,
        message::Receiver as PDataReceiver,
        node::NodeWithPDataReceiver,
        runtime_services::PipelineRuntimeServices,
        testing::{create_not_send_channel, exporter::create_test_pipeline_context, test_node},
        topic::{
            RecvItem, SubscriberOptions, SubscriptionMode, TopicBroadcastAckMode,
            TopicBroadcastOnLagPolicy, TopicBroker, TopicOptions, TopicSet,
        },
    };
    use otel_arrow_dfe_telemetry::reporter::MetricsReporter;

    const TOPIC: &str = "test-json-topic-selection";
    with_cluster(KafkaTestCluster::builder().topic(TOPIC), |cluster| async move {
        let services = |records_path| {
            let config: CodecsConfig = serde_json::from_value(serde_json::json!({
                "bindings": {"syslog-in-json": {
                    "implementation": "otel.syslog_cef_json",
                    "options": {"records_path": records_path}
                }}
            })).unwrap();
            PipelineRuntimeServices::new(CodecsConfig::resolve([&config])).unwrap()
        };
        let publisher_services = services("$.events[*]");
        let subscriber_services = services("$");
        let cfg = KafkaReceiverConfig::try_from(
            KafkaReceiverConfigBuilder::new(cluster.bootstrap_servers(), "json-topic-group", "json-topic-client")
                .with_logs(SignalConfig::new(vec![TOPIC.to_owned()]).with_encoding(MessageFormat::SyslogInJson))
                .with_auto_offset_reset(AutoOffsetReset::Earliest)
                .with_commit(CommitConfig { mode: ConfigCommitMode::Auto, interval_ms: None })
                .with_resource_attrs_from_headers(HashMap::from([(
                    "x-source".to_owned(),
                    HeaderExtraction { key: "source".to_owned(), value_type: AttributeValueType::String },
                )])),
        ).unwrap();
        let mut receiver = KafkaReceiverHarness::start_with_services(
            cfg, receiver_context(create_test_pipeline_context(), None), publisher_services.clone(),
        );
        let broker = TopicBroker::<OtapPdata>::new();
        let topic_name = TopicName::parse("selected-events").unwrap();
        let handle = broker.create_in_memory_topic(topic_name.clone(), TopicOptions::Mixed {
            balanced_capacity: 8,
            broadcast_capacity: 8,
            on_lag: TopicBroadcastOnLagPolicy::DropOldest,
            ack_mode: TopicBroadcastAckMode::First,
        }).unwrap();
        let mut subscriber = handle.subscribe(
            SubscriptionMode::Balanced { group: "selected-workers".into() },
            SubscriberOptions::default(),
        ).unwrap();
        let topic_set = TopicSet::new("json-publisher");
        _ = topic_set.insert(topic_name, handle);
        let mut exporter_context = create_test_pipeline_context();
        exporter_context.set_topic_set(topic_set);
        let node = test_node("topic_exporter");
        let mut user_config = NodeUserConfig::new_exporter_config(TOPIC_EXPORTER_URN);
        user_config.config = serde_json::json!({"topic": "selected-events", "queue_on_full": "block"});
        let mut exporter = (TOPIC_EXPORTER.create)(
            exporter_context, node.clone(), Arc::new(user_config), &ExporterConfig::new("topic_exporter"),
            &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
        ).unwrap();
        let (input_tx, input_rx) = create_not_send_channel::<OtapPdata>(8);
        exporter.set_pdata_receiver(node, PDataReceiver::Local(LocalReceiver::mpsc(input_rx))).unwrap();
        let control = exporter.control_sender();
        let (runtime_tx, _runtime_rx) = runtime_ctrl_msg_channel::<OtapPdata>(32);
        let (completion_tx, _completion_rx) = pipeline_completion_msg_channel::<OtapPdata>(32);
        let (_metrics_rx, metrics) = MetricsReporter::create_new_and_receiver(64);
        let task = tokio::task::spawn_local(async move {
            exporter.start(runtime_tx, completion_tx, metrics, Interests::empty(), publisher_services).await
        });
        let input = br#"{
            "message":"<14>1 2026-11-04T12:00:00Z host app - - - summary",
            "events":[
                {"message":"<14>1 2026-11-04T12:00:01Z host app - - - first"},
                {"message":"<14>1 2026-11-04T12:00:02Z host app - - - second"}
            ]
        }"#;
        let producer = cluster.producer().build();
        for has_header in [false, true] {
            let record = SendRecord::new(TOPIC, input).partition(0);
            let record = if has_header { record.header("x-source", b"source-a") } else { record };
            producer.send_full(record).await.unwrap();
            let ingress = receiver.recv_pdata().await;
            assert_eq!(ingress.payload_ref().otap_ref().is_some(), has_header);
            input_tx.send(ingress).unwrap();
            let RecvItem::Message(envelope) = tokio::time::timeout(Duration::from_secs(30), subscriber.recv())
                .await.expect("selected events must reach the topic subscriber").unwrap()
            else { panic!("expected topic delivery"); };
            assert!(envelope.payload.payload_ref().otap_ref().is_some(),
                "selection must be finalized by the publisher, not reinterpreted by the subscriber");
            let records = envelope.payload.payload_ref().clone()
                .try_into_otap_cooperative(subscriber_services.codecs(), tokio::task::yield_now).await.unwrap();
            let mut decoded = OtapPdata::new_default(records.into());
            let proto = take_otlp_proto(&mut decoded);
            let request = ExportLogsServiceRequest::decode(proto.as_bytes()).unwrap();
            let logs: Vec<_> = request.resource_logs.iter().flat_map(|resource| &resource.scope_logs)
                .flat_map(|scope| &scope.log_records).collect();
            let messages: Vec<_> = logs.iter().map(|record| {
                let value = record.attributes.iter().find(|attr| attr.key == "syslog.message").unwrap()
                    .value.as_ref().unwrap().value.as_ref().unwrap();
                let any_value::Value::StringValue(message) = value else { panic!("expected string message"); };
                message.as_str()
            }).collect();
            assert_eq!(messages, ["first", "second"]);
            assert_eq!(request.resource_logs.iter().filter_map(|resource| resource.resource.as_ref())
                .flat_map(|resource| &resource.attributes).any(|attr|
                    attr.key == "source" && matches!(attr.value.as_ref().and_then(|v| v.value.as_ref()),
                        Some(any_value::Value::StringValue(value)) if value == "source-a")), has_header);
        }
        shutdown_receiver(receiver).await;
        control.send(NodeControlMsg::Shutdown {
            deadline: Instant::now() + Duration::from_secs(30),
            reason: "test shutdown".to_owned(),
        }).await.unwrap();
        assert!(task.await.unwrap().is_ok(), "topic exporter must stop cleanly");
    }).await;
}

/// Scenario: One manually committed Kafka message contains multiple JSON-selected syslog records.
/// Guarantees: Configured array selection produces one ordered batch and its single acknowledgement advances exactly one offset.
#[tokio::test(flavor = "local")]
async fn test_kafka_receiver_json_array_is_one_delivery() {
    use otel_arrow_dfe_config::codecs::CodecsConfig;
    use otel_arrow_dfe_pdata_codec::CodecServiceBuilder;

    const TOPIC: &str = "test-logs-json-array";
    const GROUP: &str = "json-array-group";
    with_cluster(
        KafkaTestCluster::builder().topic(TOPIC),
        |cluster| async move {
            let declaration: CodecsConfig = serde_json::from_value(serde_json::json!({
                "configurations": {"json_logs": {
                    "implementation": "otel.syslog_cef_json",
                    "options": {"records_path": "$.events[*]"}
                }},
                "bindings": {"syslog-in-json": {"configuration": "json_logs"}}
            }))
            .unwrap();
            let codecs = CodecServiceBuilder::from_global_registry()
                .unwrap()
                .with_configuration(CodecsConfig::resolve([&declaration]))
                .build()
                .unwrap();
            let input = br#"{"events":[
            {"message":"<14>1 2026-11-04T12:00:00Z host app - - - first"},
            {"message":"<14>1 2026-11-04T12:00:01Z host app - - - second"}
        ]}"#;
            cluster
                .producer()
                .build()
                .send_full(SendRecord::new(TOPIC, input).partition(0))
                .await
                .expect("send JSON array");
            let cfg = KafkaReceiverConfig::try_from(
                KafkaReceiverConfigBuilder::new(cluster.bootstrap_servers(), GROUP, "json-client")
                    .with_logs(
                        SignalConfig::new(vec![TOPIC.to_owned()])
                            .with_encoding(MessageFormat::SyslogInJson),
                    )
                    .with_auto_offset_reset(AutoOffsetReset::Earliest)
                    .with_isolation_level(IsolationLevel::ReadUncommitted)
                    .with_commit(CommitConfig {
                        mode: ConfigCommitMode::Manual,
                        interval_ms: None,
                    }),
            )
            .unwrap();
            let mut receiver = KafkaReceiverHarness::start(&cluster, cfg);
            let pdata = receiver.recv_pdata().await;
            assert_eq!(pdata.payload_ref().encoded_bytes().unwrap().as_ref(), input);
            let records = pdata.payload_ref().clone().try_into_otap(&codecs).unwrap();
            let mut decoded = OtapPdata::new(Context::default(), records.into());
            let proto = take_otlp_proto(&mut decoded);
            let request = ExportLogsServiceRequest::decode(proto.as_bytes()).unwrap();
            let messages: Vec<_> = request
                .resource_logs
                .iter()
                .flat_map(|resource| &resource.scope_logs)
                .flat_map(|scope| &scope.log_records)
                .map(|record| {
                    record
                        .attributes
                        .iter()
                        .find(|attribute| attribute.key == "syslog.message")
                        .expect("parsed syslog message attribute")
                        .value
                        .as_ref()
                        .and_then(|value| value.value.as_ref())
                        .unwrap()
                })
                .collect();
            assert_eq!(
                messages,
                [
                    &any_value::Value::StringValue("first".into()),
                    &any_value::Value::StringValue("second".into()),
                ]
            );
            receiver.wait_for_control_barrier().await;
            assert_eq!(
                probe_committed_offset(cluster.bootstrap_servers(), GROUP, TOPIC),
                None
            );
            receiver.ack(pdata);
            receiver.wait_for_control_barrier().await;
            assert!(
                poll_committed_offset(
                    cluster.bootstrap_servers(),
                    GROUP,
                    TOPIC,
                    1,
                    Duration::from_secs(30),
                    Duration::from_millis(50)
                )
                .await,
                "the document's acknowledgement must commit Kafka offset 1"
            );
            assert_eq!(
                probe_committed_offset(cluster.bootstrap_servers(), GROUP, TOPIC),
                Some(1)
            );
            shutdown_receiver(receiver).await;
        },
    )
    .await;
}

/// Scenario: Identical documents arrive on a plaintext topic with a specialized header, a generic json header, or no header.
/// Guarantees: Only syslog_in_json enables lazy syslog decoding; generic json and absent headers retain plaintext bodies.
#[tokio::test(flavor = "local")]
async fn test_kafka_receiver_json_header_preserves_plaintext_default() {
    const TOPIC: &str = "test-logs-json-override";
    with_cluster(
        KafkaTestCluster::builder().topic(TOPIC),
        |cluster| async move {
            let producer = cluster.producer().build();
            let input = br#"{"message":"<34>Oct 11 22:14:15 mymachine su: login failed"}"#;
            producer
                .send_full(
                    SendRecord::new(TOPIC, input)
                        .partition(0)
                        .header("MessageFormat", b"syslog_in_json"),
                )
                .await
                .expect("send JSON override");
            producer
                .send_full(
                    SendRecord::new(TOPIC, input)
                        .partition(0)
                        .header("MessageFormat", b"json"),
                )
                .await
                .expect("send generic JSON header");
            producer
                .send_full(SendRecord::new(TOPIC, input).partition(0))
                .await
                .expect("send plaintext document");
            let cfg = KafkaReceiverConfig::try_from(
                KafkaReceiverConfigBuilder::new(
                    cluster.bootstrap_servers(),
                    "json-override-group",
                    "json-client",
                )
                .with_logs(
                    SignalConfig::new(vec![TOPIC.to_owned()])
                        .with_encoding(MessageFormat::Plaintext),
                )
                .with_auto_offset_reset(AutoOffsetReset::Earliest)
                .with_commit(CommitConfig {
                    mode: ConfigCommitMode::Auto,
                    interval_ms: None,
                }),
            )
            .unwrap();
            let mut receiver = KafkaReceiverHarness::start(&cluster, cfg);
            for expected_json in [true, false, false] {
                let mut pdata = receiver.recv_pdata().await;
                let receipt_time = pdata
                    .payload_ref()
                    .encoded_view()
                    .and_then(|view| view.decode_context().observed_time_unix_nano());
                if expected_json {
                    let view = pdata
                        .payload_ref()
                        .encoded_view()
                        .expect("JSON stays encoded at ingress");
                    assert_eq!(view.encoding(), &SYSLOG_IN_JSON_ENCODING);
                    assert_eq!(view.bytes(), input);
                    assert!(view.decode_context().received_local_year().is_some());
                    assert!(view.decode_context().observed_time_unix_nano().is_some());
                    assert_eq!(pdata.payload_ref().known_item_count(), None);
                } else {
                    assert!(
                        pdata.payload_ref().otap_ref().is_some(),
                        "plaintext remains eager"
                    );
                }
                let proto = take_otlp_proto(&mut pdata);
                let request = ExportLogsServiceRequest::decode(proto.as_bytes()).unwrap();
                let records = &request.resource_logs[0].scope_logs[0].log_records;
                assert_eq!(records.len(), 1);
                let value = if expected_json {
                    assert_eq!(
                        records[0].observed_time_unix_nano,
                        receipt_time.unwrap() as u64
                    );
                    records[0]
                        .attributes
                        .iter()
                        .find(|attribute| attribute.key == "syslog.content")
                        .expect("parsed syslog message attribute")
                        .value
                        .as_ref()
                } else {
                    records[0].body.as_ref()
                };
                let expected = if expected_json {
                    b"login failed".as_slice()
                } else {
                    input.as_slice()
                };
                assert!(matches!(
                    value.and_then(|value| value.value.as_ref()),
                    Some(any_value::Value::StringValue(body)) if body.as_bytes() == expected
                ));
            }
            shutdown_receiver(receiver).await;
        },
    )
    .await;
}

/// Scenario: JSON is the topic default and a configured Kafka header supplies a resource attribute.
/// Guarantees: Matching headers materialize through the JSON codec and preserve both parsed log fields and resource metadata.
#[tokio::test(flavor = "local")]
async fn test_kafka_receiver_json_default_with_resource_headers() {
    const TOPIC: &str = "test-logs-json-headers";
    with_cluster(
        KafkaTestCluster::builder().topic(TOPIC),
        |cluster| async move {
            let producer = cluster.producer().build();
            let input = br#"{"message":"CEF:0|Vendor|Product|1.0|100|Event|5|src=10.0.0.1"}"#;
            producer
                .send_full(SendRecord::new(TOPIC, input).header("x-source", b"source-a"))
                .await
                .expect("send JSON with resource header");
            let cfg = KafkaReceiverConfig::try_from(
                KafkaReceiverConfigBuilder::new(
                    cluster.bootstrap_servers(),
                    "json-headers-group",
                    "json-client",
                )
                .with_logs(
                    SignalConfig::new(vec![TOPIC.to_owned()])
                        .with_encoding(MessageFormat::SyslogInJson),
                )
                .with_auto_offset_reset(AutoOffsetReset::Earliest)
                .with_commit(CommitConfig {
                    mode: ConfigCommitMode::Auto,
                    interval_ms: None,
                })
                .with_resource_attrs_from_headers(HashMap::from([(
                    "x-source".to_owned(),
                    HeaderExtraction {
                        key: "source".to_owned(),
                        value_type: AttributeValueType::String,
                    },
                )])),
            )
            .unwrap();
            let mut receiver = KafkaReceiverHarness::start(&cluster, cfg);
            let mut pdata = receiver.recv_pdata().await;
            assert!(
                pdata.payload_ref().otap_ref().is_some(),
                "header mutation materializes JSON"
            );
            let proto = take_otlp_proto(&mut pdata);
            let request = ExportLogsServiceRequest::decode(proto.as_bytes()).unwrap();
            let resource = &request.resource_logs[0];
            assert!(
                resource
                    .resource
                    .as_ref()
                    .unwrap()
                    .attributes
                    .iter()
                    .any(|attribute| {
                        attribute.key == "source"
                            && matches!(attribute.value.as_ref().and_then(|v| v.value.as_ref()),
                    Some(any_value::Value::StringValue(value)) if value == "source-a")
                    })
            );
            let records = &resource.scope_logs[0].log_records;
            assert_eq!(records.len(), 1);
            assert!(records[0].attributes.iter().any(|attribute| {
                attribute.key == "cef.device_vendor"
                    && matches!(attribute.value.as_ref().and_then(|v| v.value.as_ref()),
                    Some(any_value::Value::StringValue(value)) if value == "Vendor")
            }));
            shutdown_receiver(receiver).await;
        },
    )
    .await;
}

/// Scenario: (routing and payload correctness) OTLP-proto trace records produced to a Kafka topic are consumed
/// by an auto-commit receiver.
/// Guarantees: each delivered pdata decodes to an `ExportTracesRequest` whose
/// bytes are byte-for-byte identical to what was produced (lossless round-trip).
#[tokio::test(flavor = "local")]
async fn test_kafka_receiver_traces() {
    const TOPIC: &str = "test-traces-proto";
    with_cluster(
        KafkaTestCluster::builder().topic(TOPIC),
        |cluster| async move {
            let producer = cluster.producer().build();

            let bytes = encoded_trace_fixture();

            produce_records(&producer, TOPIC, 3, "test-key", &bytes).await;

            let cfg = auto_config(
                cluster.bootstrap_servers(),
                &[TOPIC],
                &[],
                &[],
                MessageFormat::OtlpProto,
                HashMap::new(),
            );
            let mut receiver = KafkaReceiverHarness::start(&cluster, cfg);

            for _ in 0..3 {
                let mut pdata = receiver.recv_pdata().await;
                let proto = take_otlp_proto(&mut pdata);
                assert!(matches!(proto, OtlpProtoBytes::ExportTracesRequest(_)));
                assert_eq!(proto.as_bytes(), &bytes);
            }

            shutdown_receiver(receiver).await;
        },
    )
    .await;
}

/// Scenario: (routing and payload correctness) OTLP-proto log records produced to a Kafka topic are consumed
/// by an auto-commit receiver.
/// Guarantees: each delivered pdata decodes to an `ExportLogsRequest` whose
/// bytes are byte-for-byte identical to what was produced.
#[tokio::test(flavor = "local")]
async fn test_kafka_receiver_logs() {
    const TOPIC: &str = "test-logs-proto";
    with_cluster(
        KafkaTestCluster::builder().topic(TOPIC),
        |cluster| async move {
            let producer = cluster.producer().build();

            let req = create_logs_service_request();
            let mut bytes = vec![];
            req.encode(&mut bytes).expect("encode");

            produce_records(&producer, TOPIC, 3, "test-key", &bytes).await;

            let cfg = auto_config(
                cluster.bootstrap_servers(),
                &[],
                &[],
                &[TOPIC],
                MessageFormat::OtlpProto,
                HashMap::new(),
            );
            let mut receiver = KafkaReceiverHarness::start(&cluster, cfg);

            for _ in 0..3 {
                let mut pdata = receiver.recv_pdata().await;
                let proto = take_otlp_proto(&mut pdata);
                assert!(matches!(proto, OtlpProtoBytes::ExportLogsRequest(_)));
                assert_eq!(proto.as_bytes(), &bytes);
            }

            shutdown_receiver(receiver).await;
        },
    )
    .await;
}

/// Scenario: A Kafka log record carries a UTF-8 JSON document and a
/// `MessageFormat: plaintext` header that overrides the OTLP default.
/// Guarantees: The end-to-end receiver emits one OTLP log record whose body is the
/// complete original document.
#[tokio::test(flavor = "local")]
async fn test_kafka_receiver_plaintext_log_header_override() {
    const TOPIC: &str = "test-logs-plaintext";
    with_cluster(
        KafkaTestCluster::builder().topic(TOPIC),
        |cluster| async move {
            let producer = cluster.producer().build();
            let input = br#"{ "message": "Hello world", "level": "Info" }"#;
            producer
                .send_full(
                    SendRecord::new(TOPIC, input)
                        .key(b"plaintext-key")
                        .header("MessageFormat", MSG_FORMAT_PLAINTEXT),
                )
                .await
                .expect("send plaintext record");

            let cfg = auto_config(
                cluster.bootstrap_servers(),
                &[],
                &[],
                &[TOPIC],
                MessageFormat::OtlpProto,
                HashMap::new(),
            );
            let mut receiver = KafkaReceiverHarness::start(&cluster, cfg);
            let mut pdata = receiver.recv_pdata().await;
            let proto = take_otlp_proto(&mut pdata);
            let request =
                ExportLogsServiceRequest::decode(proto.as_bytes()).expect("decode OTLP logs");
            let records = &request.resource_logs[0].scope_logs[0].log_records;

            assert_eq!(records.len(), 1);
            assert!(matches!(
                records[0].body.as_ref().and_then(|body| body.value.as_ref()),
                Some(any_value::Value::StringValue(body)) if body.as_bytes() == input
            ));

            shutdown_receiver(receiver).await;
        },
    )
    .await;
}

/// Scenario: (routing and payload correctness) OTLP-proto metric records produced to a Kafka topic are consumed
/// by an auto-commit receiver.
/// Guarantees: each delivered pdata decodes to an `ExportMetricsRequest` whose
/// bytes are byte-for-byte identical to what was produced.
#[tokio::test(flavor = "local")]
async fn test_kafka_receiver_metrics() {
    const TOPIC: &str = "test-metrics-proto";
    with_cluster(
        KafkaTestCluster::builder().topic(TOPIC),
        |cluster| async move {
            let producer = cluster.producer().build();

            let req = create_metrics_service_request();
            let mut bytes = vec![];
            req.encode(&mut bytes).expect("encode");

            produce_records(&producer, TOPIC, 3, "test-key", &bytes).await;

            let cfg = auto_config(
                cluster.bootstrap_servers(),
                &[],
                &[TOPIC],
                &[],
                MessageFormat::OtlpProto,
                HashMap::new(),
            );
            let mut receiver = KafkaReceiverHarness::start(&cluster, cfg);

            for _ in 0..3 {
                let mut pdata = receiver.recv_pdata().await;
                let proto = take_otlp_proto(&mut pdata);
                assert!(matches!(proto, OtlpProtoBytes::ExportMetricsRequest(_)));
                assert_eq!(proto.as_bytes(), &bytes);
            }

            shutdown_receiver(receiver).await;
        },
    )
    .await;
}

/// Scenario: (routing and payload correctness) OTAP-Arrow trace records produced to a Kafka topic are consumed
/// by an auto-commit receiver configured for the OTAP format.
/// Guarantees: each delivered pdata is an `OtapArrowRecords::Traces` payload.
#[tokio::test(flavor = "local")]
async fn test_kafka_receiver_traces_otap() {
    const TOPIC: &str = "test-traces-otap";
    with_cluster(
        KafkaTestCluster::builder().topic(TOPIC),
        |cluster| async move {
            let producer = cluster.producer().build();

            let bytes = create_traces_with_spans_otap_bytes();

            produce_records(&producer, TOPIC, 3, "test-key", &bytes).await;

            let cfg = auto_config(
                cluster.bootstrap_servers(),
                &[TOPIC],
                &[],
                &[],
                MessageFormat::OtapProto,
                HashMap::new(),
            );
            let mut receiver = KafkaReceiverHarness::start(&cluster, cfg);

            for i in 0..3 {
                let mut pdata = receiver.recv_pdata().await;
                let payload: OtapPayload = pdata.take_payload();
                assert!(
                    matches!(payload.otap_ref(), Some(OtapArrowRecords::Traces(_))),
                    "Expected OtapArrowRecords::Traces for message {i}"
                );
            }

            shutdown_receiver(receiver).await;
        },
    )
    .await;
}

/// Scenario: (routing and payload correctness) OTAP-Arrow metric records produced to a Kafka topic are consumed
/// by an auto-commit receiver configured for the OTAP format.
/// Guarantees: each delivered pdata is an `OtapArrowRecords::Metrics` payload
/// equal to the produced default metrics records.
#[tokio::test(flavor = "local")]
async fn test_kafka_receiver_metrics_otap() {
    const TOPIC: &str = "test-metrics-otap";
    with_cluster(
        KafkaTestCluster::builder().topic(TOPIC),
        |cluster| async move {
            let producer = cluster.producer().build();

            let bytes = create_metrics_otap_arrow_records_bytes();

            produce_records(&producer, TOPIC, 3, "test-key", &bytes).await;

            let cfg = auto_config(
                cluster.bootstrap_servers(),
                &[],
                &[TOPIC],
                &[],
                MessageFormat::OtapProto,
                HashMap::new(),
            );
            let mut receiver = KafkaReceiverHarness::start(&cluster, cfg);

            for i in 0..3 {
                let mut pdata = receiver.recv_pdata().await;
                let payload: OtapPayload = pdata.take_payload();
                if let Some(arrow_records) = payload.otap_ref() {
                    let expected = OtapArrowRecords::Metrics(Metrics::default());
                    assert_eq!(&expected, arrow_records);
                } else {
                    panic!("Expected OtapArrowRecords::Metrics for message {i}");
                }
            }

            shutdown_receiver(receiver).await;
        },
    )
    .await;
}

/// Scenario: (routing and payload correctness) OTAP-Arrow log records produced to a Kafka topic are consumed
/// by an auto-commit receiver configured for the OTAP format.
/// Guarantees: each delivered pdata is an `OtapArrowRecords::Logs` payload
/// equal to the produced default logs records.
#[tokio::test(flavor = "local")]
async fn test_kafka_receiver_logs_otap() {
    const TOPIC: &str = "test-logs-otap";
    with_cluster(
        KafkaTestCluster::builder().topic(TOPIC),
        |cluster| async move {
            let producer = cluster.producer().build();

            let bytes = create_logs_otap_arrow_records_bytes();

            produce_records(&producer, TOPIC, 3, "test-key", &bytes).await;

            let cfg = auto_config(
                cluster.bootstrap_servers(),
                &[],
                &[],
                &[TOPIC],
                MessageFormat::OtapProto,
                HashMap::new(),
            );
            let mut receiver = KafkaReceiverHarness::start(&cluster, cfg);

            for i in 0..3 {
                let mut pdata = receiver.recv_pdata().await;
                let payload: OtapPayload = pdata.take_payload();
                if let Some(arrow_records) = payload.otap_ref() {
                    let expected = OtapArrowRecords::Logs(Logs::default());
                    assert_eq!(&expected, arrow_records);
                } else {
                    panic!("Expected OtapArrowRecords::Logs for message {i}");
                }
            }

            shutdown_receiver(receiver).await;
        },
    )
    .await;
}

/// Scenario: (routing and payload correctness) the receiver's traces signal is configured with the default
/// per-signal encoding `OtlpProto`, but a record is produced with OTAP-Arrow
/// payload bytes plus a per-message `MessageFormat: otap` Kafka header.
/// Guarantees: closes the Area 6 "per-message header override" subtask -- the
/// `MessageFormat` header overrides the per-signal `OtlpProto` default so the
/// receiver decodes the payload via the OTAP path (the delivered pdata is an
/// `OtapArrowRecords::Traces`, which is only possible if the override took
/// effect; had the header been ignored, the OTAP bytes would be mis-handled as
/// OtlpProto). Protects `detect_message_format` (`receiver.rs:115`) and its use
/// on the per-signal decode path.
#[tokio::test(flavor = "local")]
async fn test_kafka_receiver_message_format_header_overrides_signal_default() {
    const TOPIC: &str = "test-format-override";
    with_cluster(
        KafkaTestCluster::builder().topic(TOPIC),
        |cluster| async move {
            let producer = cluster.producer().build();

            // OTAP-Arrow wire bytes, but the per-signal default below is OTLP.
            let otap_bytes = create_traces_with_spans_otap_bytes();

            // Produce with the per-message MessageFormat=otap header so the
            // receiver must override its OtlpProto per-signal default.
            for i in 0..3 {
                let key = format!("override-key-{i}");
                producer
                    .send_full(
                        SendRecord::new(TOPIC, &otap_bytes)
                            .key(key.as_bytes())
                            .header("MessageFormat", MSG_FORMAT_OTAP),
                    )
                    .await
                    .expect("Failed to send message");
            }

            // Per-signal traces encoding is deliberately OtlpProto (the
            // default); only the per-message header should switch it to OTAP.
            let cfg = auto_config(
                cluster.bootstrap_servers(),
                &[TOPIC],
                &[],
                &[],
                MessageFormat::OtlpProto,
                HashMap::new(),
            );
            let mut receiver = KafkaReceiverHarness::start(&cluster, cfg);

            for i in 0..3 {
                let mut pdata = receiver.recv_pdata().await;
                let payload: OtapPayload = pdata.take_payload();
                assert!(
                    matches!(payload.otap_ref(), Some(OtapArrowRecords::Traces(_))),
                    "message {i}: MessageFormat=otap header must override the \
                         OtlpProto per-signal default and decode via the OTAP path",
                );
            }

            shutdown_receiver(receiver).await;
        },
    )
    .await;
}

/// Scenario: (routing and payload correctness) a single receiver subscribes
/// simultaneously to a distinct traces topic, metrics topic, and logs topic
/// (disjoint across signals), and one OTLP-proto record is produced to each.
/// Guarantees: each record is routed to the decoder for its own signal --
/// the traces topic yields an `ExportTracesRequest`, the metrics topic an
/// `ExportMetricsRequest`, and the logs topic an `ExportLogsRequest` -- so
/// concurrent multi-signal topic routing dispatches every topic to the
/// correct signal without cross-contamination.
#[tokio::test(flavor = "local")]
async fn multi_signal_topics_route_to_correct_decoders() {
    const TRACES_TOPIC: &str = "route-multi-traces";
    const METRICS_TOPIC: &str = "route-multi-metrics";
    const LOGS_TOPIC: &str = "route-multi-logs";
    with_cluster(
        KafkaTestCluster::builder()
            .topic(TRACES_TOPIC)
            .topic(METRICS_TOPIC)
            .topic(LOGS_TOPIC),
        |cluster| async move {
            let producer = cluster.producer().build();

            let traces_bytes = encoded_trace_fixture();
            let metrics_req = create_metrics_service_request();
            let mut metrics_bytes = vec![];
            metrics_req
                .encode(&mut metrics_bytes)
                .expect("encode metrics");
            let logs_req = create_logs_service_request();
            let mut logs_bytes = vec![];
            logs_req.encode(&mut logs_bytes).expect("encode logs");

            producer
                .send_full(SendRecord::new(TRACES_TOPIC, &traces_bytes).key(b"t"))
                .await
                .expect("send traces");
            producer
                .send_full(SendRecord::new(METRICS_TOPIC, &metrics_bytes).key(b"m"))
                .await
                .expect("send metrics");
            producer
                .send_full(SendRecord::new(LOGS_TOPIC, &logs_bytes).key(b"l"))
                .await
                .expect("send logs");

            let cfg = auto_config(
                cluster.bootstrap_servers(),
                &[TRACES_TOPIC],
                &[METRICS_TOPIC],
                &[LOGS_TOPIC],
                MessageFormat::OtlpProto,
                HashMap::new(),
            );
            let mut receiver = KafkaReceiverHarness::start(&cluster, cfg);

            // Records may arrive in any order; classify each by its decoded
            // signal type and assert all three signals are represented.
            let mut saw_traces = false;
            let mut saw_metrics = false;
            let mut saw_logs = false;
            for _ in 0..3 {
                let mut pdata = receiver.recv_pdata().await;
                let proto = take_otlp_proto(&mut pdata);
                match proto {
                    OtlpProtoBytes::ExportTracesRequest(ref b) => {
                        assert_eq!(b.as_ref(), &traces_bytes, "traces payload preserved");
                        saw_traces = true;
                    }
                    OtlpProtoBytes::ExportMetricsRequest(ref b) => {
                        assert_eq!(b.as_ref(), &metrics_bytes, "metrics payload preserved");
                        saw_metrics = true;
                    }
                    OtlpProtoBytes::ExportLogsRequest(ref b) => {
                        assert_eq!(b.as_ref(), &logs_bytes, "logs payload preserved");
                        saw_logs = true;
                    }
                }
            }
            assert!(
                saw_traces && saw_metrics && saw_logs,
                "each signal topic must route to its own decoder \
                     (traces={saw_traces}, metrics={saw_metrics}, logs={saw_logs})",
            );

            shutdown_receiver(receiver).await;
        },
    )
    .await;
}

/// Scenario: (routing and payload correctness) a receiver's traces signal is
/// configured with a single `^`-prefixed regex subscription (`^route-regex-.*`)
/// and records are produced to three independently-created broker topics
/// that all match the pattern.
/// Guarantees: the receiver consumes records from every topic matching the
/// regex subscription -- not just a literal topic name -- so pattern-based
/// subscription delivers from all matching topics.
#[tokio::test(flavor = "local")]
async fn regex_topic_subscription_consumes_all_matching_topics() {
    const TOPIC_A: &str = "route-regex-alpha";
    const TOPIC_B: &str = "route-regex-beta";
    const TOPIC_C: &str = "route-regex-gamma";
    with_cluster(
        KafkaTestCluster::builder()
            .topic(TOPIC_A)
            .topic(TOPIC_B)
            .topic(TOPIC_C),
        |cluster| async move {
            let producer = cluster.producer().build();
            let bytes = encoded_trace_fixture();
            for topic in [TOPIC_A, TOPIC_B, TOPIC_C] {
                producer
                    .send_full(SendRecord::new(topic, &bytes).key(topic.as_bytes()))
                    .await
                    .unwrap_or_else(|e| panic!("send to {topic}: {e}"));
            }

            // Single regex subscription that matches all three topics.
            let cfg = auto_config(
                cluster.bootstrap_servers(),
                &["^route-regex-.*"],
                &[],
                &[],
                MessageFormat::OtlpProto,
                HashMap::new(),
            );
            let mut receiver = KafkaReceiverHarness::start(&cluster, cfg);

            // Correlate delivered records back to their source topic via the
            // stamped calldata topic-id is not name-resolvable here, so
            // instead assert that exactly three records (one per matching
            // topic) are delivered and their payloads round-trip.
            let mut delivered = 0;
            for _ in 0..3 {
                let mut pdata = receiver.recv_pdata().await;
                let proto = take_otlp_proto(&mut pdata);
                assert!(matches!(proto, OtlpProtoBytes::ExportTracesRequest(_)));
                assert_eq!(proto.as_bytes(), &bytes, "payload preserved");
                delivered += 1;
            }
            assert_eq!(
                delivered, 3,
                "regex subscription must consume from all three matching topics",
            );
            // No fourth record exists: the pattern matched exactly the three
            // produced topics.
            assert!(
                receiver
                    .try_recv_pdata(Duration::from_secs(2))
                    .await
                    .is_none(),
                "no extra records beyond the three matching topics",
            );

            shutdown_receiver(receiver).await;
        },
    )
    .await;
}

/// Scenario: (routing and payload correctness) a manual-commit receiver
/// configured with `isolation_level: read_committed` consumes records
/// produced (non-transactionally) to its topic.
/// Guarantees: the receiver still delivers every record and commits the full
/// count under the read-committed isolation level -- so selecting
/// read-committed does not break ordinary (non-transactional) consumption.
#[tokio::test(flavor = "local")]
async fn read_committed_isolation_delivers_and_commits() {
    const TOPIC: &str = "route-readcommitted-traces";
    const RECORDS: i64 = 3;
    let group = "route-readcommitted-group";
    with_cluster(
        KafkaTestCluster::builder().topic(TOPIC),
        |cluster| async move {
            let producer = cluster.producer().build();
            let bytes = encoded_trace_fixture();
            produce_records(&producer, TOPIC, RECORDS, "rec", &bytes).await;

            let builder = manual_traces_builder(cluster.bootstrap_servers(), group, TOPIC)
                .with_isolation_level(IsolationLevel::ReadCommitted);
            let cfg = KafkaReceiverConfig::try_from(builder).expect("test config valid");
            let mut receiver = KafkaReceiverHarness::start(&cluster, cfg);

            recv_and_ack(&mut receiver, RECORDS).await;

            let brokers = cluster.bootstrap_servers().to_string();
            let committed = poll_committed_offset(
                &brokers,
                group,
                TOPIC,
                RECORDS,
                Duration::from_secs(5),
                Duration::from_millis(150),
            )
            .await;
            assert!(
                committed,
                "read_committed receiver must deliver and commit all {RECORDS} \
                     non-transactional records, got {:?}",
                probe_committed_offset(&brokers, group, TOPIC),
            );

            shutdown_receiver(receiver).await;
        },
    )
    .await;
}
