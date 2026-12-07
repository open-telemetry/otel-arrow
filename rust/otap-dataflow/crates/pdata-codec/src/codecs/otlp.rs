// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Built-in codec for uncompressed OTLP protobuf service-request messages.
//!
//! The decoder converts independently decodable logs, metrics, and traces
//! requests into native OTAP Arrow records. A best-effort implementation uses
//! borrowed protobuf views and validates only outer framing. A strict
//! implementation decodes the complete nested message with Prost before
//! conversion. The pipeline policy selects one implementation when its lazy
//! decoder instance is created.
//!
//! The encoder keeps lazy, signal-specific protobuf encoders and a shared
//! bounded scratch buffer so repeated output avoids reallocating while unused
//! signals consume no encoder state or extra buffers.

use std::sync::LazyLock;

use bytes::Bytes;
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_pdata::encode::{
    Error as OtapEncodeError, encode_logs_otap_batch, encode_metrics_otap_batch,
    encode_spans_otap_batch,
};
use otel_arrow_dfe_pdata::otap::OtapArrowRecords;
use otel_arrow_dfe_pdata::otlp::common::MAX_OTLP_SIZE_LIMIT;
use otel_arrow_dfe_pdata::otlp::logs::LogsProtoBytesEncoder;
use otel_arrow_dfe_pdata::otlp::metrics::MetricsProtoBytesEncoder;
use otel_arrow_dfe_pdata::otlp::traces::TracesProtoBytesEncoder;
use otel_arrow_dfe_pdata::otlp::{BoundedBuf, ProtoBuffer, ProtoBytesEncoder};
use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::LogsData;
use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::MetricsData;
use otel_arrow_dfe_pdata::proto::opentelemetry::trace::v1::TracesData;
use otel_arrow_dfe_pdata::views::otlp::bytes::logs::RawLogsData;
use otel_arrow_dfe_pdata::views::otlp::bytes::metrics::RawMetricsData;
use otel_arrow_dfe_pdata::views::otlp::bytes::traces::RawTraceData;
use otel_arrow_dfe_pdata::{OtapPayloadHelpers, OtlpProtoBytes, TryIntoWithOptions};
use prost::Message;

use crate::{
    BatchSettings, BatchSizer, BatchingSupport, CodecBatcherRegistration, CodecBatches, CodecError,
    CodecMetadata, CodecOperation, CodecRegistration, DecodePolicy, DecodeValidation, EncodeOutput,
    EncodePolicy, PdataBatcher, PdataDecoder, PdataEncoder, PdataEncoding, RegistryError,
    ResolvedCodec,
};

/// Stable identity of uncompressed OTLP protobuf service-request bytes.
pub const OTLP_ENCODING: PdataEncoding = PdataEncoding::OTLP;

static RESOLVED_OTLP: LazyLock<Result<ResolvedCodec, RegistryError>> = LazyLock::new(|| {
    crate::CodecRegistry::global().and_then(|registry| registry.resolve(&OTLP_ENCODING))
});

/// Returns the built-in OTLP identity after validated registry resolution.
///
/// Resolution validates all linked registrations on first use and caches the
/// result without creating a codec instance. Pipeline startup validates this
/// same immutable registry before starting nodes.
///
/// # Errors
///
/// Returns a registry error if any linked codec registration is invalid, even
/// though the built-in OTLP registration is always present. Standalone callers
/// can resolve OTLP before pipeline startup and must be able to handle this error.
pub fn resolve_otlp() -> Result<ResolvedCodec, RegistryError> {
    RESOLVED_OTLP.as_ref().copied().map_err(Clone::clone)
}

const INITIAL_BUFFER_CAPACITY: usize = 8 * 1024;
// Retained scratch cap shared across signals on one OtlpEncoder; 2 MiB covers
// typical multi-thousand-record OTLP batches without per-batch Vec growth while
// keeping worst-case idle memory bounded per encoder instance.
const MAX_RETAINED_BUFFER_CAPACITY: usize = 2 * 1024 * 1024;

/// OTLP decoder using borrowed raw views and best-effort validation.
///
/// Top-level protobuf framing is validated before conversion. Nested fields
/// are parsed lazily by the views, whose iterators cannot currently distinguish
/// malformed input from clean exhaustion. Use strict pipeline validation when
/// malformed content anywhere in the message must reject the complete batch.
#[derive(Default)]
pub struct OtlpBestEffortDecoder;

impl PdataDecoder for OtlpBestEffortDecoder {
    fn decode(
        &mut self,
        signal: SignalType,
        bytes: &Bytes,
    ) -> Result<OtapArrowRecords, CodecError> {
        let outer_framing = match signal {
            SignalType::Logs => RawLogsData::try_new(bytes).map(|_| ()),
            SignalType::Metrics => RawMetricsData::try_new(bytes).map(|_| ()),
            SignalType::Traces => RawTraceData::try_new(bytes).map(|_| ()),
        };
        outer_framing.map_err(CodecError::invalid_input)?;

        OtlpProtoBytes::new_from_bytes(signal, bytes.clone())
            .try_into_with_default()
            .map_err(decode_error)
    }
}

/// OTLP decoder that validates the complete nested protobuf message.
struct OtlpStrictDecoder;

impl PdataDecoder for OtlpStrictDecoder {
    fn decode(
        &mut self,
        signal: SignalType,
        bytes: &Bytes,
    ) -> Result<OtapArrowRecords, CodecError> {
        match signal {
            SignalType::Logs => {
                let data = LogsData::decode(bytes.clone()).map_err(CodecError::invalid_input)?;
                encode_logs_otap_batch(&data).map_err(decode_error)
            }
            SignalType::Metrics => {
                let data = MetricsData::decode(bytes.clone()).map_err(CodecError::invalid_input)?;
                encode_metrics_otap_batch(&data).map_err(decode_error)
            }
            SignalType::Traces => {
                let data = TracesData::decode(bytes.clone()).map_err(CodecError::invalid_input)?;
                encode_spans_otap_batch(&data).map_err(decode_error)
            }
        }
    }
}

pub(crate) fn create_decoder(policy: DecodePolicy) -> Box<dyn PdataDecoder> {
    match policy.validation() {
        DecodeValidation::BestEffort => Box::new(OtlpBestEffortDecoder),
        DecodeValidation::Strict => Box::new(OtlpStrictDecoder),
    }
}

fn decode_error(error: OtapEncodeError) -> CodecError {
    match error {
        OtapEncodeError::InvalidValue(_)
        | OtapEncodeError::U16OverflowError
        | OtapEncodeError::U32OverflowError => CodecError::invalid_input(error),
        _ => CodecError::operation(&OTLP_ENCODING, CodecOperation::Decode, error),
    }
}

#[derive(Default)]
struct EncoderState {
    // Box each signal encoder lazily so single-signal pipelines allocate only
    // what they use, and share one lazy scratch buffer across signals because
    // `prepare_encode(&mut self)` never borrows two signals concurrently.
    logs: Option<Box<LogsProtoBytesEncoder>>,
    metrics: Option<Box<MetricsProtoBytesEncoder>>,
    traces: Option<Box<TracesProtoBytesEncoder>>,
    buffer: Option<ProtoBuffer>,
}

/// OTLP encoder with lazy signal-specific encoders and a shared reusable buffer.
pub struct OtlpEncoder {
    output_limit: usize,
    state: EncoderState,
}

impl OtlpEncoder {
    pub(crate) fn new(policy: EncodePolicy) -> Self {
        let output_limit = policy
            .max_encoded_size
            .map_or(MAX_OTLP_SIZE_LIMIT, |limit| {
                limit.get().min(MAX_OTLP_SIZE_LIMIT)
            });
        Self {
            output_limit,
            state: EncoderState::default(),
        }
    }

    /// Prepares logs output with the lazily allocated logs encoder and shared buffer.
    ///
    /// Keeping this large, signal-specific generic path out of line prevents
    /// the dispatch method from accumulating all three encoder implementations,
    /// reducing generated code and instruction-cache pressure.
    #[inline(never)]
    fn prepare_logs<'a>(
        state: &'a mut EncoderState,
        records: &mut OtapArrowRecords,
        output_limit: usize,
    ) -> Result<EncodeOutput<'a>, CodecError> {
        let encoder = state.logs.get_or_insert_with(Box::default);
        let buffer = state
            .buffer
            .get_or_insert_with(|| ProtoBuffer::with_capacity(INITIAL_BUFFER_CAPACITY));
        prepare_signal(encoder.as_mut(), buffer, records, output_limit)
    }

    /// Prepares metrics output with the lazily allocated metrics encoder and shared buffer.
    ///
    /// Keeping this large, signal-specific generic path out of line prevents
    /// the dispatch method from accumulating all three encoder implementations,
    /// reducing generated code and instruction-cache pressure.
    #[inline(never)]
    fn prepare_metrics<'a>(
        state: &'a mut EncoderState,
        records: &mut OtapArrowRecords,
        output_limit: usize,
    ) -> Result<EncodeOutput<'a>, CodecError> {
        let encoder = state.metrics.get_or_insert_with(Box::default);
        let buffer = state
            .buffer
            .get_or_insert_with(|| ProtoBuffer::with_capacity(INITIAL_BUFFER_CAPACITY));
        prepare_signal(encoder.as_mut(), buffer, records, output_limit)
    }

    /// Prepares traces output with the lazily allocated traces encoder and shared buffer.
    ///
    /// Keeping this large, signal-specific generic path out of line prevents
    /// the dispatch method from accumulating all three encoder implementations,
    /// reducing generated code and instruction-cache pressure.
    #[inline(never)]
    fn prepare_traces<'a>(
        state: &'a mut EncoderState,
        records: &mut OtapArrowRecords,
        output_limit: usize,
    ) -> Result<EncodeOutput<'a>, CodecError> {
        let encoder = state.traces.get_or_insert_with(Box::default);
        let buffer = state
            .buffer
            .get_or_insert_with(|| ProtoBuffer::with_capacity(INITIAL_BUFFER_CAPACITY));
        prepare_signal(encoder.as_mut(), buffer, records, output_limit)
    }
}

fn prepare_signal<'a, E: ProtoBytesEncoder>(
    encoder: &mut E,
    buffer: &'a mut ProtoBuffer,
    records: &mut OtapArrowRecords,
    output_limit: usize,
) -> Result<EncodeOutput<'a>, CodecError> {
    buffer.clear();
    buffer.set_limit(output_limit);
    if let Err(error) = encoder.encode(records, buffer) {
        buffer.retain_capacity(MAX_RETAINED_BUFFER_CAPACITY);
        return Err(CodecError::operation(
            &OTLP_ENCODING,
            CodecOperation::Encode,
            error,
        ));
    }
    Ok(EncodeOutput::buffer(buffer, MAX_RETAINED_BUFFER_CAPACITY))
}

impl PdataEncoder for OtlpEncoder {
    fn encode(&mut self, mut records: OtapArrowRecords) -> Result<Bytes, CodecError> {
        Ok(self.prepare_encode(&mut records)?.into_bytes())
    }

    fn prepare_encode<'a>(
        &'a mut self,
        records: &mut OtapArrowRecords,
    ) -> Result<EncodeOutput<'a>, CodecError> {
        match records.signal_type() {
            SignalType::Logs => Self::prepare_logs(&mut self.state, records, self.output_limit),
            SignalType::Metrics => {
                Self::prepare_metrics(&mut self.state, records, self.output_limit)
            }
            SignalType::Traces => Self::prepare_traces(&mut self.state, records, self.output_limit),
        }
    }
}

static OTLP_METADATA: CodecMetadata = CodecMetadata::new(
    OTLP_ENCODING,
    &[SignalType::Logs, SignalType::Metrics, SignalType::Traces],
);

static OTLP_BATCHING: BatchingSupport = BatchingSupport {
    sizers: &[BatchSizer::Bytes],
    default_settings: BatchSettings::otlp(),
};

pub(crate) struct OtlpBatcher;

impl PdataBatcher for OtlpBatcher {
    fn batch(
        &mut self,
        signal: SignalType,
        settings: &BatchSettings,
        inputs: Vec<Bytes>,
    ) -> Result<CodecBatches, CodecError> {
        let result = otel_arrow_dfe_pdata::otlp::batching::make_bytes_batches_owned(
            signal,
            settings.max_size,
            settings.max_split_fragments,
            settings.max_split_overhead_bytes,
            settings.max_split_fragments_per_flush,
            inputs
                .into_iter()
                .map(|bytes| OtlpProtoBytes::new_from_bytes(signal, bytes))
                .collect(),
        )
        .map_err(|source| CodecError::operation(&OTLP_ENCODING, CodecOperation::Batch, source))?;
        Ok(CodecBatches {
            batches: result
                .batches
                .into_iter()
                .map(|(mut bytes, inputs)| (bytes.replace_bytes(Bytes::new()), inputs))
                .collect(),
            completed_inputs: result.completed_inputs,
            budget_fallbacks: result.budget_fallbacks,
        })
    }
}

crate::register_pdata_codec!(
    OTLP_CODEC,
    CodecRegistration::new(&OTLP_METADATA)
        .with_implementation("otel.otlp")
        .with_cross_pipeline_forwarding()
        .with_default_for_encoding()
        .with_decoder(create_decoder)
        .with_encoder(|policy| Ok(Box::new(OtlpEncoder::new(policy))))
        .with_batcher(CodecBatcherRegistration::new(&OTLP_BATCHING, || {
            Box::new(OtlpBatcher)
        }))
        .with_item_counter(|signal, bytes| Some(otel_arrow_dfe_pdata::count_otlp_items(
            signal, bytes
        ))),
);

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use prost::Message;

    use super::*;
    use crate::{
        AcceptedEncodings, CodecRegistry, CodecService, CodecServiceBuilder, DecodePolicy,
        DecodeValidation, EncodingPlan, PdataView,
    };
    use otel_arrow_dfe_pdata::testing::fixtures::{
        logs_with_full_resource_and_scope, metrics_sum_with_full_resource_and_scope,
        traces_with_full_resource_and_scope,
    };

    fn logs_bytes() -> Bytes {
        logs_with_full_resource_and_scope().encode_to_vec().into()
    }

    fn service(validation: DecodeValidation) -> CodecService {
        CodecServiceBuilder::from_global_registry()
            .expect("valid codec registry")
            .with_decode_policy(DecodePolicy::new(validation))
            .build()
            .unwrap()
    }

    /// Scenario: An OTLP batch exhausts a 16-bit or 32-bit OTAP identifier space.
    /// Guarantees: Both limits are classified as invalid input so callers can refuse the batch.
    #[test]
    fn id_overflow_is_invalid_input() {
        for overflow in [
            OtapEncodeError::U16OverflowError,
            OtapEncodeError::U32OverflowError,
        ] {
            assert!(matches!(
                decode_error(overflow),
                CodecError::InvalidInput { .. }
            ));
        }
    }

    /// Scenario: OTLP admission uses the validated registry under both decode-validation policies.
    /// Guarantees: Admission preserves the shared buffer and stateless item count
    /// without creating mutable codec instances.
    #[test]
    fn admission_does_not_create_an_instance() {
        for validation in [DecodeValidation::BestEffort, DecodeValidation::Strict] {
            let service = service(validation);
            let codec = service
                .registry()
                .resolve_decoder(&OTLP_ENCODING, SignalType::Logs)
                .unwrap();
            let bytes = logs_bytes();
            let pointer = bytes.as_ptr();
            let encoded = codec.admit(SignalType::Logs, bytes).unwrap();
            assert_eq!(encoded.bytes().as_ptr(), pointer);
            assert_eq!(
                codec.count_items(SignalType::Logs, encoded.bytes()),
                Some(4)
            );
            assert_eq!(service.test_instance_count().unwrap(), 0);
        }
    }

    /// Scenario: A read-only consumer accepts OTLP and another requires native OTAP.
    /// Guarantees: The accepted path borrows bytes and fallback decoding reuses state.
    #[test]
    fn representation_neutral_view_and_fallback() {
        let service = CodecService::new().unwrap();
        let codec = service
            .registry()
            .resolve_decoder(&OTLP_ENCODING, SignalType::Logs)
            .unwrap();
        let encoded = codec.admit(SignalType::Logs, logs_bytes()).unwrap();
        let pointer = encoded.bytes().as_ptr();
        match service
            .view(&encoded, &AcceptedEncodings::accept_encoded([codec]))
            .unwrap()
        {
            PdataView::Encoded(view) => assert_eq!(view.bytes().as_ptr(), pointer),
            PdataView::Native(_) => panic!("the accepted representation must remain encoded"),
        }
        match service
            .view(&encoded, &AcceptedEncodings::native())
            .unwrap()
        {
            PdataView::Native(records) => assert_eq!(records.num_items(), 4),
            PdataView::Encoded(_) => panic!("native fallback must decode"),
        }
        assert_eq!(service.test_instance_count().unwrap(), 1);
    }

    /// Scenario: One codec service encodes logs with a startup-resolved size policy.
    /// Guarantees: Encoder state is reused and recovers after a bounded-output error.
    #[test]
    fn encoder_reuses_state_and_recovers() {
        let service = CodecService::new().unwrap();
        let registry = CodecRegistry::global().unwrap();
        let codec = registry
            .resolve_decoder(&OTLP_ENCODING, SignalType::Logs)
            .unwrap();
        let encoded = codec.admit(SignalType::Logs, logs_bytes()).unwrap();
        let records = service.decode(&encoded).unwrap();
        let limited = EncodingPlan::resolve(
            &registry,
            &OTLP_ENCODING,
            EncodePolicy {
                max_encoded_size: NonZeroUsize::new(1),
            },
        )
        .unwrap();
        assert!(
            service
                .encode_bytes(&mut records.clone(), &limited)
                .is_err()
        );
        let normal =
            EncodingPlan::resolve(&registry, &OTLP_ENCODING, EncodePolicy::default()).unwrap();
        assert!(
            !service
                .encode_bytes(&mut records.clone(), &normal)
                .unwrap()
                .is_empty()
        );
    }

    /// Scenario: OTLP logs, metrics, and traces decode under both validation policies.
    /// Guarantees: Both implementations preserve the signal and primary item count.
    #[test]
    fn decodes_all_otlp_signals_in_both_modes() {
        let cases = [
            (
                SignalType::Logs,
                Bytes::from(logs_with_full_resource_and_scope().encode_to_vec()),
                4,
            ),
            (
                SignalType::Metrics,
                Bytes::from(metrics_sum_with_full_resource_and_scope().encode_to_vec()),
                2,
            ),
            (
                SignalType::Traces,
                Bytes::from(traces_with_full_resource_and_scope().encode_to_vec()),
                2,
            ),
        ];
        for validation in [DecodeValidation::BestEffort, DecodeValidation::Strict] {
            let service = service(validation);
            for (signal, bytes, expected) in &cases {
                let codec = service
                    .registry()
                    .resolve_decoder(&OTLP_ENCODING, *signal)
                    .unwrap();
                let encoded = codec.admit(*signal, bytes.clone()).unwrap();
                assert_eq!(service.decode(&encoded).unwrap().num_items(), *expected);
            }
        }
    }

    /// Scenario: Valid OTLP logs are followed by a resource with malformed nested framing.
    /// Guarantees: Best-effort decoding retains the legacy behavior of returning the valid prefix.
    #[test]
    fn best_effort_may_omit_malformed_nested_content() {
        let service = service(DecodeValidation::BestEffort);
        let codec = service
            .registry()
            .resolve_decoder(&OTLP_ENCODING, SignalType::Logs)
            .unwrap();
        let mut bytes = logs_bytes().to_vec();
        // resource_logs { scope_logs: <declared length 5, one byte present> }
        bytes.extend_from_slice(&[0x0a, 0x03, 0x1a, 0x05, 0x00]);
        let encoded = codec.admit(SignalType::Logs, bytes.into()).unwrap();

        assert_eq!(service.decode(&encoded).unwrap().num_items(), 4);
    }

    /// Scenario: Each OTLP signal contains valid records followed by malformed nested framing.
    /// Guarantees: Strict decoding identifies malformed input with decode context and recovers for the next valid batch.
    #[test]
    fn strict_rejects_nested_malformed_content_and_recovers() {
        let cases = [
            (
                SignalType::Logs,
                Bytes::from(logs_with_full_resource_and_scope().encode_to_vec()),
            ),
            (
                SignalType::Metrics,
                Bytes::from(metrics_sum_with_full_resource_and_scope().encode_to_vec()),
            ),
            (
                SignalType::Traces,
                Bytes::from(traces_with_full_resource_and_scope().encode_to_vec()),
            ),
        ];
        let service = service(DecodeValidation::Strict);
        for (signal, valid_bytes) in cases {
            let codec = service
                .registry()
                .resolve_decoder(&OTLP_ENCODING, signal)
                .unwrap();
            let mut malformed_bytes = valid_bytes.to_vec();
            malformed_bytes.extend_from_slice(&[0x0a, 0x03, 0x1a, 0x05, 0x00]);
            let malformed = codec.admit(signal, malformed_bytes.into()).unwrap();

            for _ in 0..2 {
                let error = service.decode(&malformed).unwrap_err();
                assert!(matches!(
                    error.operation_cause(),
                    CodecError::InvalidInput { .. }
                ));
                assert!(matches!(
                    error,
                    CodecError::Operation {
                        operation: CodecOperation::Decode,
                        ..
                    }
                ));
            }
            let valid = codec.admit(signal, valid_bytes).unwrap();
            assert!(service.decode(&valid).is_ok());
        }
        assert_eq!(service.test_instance_count().unwrap(), 1);
    }

    fn sized_logs_records(count: usize, body_len: usize) -> OtapArrowRecords {
        use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::AnyValue;

        let mut logs = logs_with_full_resource_and_scope();
        logs.resource_logs[0].scope_logs.truncate(1);
        let records = &mut logs.resource_logs[0].scope_logs[0].log_records;
        for record in records.iter_mut() {
            record.body = Some(AnyValue::new_string("x".repeat(body_len)));
        }
        *records = records.iter().cycle().take(count).cloned().collect();
        let bytes: Bytes = logs.encode_to_vec().into();
        let service = CodecService::new().unwrap();
        let codec = service
            .registry()
            .resolve_decoder(&OTLP_ENCODING, SignalType::Logs)
            .unwrap();
        let encoded = codec.admit(SignalType::Logs, bytes).unwrap();
        service.decode(&encoded).unwrap()
    }

    /// Scenario: Repeated ~550 KiB OTLP log batches followed by a tiny batch on one encoder.
    /// Guarantees: The scratch buffer stays warm without reallocating and detached bytes
    /// do not pin oversized power-of-two capacity.
    #[test]
    fn encoder_reuses_warm_buffer_and_avoids_oversized_detached_slack() {
        let mut encoder = OtlpEncoder::new(EncodePolicy::default());
        let mut medium = sized_logs_records(1500, 320);

        // First batch warms the scratch buffer (grows to 1 MiB <= 2 MiB cap).
        let first = encoder.prepare_encode(&mut medium).unwrap().into_bytes();
        let medium_len = first.len();
        assert!(medium_len > 500 * 1024 && medium_len < 600 * 1024);
        let warm_buf = encoder
            .state
            .buffer
            .as_ref()
            .expect("scratch buffer initialized");
        let warm_cap = warm_buf.capacity();
        let warm_ptr = warm_buf.as_ref().as_ptr();
        assert!(warm_cap >= medium_len && warm_cap <= MAX_RETAINED_BUFFER_CAPACITY);
        assert_ne!(first.as_ptr(), warm_ptr);

        // Subsequent batches reuse the exact same scratch allocation in place.
        let output = encoder.prepare_encode(&mut medium).unwrap();
        assert_eq!(output.as_ref().as_ptr(), warm_ptr);
        let second = output.into_bytes();
        assert_eq!(second, first);
        assert_ne!(second.as_ptr(), warm_ptr);

        // Inspect warm scratch while `second` is still live (rules out allocator ABA).
        let buf_after_second = encoder
            .state
            .buffer
            .as_ref()
            .expect("scratch buffer retained");
        assert_eq!(buf_after_second.capacity(), warm_cap);
        assert_eq!(buf_after_second.as_ref().as_ptr(), warm_ptr);

        let third_output = encoder.prepare_encode(&mut medium).unwrap();
        assert_eq!(third_output.as_ref().as_ptr(), warm_ptr);
        drop(third_output);

        assert_eq!(Vec::from(first).capacity(), medium_len);
        assert_eq!(Vec::from(second).capacity(), medium_len);

        // A small batch encoded on the warm 1 MiB scratch yields tight bytes and keeps scratch warm.
        let mut small = sized_logs_records(10, 320);
        let small_bytes = encoder.prepare_encode(&mut small).unwrap().into_bytes();
        let small_len = small_bytes.len();
        assert!(small_len < 8 * 1024);
        assert_ne!(small_bytes.as_ptr(), warm_ptr);
        let buf_after_small = encoder
            .state
            .buffer
            .as_ref()
            .expect("scratch buffer retained after small batch");
        assert_eq!(buf_after_small.capacity(), warm_cap);
        assert_eq!(buf_after_small.as_ref().as_ptr(), warm_ptr);
        assert_eq!(Vec::from(small_bytes).capacity(), small_len);
    }

    /// Scenario: An OTLP batch exceeds the retained scratch capacity cap.
    /// Guarantees: The oversized buffer detaches zero-copy instead of copying and
    /// discarding, and the encoder restores its retained scratch capacity to the cap.
    #[test]
    fn encoder_bounds_retained_capacity_after_oversized_batch() {
        let mut encoder = OtlpEncoder::new(EncodePolicy::default());
        let mut burst = sized_logs_records(7000, 320);

        let output = encoder.prepare_encode(&mut burst).unwrap();
        let burst_ptr = output.as_ref().as_ptr();
        let burst_bytes = output.into_bytes();
        let burst_len = burst_bytes.len();
        assert!(burst_len > MAX_RETAINED_BUFFER_CAPACITY);
        assert_eq!(burst_bytes.as_ptr(), burst_ptr);

        let buffer = encoder
            .state
            .buffer
            .as_ref()
            .expect("scratch buffer initialized");
        assert!(buffer.is_empty());
        assert_eq!(buffer.capacity(), MAX_RETAINED_BUFFER_CAPACITY);
        assert_ne!(buffer.as_ref().as_ptr(), burst_bytes.as_ptr());
    }
}
