// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::io::{self, Write};

use zstd::stream::write::Encoder;
use zstd::zstd_safe::{CCtx, CParameter, get_error_name};

// Match zstd::stream::copy_encode: only inputs shorter than the initial
// 128 KiB read have a known size when the frame starts.
const FRAME_PREFIX_LEN: usize = 128 * 1024;
// Bound the additional workspace retained by each exporter between requests.
const MAX_RETAINED_CONTEXT: usize = 8 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub(super) enum CompressionError {
    #[error("cannot allocate zstd context: {0}")]
    ContextAllocation(#[source] io::Error),
    #[error(transparent)]
    Encode(#[from] io::Error),
}

#[derive(Default)]
pub(super) struct ZstdEncoder {
    context: Option<CCtx<'static>>,
}

impl ZstdEncoder {
    pub(super) fn encode(
        &mut self,
        input: &[u8],
        output: impl Write,
    ) -> Result<(), CompressionError> {
        self.encode_with_context_factory(input, output, CCtx::try_create)
    }

    fn encode_with_context_factory(
        &mut self,
        input: &[u8],
        output: impl Write,
        create_context: impl FnOnce() -> Option<CCtx<'static>>,
    ) -> Result<(), CompressionError> {
        // Put the context back only after finishing a frame successfully.
        let mut context = match self.context.take() {
            Some(context) => context,
            None => {
                let mut context = create_context().ok_or_else(|| {
                    CompressionError::ContextAllocation(io::ErrorKind::OutOfMemory.into())
                })?;
                // Same level as CompressionMethod::Zstd.
                _ = context
                    .set_parameter(CParameter::CompressionLevel(3))
                    .map_err(|code| io::Error::other(get_error_name(code)))?;
                context
            }
        };

        let mut encoder = Encoder::with_context(output, &mut context);
        let (prefix, mut rest) = input.split_at(input.len().min(FRAME_PREFIX_LEN));
        if prefix.len() < FRAME_PREFIX_LEN {
            encoder.set_pledged_src_size(Some(prefix.len() as u64))?;
        }
        encoder.write_all(prefix)?;
        if !rest.is_empty() {
            _ = io::copy(&mut rest, &mut encoder)?;
        }
        _ = encoder.finish()?;
        if context.sizeof() <= MAX_RETAINED_CONTEXT {
            self.context = Some(context);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{OtapPdata, compression_nack};
    use super::*;
    use bytes::Bytes;
    use otel_arrow_dfe_otap::compression::CompressionMethod;
    use otel_arrow_dfe_pdata::OtlpProtoBytes;

    /// Scenario: Successive HTTP bodies cross the zstd size-pledge boundary while older bodies are retained.
    /// Guarantees: A warmed context produces independent, byte-identical frames without overwriting older bodies.
    #[test]
    fn preserves_independent_frames_across_size_changes() {
        let mut encoder = ZstdEncoder::default();
        let mut scratch = Vec::new();
        let mut state = 0x5eed_cafe_dead_beef_u64;
        let mut bodies = Vec::new();
        for size in [
            FRAME_PREFIX_LEN + 1,
            0,
            FRAME_PREFIX_LEN - 1,
            FRAME_PREFIX_LEN,
            17,
            2 * 1024 * 1024,
        ] {
            let input: Vec<_> = (0..size)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    state as u8
                })
                .collect();
            let mut expected = Vec::new();
            CompressionMethod::Zstd
                .encode(&input, &mut expected)
                .unwrap();
            scratch.clear();
            encoder.encode(&input, &mut scratch).unwrap();
            bodies.push((input, expected, Bytes::copy_from_slice(&scratch)));
            assert!(encoder.context.is_some(), "context not retained at {size}");
        }
        for (input, expected, body) in bodies {
            assert_eq!(body.as_ref(), expected);
            assert_eq!(zstd::stream::decode_all(body.as_ref()).unwrap(), input);
        }
    }

    /// Scenario: The first zstd context allocation fails while preparing an HTTP request.
    /// Guarantees: A retryable NACK returns the unchanged payload, which can be compressed on the next attempt.
    #[test]
    fn retries_context_allocation_failure_with_original_payload() {
        let input = Bytes::from_static(b"\x0a\x00");
        let pdata = OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(input.clone()).into());
        let mut encoder = ZstdEncoder::default();
        let mut output = Vec::new();
        let error = encoder
            .encode_with_context_factory(&input, &mut output, || None)
            .unwrap_err();
        assert!(matches!(
            &error,
            CompressionError::ContextAllocation(source) if source.kind() == io::ErrorKind::OutOfMemory
        ));
        assert!(output.is_empty());

        let nack = compression_nack(error, pdata);
        assert!(!nack.permanent);
        let payload = nack.refused.payload();
        let refused = payload.encoded_bytes().unwrap();
        assert_eq!(refused, &input);
        encoder.encode(refused, &mut output).unwrap();
        assert_eq!(zstd::stream::decode_all(output.as_slice()).unwrap(), input);
    }

    /// Scenario: A write fails while finishing a frame on a warmed context.
    /// Guarantees: Even an out-of-memory write failure yields a permanent NACK, and a later input starts a fresh frame.
    #[test]
    fn starts_a_fresh_frame_after_write_failure() {
        struct Fail;

        impl Write for Fail {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "frame sink failed",
                ))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut encoder = ZstdEncoder::default();
        encoder.encode(b"first frame", io::sink()).unwrap();
        let error = encoder.encode(b"failed frame", Fail).unwrap_err();
        let pdata = OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(Bytes::new()).into());
        let nack = compression_nack(error, pdata);
        assert!(nack.permanent);
        assert_eq!(nack.reason, "frame sink failed");
        assert!(encoder.context.is_none());

        let mut output = Vec::new();
        encoder.encode(b"next frame", &mut output).unwrap();
        assert_eq!(
            zstd::stream::decode_all(output.as_slice()).unwrap(),
            b"next frame"
        );
    }
}
