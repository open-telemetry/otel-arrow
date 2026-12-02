// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use arrow::record_batch::RecordBatch;
use bytes::Bytes;
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata_codec::{
    CodecError, CodecMetadata, CodecOperation, CodecRegistration, EncodedPdataBatch, OtapPayload,
    PdataDecoder, PdataEncoding, ResolvedCodec, register_pdata_codec,
};
use parquet::{
    arrow::ArrowWriter,
    basic::{Compression, Encoding},
    file::properties::{WriterProperties, WriterVersion},
};

pub(super) const ENCODING: PdataEncoding = PdataEncoding::new("log-analytics-flat-parquet");
pub(super) const BYTE_LIMIT: usize = 1 << 20;
static METADATA: CodecMetadata = CodecMetadata::new(ENCODING, &[SignalType::Logs]);

struct UnsupportedDecoder;

impl PdataDecoder for UnsupportedDecoder {
    fn decode(&mut self, signal: SignalType, _: &Bytes) -> Result<OtapArrowRecords, CodecError> {
        Err(CodecError::Unsupported {
            encoding: ENCODING,
            operation: CodecOperation::Decode,
            signal,
        })
    }
}

register_pdata_codec!(
    FLAT_PARQUET_CODEC,
    CodecRegistration::new(&METADATA)
        .with_decoder(|_| Box::new(UnsupportedDecoder))
        .with_item_counter(|_, _| None)
);

struct FileBatch(Bytes, usize);

impl EncodedPdataBatch for FileBatch {
    const ENCODING: PdataEncoding = ENCODING;

    fn signal_type(&self) -> SignalType {
        SignalType::Logs
    }
    fn into_parts(self) -> (Bytes, usize) {
        (self.0, self.1)
    }
}

pub(super) fn encode(codec: ResolvedCodec, batch: &RecordBatch) -> Result<OtapPayload, CodecError> {
    if batch.num_rows() == 0 {
        return Err(CodecError::invalid_batch("empty flat Parquet batch"));
    }
    let properties = WriterProperties::builder()
        .set_writer_version(WriterVersion::PARQUET_1_0)
        .set_compression(Compression::ZSTD(Default::default()))
        .set_dictionary_enabled(false)
        .set_encoding(Encoding::PLAIN)
        .build();
    let error = |e| CodecError::Operation {
        encoding: ENCODING,
        operation: CodecOperation::Encode,
        source: Box::new(e),
    };
    let mut writer =
        ArrowWriter::try_new(Vec::new(), batch.schema(), Some(properties)).map_err(error)?;
    writer.write(batch).map_err(error)?;
    let bytes = writer.into_inner().map_err(error)?;
    if bytes.len() > BYTE_LIMIT {
        return Err(CodecError::EncodedSizeLimitExceeded {
            encoding: ENCODING,
            actual: bytes.len(),
            limit: BYTE_LIMIT,
        });
    }
    codec.admit_built(FileBatch(bytes.into(), batch.num_rows()))
}
