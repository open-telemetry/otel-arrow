// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use arrow::{
    datatypes::{DataType, SchemaRef},
    record_batch::RecordBatch,
};
use bytes::Bytes;
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata_codec::{
    CodecError, CodecMetadata, CodecOperation, CodecRegistration, EncodedPdataBatch, OtapPayload,
    PdataDecoder, PdataEncoding, ResolvedCodec, register_pdata_codec,
};
use parquet::{
    arrow::{
        ArrowWriter,
        arrow_writer::{ArrowRowGroupWriterFactory, compute_leaves},
    },
    basic::{Compression, Encoding},
    errors::ParquetError,
    file::{
        metadata::{ParquetMetaData, ParquetMetaDataWriter},
        page_index::column_index::ColumnIndexMetaData,
        properties::{EnabledStatistics, WriterProperties, WriterPropertiesPtr, WriterVersion},
        writer::{SerializedRowGroupWriter, TrackedWrite},
    },
};
use std::io::{self, Write};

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

pub(super) struct FileWriter {
    factory: ArrowRowGroupWriterFactory,
    props: WriterPropertiesPtr,
    pages: TrackedWrite<Vec<u8>>,
    metadata: ParquetMetaData,
    tail: Vec<u8>,
}

pub(super) enum SizedFile {
    Open(Box<FileWriter>),
    Closed(OtapPayload, &'static str),
}

// Each part consumes this many rows of the staged group, in order. A rollover
// prefix consumes zero: its rows and delivery owners were already committed.
pub(super) type Part = (usize, Result<SizedFile, String>);

pub(super) fn stage(
    mut previous: Option<Box<FileWriter>>,
    batch: Option<RecordBatch>,
    target: Option<usize>,
    force: Option<&'static str>,
    codec: ResolvedCodec,
) -> Vec<Part> {
    let close = |writer: Box<FileWriter>, reason| {
        writer
            .finish(codec)
            .map(|p| SizedFile::Closed(p, reason))
            .map_err(|e| e.to_string())
    };
    let Some(batch) = batch else {
        return previous
            .into_iter()
            .map(|w| (0, close(w, force.expect("flush reason"))))
            .collect();
    };
    let mut parts = Vec::new();
    let mut todo = vec![(batch, force)];
    while let Some((batch, force)) = todo.pop() {
        let rows = batch.num_rows();
        let mut checkpoint = None;
        let candidate = match previous.take() {
            Some(mut writer) => {
                checkpoint = Some((
                    writer.pages.bytes_written(),
                    writer.rows(),
                    std::mem::take(&mut writer.tail),
                ));
                Ok(writer)
            }
            None => FileWriter::new(batch.schema()).map(Box::new),
        }
        .and_then(|w| w.append(&batch));
        let writer = match candidate {
            Ok(writer) => writer,
            Err(error) => {
                parts.push((rows, Err(error.to_string())));
                continue;
            }
        };
        let size = writer.finished_size();
        if let Some((page_end, count, tail)) = checkpoint
            && size > target.unwrap_or(BYTE_LIMIT)
        {
            // The tentative append only extended the pages. Restore the exact
            // previous file with its original indexes/footer; retry just this group.
            let prefix = writer
                .finish_prefix(page_end, count, tail, codec)
                .map(|p| SizedFile::Closed(p, "encoded_bytes"))
                .map_err(|e| e.to_string());
            parts.push((0, prefix));
            // A carried group gets its own deadline. Drain/shutdown/pressure,
            // on the other hand, must finish both files in this turn.
            todo.push((batch, force.filter(|&reason| reason != "deadline")));
        } else if size > BYTE_LIMIT && rows > 1 {
            let half = rows / 2;
            todo.push((batch.slice(half, rows - half), Some("hard_limit")));
            todo.push((batch.slice(0, half), Some("hard_limit")));
        } else if let Some(reason) =
            force.or_else(|| target.filter(|&n| size >= n).map(|_| "encoded_bytes"))
        {
            parts.push((rows, close(writer, reason)));
        } else {
            parts.push((rows, Ok(SizedFile::Open(writer))));
        }
    }
    parts
}

impl FileWriter {
    fn new(schema: SchemaRef) -> parquet::errors::Result<Self> {
        let mut properties = WriterProperties::builder()
            .set_writer_version(WriterVersion::PARQUET_1_0)
            .set_compression(Compression::ZSTD(Default::default()))
            .set_dictionary_enabled(false)
            .set_encoding(Encoding::PLAIN);
        for field in schema.fields() {
            if field.data_type() == &DataType::Utf8 {
                properties = properties.set_column_statistics_enabled(
                    field.name().as_str().into(),
                    EnabledStatistics::None,
                );
            }
        }
        let (writer, factory) = ArrowWriter::try_new(io::sink(), schema, Some(properties.build()))?
            .into_serialized_writer()?;
        let props = writer.properties().clone();
        let metadata = writer.close()?;
        let mut pages = TrackedWrite::new(Vec::new());
        pages.write_all(b"PAR1")?;
        Ok(Self {
            factory,
            props,
            pages,
            metadata,
            tail: Vec::new(),
        })
    }

    fn append(mut self: Box<Self>, batch: &RecordBatch) -> parquet::errors::Result<Box<Self>> {
        let index = self.metadata.num_row_groups();
        let schema = self.metadata.file_metadata().schema_descr_ptr();
        let mut builder = self.metadata.into_builder();
        let mut column_index = builder.take_column_index().unwrap_or_default();
        let mut offset_index = builder.take_offset_index().unwrap_or_default();
        let ordinal = i16::try_from(index)
            .map_err(|_| ParquetError::General("too many Parquet row groups".into()))?;
        let mut group = SerializedRowGroupWriter::new(
            schema,
            self.props.clone(),
            &mut self.pages,
            ordinal,
            Some(Box::new(|_, _, _, columns, offsets| {
                column_index.push(
                    columns
                        .into_iter()
                        .map(|x| x.unwrap_or(ColumnIndexMetaData::NONE))
                        .collect(),
                );
                offset_index.push(offsets.into_iter().collect::<Option<_>>().ok_or_else(|| {
                    ParquetError::General("missing Parquet page offset index".into())
                })?);
                Ok(())
            })),
        );
        let mut writers = self.factory.create_column_writers(index)?.into_iter();
        for (field, array) in batch.schema_ref().fields().iter().zip(batch.columns()) {
            for leaf in compute_leaves(field, array)? {
                let mut writer = writers.next().expect("column writer for each schema leaf");
                writer.write(&leaf)?;
                writer.close()?.append_to_row_group(&mut group)?;
            }
        }
        self.metadata = builder
            .add_row_group(std::sync::Arc::unwrap_or_clone(group.close()?))
            .set_column_index(Some(column_index))
            .set_offset_index(Some(offset_index))
            .build();
        self.pages.flush()?;

        // Seed the Parquet serializer's offset without copying the compressed pages,
        // then keep the exact indexes and footer it writes for this candidate file.
        self.tail.clear();
        let mut sink = io::sink();
        let mut out = TrackedWrite::new(&mut sink as &mut dyn Write);
        out.write_all(self.pages.inner())?;
        out.flush()?;
        *out.inner_mut() = &mut self.tail;
        ParquetMetaDataWriter::new_with_tracked(out, &self.metadata)
            .with_write_path_in_schema(self.props.write_path_in_schema())
            .finish()?;
        Ok(self)
    }

    fn finished_size(&self) -> usize {
        self.pages.bytes_written() + self.tail.len()
    }

    fn rows(&self) -> usize {
        self.metadata
            .row_groups()
            .iter()
            .map(|g| g.num_rows() as usize)
            .sum()
    }

    fn finish(mut self, codec: ResolvedCodec) -> Result<OtapPayload, CodecError> {
        let end = self.pages.bytes_written();
        let rows = self.rows();
        let tail = std::mem::take(&mut self.tail);
        self.finish_prefix(end, rows, tail, codec)
    }

    fn finish_prefix(
        self,
        end: usize,
        rows: usize,
        tail: Vec<u8>,
        codec: ResolvedCodec,
    ) -> Result<OtapPayload, CodecError> {
        let actual = end + tail.len();
        if actual > BYTE_LIMIT {
            return Err(CodecError::EncodedSizeLimitExceeded {
                encoding: ENCODING,
                actual,
                limit: BYTE_LIMIT,
            });
        }
        let mut bytes = self.pages.into_inner().map_err(|e| CodecError::Operation {
            encoding: ENCODING,
            operation: CodecOperation::Encode,
            source: Box::new(e),
        })?;
        if end < bytes.len() {
            bytes.truncate(end);
            bytes.shrink_to(actual);
        }
        bytes.extend_from_slice(&tail);
        codec.admit_built(FileBatch(bytes.into(), rows))
    }
}
