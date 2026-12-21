// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! This crate contains code for generating unique IDs for the various
//! record batches that are being exported to parquet

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, RecordBatch, StructArray, UInt32Array};
use arrow::compute::kernels::numeric::add;
use arrow::compute::{cast, max};
use arrow::datatypes::{DataType, Schema, UInt16Type, UInt32Type};
use arrow::error::ArrowError;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::schema::{consts, update_schema_metadata};
use uuid::Uuid;

use super::error::ParquetExporterError;
use super::records::OtapParquetRecords;

/// This is an ID generator that converts the batch IDs (which are only unique within a given
/// OTAP Batch) into IDs that can be treated as unique.
///
/// This particular implementation only generates IDs that are unique within some partition.
/// It expects the writer to partition the parquet file by the partition ID, which it sets on
/// the schema metadata.
///
/// Within the partition, the IDs increment more or less sequentially until they would overflow
/// the datatype (u32).
pub struct PartitionSequenceIdGenerator {
    part_id: Uuid,

    // First available ID in the current partition.
    curr_max: u32,
}

pub const PARTITION_METADATA_KEY: &str = "_part_id";

const NESTED_IDS: [&str; 2] = [consts::RESOURCE, consts::SCOPE];

fn invalid_batch(error: ArrowError) -> ParquetExporterError {
    ParquetExporterError::InvalidRecordBatch {
        error: error.to_string(),
    }
}

fn max_id(ids: &ArrayRef) -> Result<u32, ParquetExporterError> {
    match ids.data_type() {
        DataType::UInt16 => Ok(u32::from(
            max(ids.as_primitive::<UInt16Type>()).unwrap_or(0),
        )),
        DataType::UInt32 => Ok(max(ids.as_primitive::<UInt32Type>()).unwrap_or(0)),
        other => Err(ParquetExporterError::InvalidRecordBatch {
            error: format!("unexpected ID type {other}"),
        }),
    }
}

impl Default for PartitionSequenceIdGenerator {
    fn default() -> Self {
        Self::new()
    }
}

impl PartitionSequenceIdGenerator {
    #[must_use]
    pub fn new() -> Self {
        Self {
            part_id: Uuid::new_v4(),
            curr_max: 0,
        }
    }

    fn init(&mut self) {
        self.part_id = Uuid::new_v4();
        self.curr_max = 0;
    }

    pub fn generate_unique_ids(
        &mut self,
        otap_batch: &mut OtapParquetRecords,
    ) -> Result<(), ParquetExporterError> {
        let payload_types = otap_batch.allowed_payload_types();

        // Resources and scopes have independent ID spaces. A log without
        // attributes can have both of those IDs and no ID of its own.
        let mut batch_max = 0;
        for &ty in payload_types {
            let Some(rb) = otap_batch.get(ty) else {
                continue;
            };
            if let Some(ids) = rb.column_by_name(consts::ID) {
                batch_max = batch_max.max(max_id(ids)?);
            }
            // An empty resource or scope can contribute attributes but no root rows.
            if matches!(
                ty,
                ArrowPayloadType::ResourceAttrs | ArrowPayloadType::ScopeAttrs
            ) && let Some(ids) = rb.column_by_name(consts::PARENT_ID)
            {
                batch_max = batch_max.max(max_id(ids)?);
            }
            for name in NESTED_IDS {
                if let Some(column) = rb.column_by_name(name) {
                    let group = column.as_struct_opt().ok_or_else(|| {
                        ParquetExporterError::InvalidRecordBatch {
                            error: format!("expected a struct for {name}"),
                        }
                    })?;
                    if let Some(ids) = group.column_by_name(consts::ID) {
                        batch_max = batch_max.max(max_id(ids)?);
                    }
                }
            }
        }

        if batch_max.checked_add(self.curr_max).is_none() {
            self.init();
        }

        // update IDs for all record batch types
        for &payload_type in payload_types {
            let Some(rb) = otap_batch.get(payload_type) else {
                continue;
            };
            let rb = self.offset_batch(rb)?;
            let rb = match payload_type {
                ArrowPayloadType::Logs
                | ArrowPayloadType::UnivariateMetrics
                | ArrowPayloadType::MultivariateMetrics
                | ArrowPayloadType::Spans => update_schema_metadata(
                    &rb,
                    PARTITION_METADATA_KEY.into(),
                    self.part_id.to_string(),
                ),
                _ => rb,
            };
            otap_batch.set(payload_type, rb);
        }

        self.curr_max += batch_max;
        // try incrementing curr_max by 1 so the next batch won't have
        // any overlapping IDs (batch IDs could start at 0)
        match self.curr_max.checked_add(1) {
            Some(new_curr_max) => {
                self.curr_max = new_curr_max;
            }
            None => {
                self.init();
            }
        }

        Ok(())
    }

    fn offset_ids(&self, ids: &ArrayRef) -> Result<ArrayRef, ParquetExporterError> {
        let ids = cast(ids, &DataType::UInt32).map_err(invalid_batch)?;
        if self.curr_max == 0 {
            return Ok(ids);
        }
        add(&UInt32Array::new_scalar(self.curr_max), &ids).map_err(invalid_batch)
    }

    fn offset_batch(&self, rb: &RecordBatch) -> Result<RecordBatch, ParquetExporterError> {
        if rb.num_columns() == 0 {
            return Ok(rb.clone());
        }
        let mut fields = rb.schema_ref().fields().to_vec();
        let mut columns = rb.columns().to_vec();
        for (field, column) in fields.iter_mut().zip(&mut columns) {
            *column = match field.name().as_str() {
                consts::ID | consts::PARENT_ID => self.offset_ids(column)?,
                name if NESTED_IDS.contains(&name) => {
                    let group = column.as_struct();
                    let Some((index, id)) = group.fields().find(consts::ID) else {
                        continue;
                    };
                    let mut children = group.columns().to_vec();
                    children[index] = self.offset_ids(&children[index])?;
                    let mut child_fields = group.fields().to_vec();
                    child_fields[index] =
                        Arc::new(id.as_ref().clone().with_data_type(DataType::UInt32));
                    Arc::new(
                        StructArray::try_new(child_fields.into(), children, group.nulls().cloned())
                            .map_err(invalid_batch)?,
                    )
                }
                _ => continue,
            };
            *field = Arc::new(
                field
                    .as_ref()
                    .clone()
                    .with_data_type(column.data_type().clone()),
            );
        }
        let schema = Schema::new_with_metadata(fields, rb.schema_ref().metadata().clone());
        RecordBatch::try_new(Arc::new(schema), columns).map_err(invalid_batch)
    }
}

#[cfg(test)]
pub mod test {
    use std::collections::HashMap;

    use arrow::array::UInt16Array;
    use arrow::datatypes::Field;
    use otel_arrow_dfe_pdata::Consumer;
    use otel_arrow_dfe_pdata::otap::{
        Metrics, OtapArrowRecords, Traces, from_record_messages, testing::complete_batch,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
    use otel_arrow_dfe_pdata::schema::consts::metadata;
    use otel_arrow_dfe_pdata::schema::get_schema_metadata;

    use crate::exporters::parquet_exporter::fixtures::{
        SimpleDataGenOptions, create_simple_logs_arrow_record_batches,
    };

    use super::*;

    #[test]
    fn test_partition_sequence_id_generator_logs() {
        let mut id_generator = PartitionSequenceIdGenerator::new();

        let mut log_batch = create_simple_logs_arrow_record_batches(SimpleDataGenOptions {
            id_offset: 0,
            num_rows: 2,
            ..Default::default()
        });
        let mut consumer = Consumer::default();
        let record_messages = consumer.consume_bar(&mut log_batch).unwrap();
        let mut otap_batch1: OtapParquetRecords =
            OtapArrowRecords::Logs(from_record_messages(record_messages).unwrap()).into();
        id_generator.generate_unique_ids(&mut otap_batch1).unwrap();
        let expected_ids = UInt32Array::from_iter_values(vec![0, 1]);

        let logs_rb = otap_batch1.get(ArrowPayloadType::Logs).unwrap();
        let id_col = logs_rb
            .column_by_name(consts::ID)
            .unwrap()
            .as_any()
            .downcast_ref::<UInt32Array>()
            .unwrap();
        assert_eq!(id_col, &expected_ids);

        // check that the schema metadata was correctly applied
        let val = get_schema_metadata(logs_rb.schema_ref(), PARTITION_METADATA_KEY).unwrap();
        assert_eq!(val, &format!("{}", id_generator.part_id));

        // expect that the parent IDs are also updated
        for payload_type in [
            ArrowPayloadType::ResourceAttrs,
            ArrowPayloadType::ScopeAttrs,
            ArrowPayloadType::LogAttrs,
        ] {
            let rb = otap_batch1.get(payload_type).unwrap();
            let parent_id_col = rb
                .column_by_name(consts::PARENT_ID)
                .unwrap()
                .as_any()
                .downcast_ref::<UInt32Array>()
                .unwrap();
            assert_eq!(parent_id_col, &expected_ids);
        }

        // add a second batch
        let mut log_batch = create_simple_logs_arrow_record_batches(SimpleDataGenOptions {
            id_offset: 0,
            num_rows: 2,
            ..Default::default()
        });
        let mut consumer = Consumer::default();
        let record_messages = consumer.consume_bar(&mut log_batch).unwrap();
        let mut otap_batch2: OtapParquetRecords =
            OtapArrowRecords::Logs(from_record_messages(record_messages).unwrap()).into();
        id_generator.generate_unique_ids(&mut otap_batch2).unwrap();
        let expected_ids = UInt32Array::from_iter_values(vec![2, 3]);

        // validate the IDs are now offset by the max of the previous IDs
        let logs_rb = otap_batch2.get(ArrowPayloadType::Logs).unwrap();
        let id_col = logs_rb
            .column_by_name(consts::ID)
            .unwrap()
            .as_any()
            .downcast_ref::<UInt32Array>()
            .unwrap();
        assert_eq!(id_col, &expected_ids);

        // expect that the parent IDs are also updated
        for payload_type in [
            ArrowPayloadType::ResourceAttrs,
            ArrowPayloadType::ScopeAttrs,
            ArrowPayloadType::LogAttrs,
        ] {
            let rb = otap_batch2.get(payload_type).unwrap();
            let parent_id_col = rb
                .column_by_name(consts::PARENT_ID)
                .unwrap()
                .as_any()
                .downcast_ref::<UInt32Array>()
                .unwrap();
            assert_eq!(parent_id_col, &expected_ids);
        }
    }

    /// Scenario: Two producers each send one log with batch-local IDs starting at zero.
    /// Guarantees: Within one Parquet partition, each log joins only to its own
    /// log, resource and scope attributes, even when the next batch reuses IDs.
    #[test]
    fn log_attribute_joins_survive_partition_id_remapping() {
        use crate::exporters::parquet_exporter::schema::transform_to_known_schema;
        use otel_arrow_dfe_pdata::encode::encode_logs_otap_batch;
        use otel_arrow_dfe_pdata::proto::opentelemetry::{
            common::v1::{AnyValue, InstrumentationScope, KeyValue},
            logs::v1::{LogRecord, LogsData, ResourceLogs, ScopeLogs},
            resource::v1::Resource,
        };

        // Compare the keys, not their physical widths before and after remapping.
        fn id(column: &ArrayRef) -> u32 {
            let column = cast(column, &DataType::UInt32).unwrap();
            let ids = column.as_primitive::<UInt32Type>();
            assert_eq!(ids.len(), 1);
            ids.iter().next().flatten().expect("missing ID")
        }

        let mut generator = PartitionSequenceIdGenerator::new();
        let partition = generator.part_id.to_string();
        for (index, producer) in ["first", "second"].into_iter().enumerate() {
            let attrs = |key| vec![KeyValue::new(key, AnyValue::new_string(producer))];
            let input = LogsData::new(vec![ResourceLogs::new(
                Resource::build().attributes(attrs("service.name")).finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::build()
                        .attributes(attrs("worker"))
                        .finish(),
                    vec![LogRecord::build().attributes(attrs("request")).finish()],
                )],
            )]);
            let mut records = encode_logs_otap_batch(&input).unwrap();
            records.decode_transport_optimized_ids().unwrap();
            let mut batch = OtapParquetRecords::from(records);
            generator.generate_unique_ids(&mut batch).unwrap();
            transform_to_known_schema(&mut batch).unwrap();

            let logs = batch.get(ArrowPayloadType::Logs).unwrap();
            assert_eq!(
                get_schema_metadata(logs.schema_ref(), PARTITION_METADATA_KEY).unwrap(),
                &partition
            );
            let nested = |name| {
                let field = logs.column_by_name(name).unwrap().as_struct();
                id(field.column_by_name(consts::ID).unwrap())
            };
            let parents = [
                ArrowPayloadType::LogAttrs,
                ArrowPayloadType::ResourceAttrs,
                ArrowPayloadType::ScopeAttrs,
            ]
            .map(|ty| {
                id(batch
                    .get(ty)
                    .unwrap()
                    .column_by_name(consts::PARENT_ID)
                    .unwrap())
            });
            assert_eq!(parents, [index as u32; 3]);
            assert_eq!(
                [
                    id(logs.column_by_name(consts::ID).unwrap()),
                    nested(consts::RESOURCE),
                    nested(consts::SCOPE),
                ],
                parents,
                "{producer} batch: [log.id, resource.id, scope.id] must match attribute parent IDs"
            );
        }
    }

    /// Scenario: Sparse nested IDs exceed the top-level ID range near a partition boundary.
    /// Guarantees: Nested keys widen without losing nulls, reserve space in the
    /// current partition, and cause rollover before the next batch would overflow.
    #[test]
    fn nested_ids_determine_partition_rollover() {
        let group = |value| {
            Arc::new(StructArray::from(vec![(
                Arc::new(Field::new(consts::ID, DataType::UInt16, true)),
                Arc::new(UInt16Array::from(vec![Some(value), None])) as ArrayRef,
            )])) as ArrayRef
        };
        let root = RecordBatch::try_from_iter([
            (
                consts::ID,
                Arc::new(UInt16Array::from(vec![0, 1])) as ArrayRef,
            ),
            (consts::RESOURCE, group(4)),
            (consts::SCOPE, group(7)),
        ])
        .unwrap();
        let mut generator = PartitionSequenceIdGenerator::new();
        let initial_partition = generator.part_id.to_string();
        let start = u32::MAX - 9;
        generator.curr_max = start;

        for (records, ty, offset) in [
            (
                OtapArrowRecords::Traces(Traces::default()),
                ArrowPayloadType::Spans,
                start,
            ),
            (
                OtapArrowRecords::Metrics(Metrics::default()),
                ArrowPayloadType::UnivariateMetrics,
                0,
            ),
        ] {
            let mut batch = OtapParquetRecords::from(records);
            batch.set(ty, root.clone());
            generator.generate_unique_ids(&mut batch).unwrap();
            let result = batch.get(ty).unwrap();
            let partition =
                get_schema_metadata(result.schema_ref(), PARTITION_METADATA_KEY).unwrap();
            if offset == start {
                assert_eq!(partition, initial_partition);
            } else {
                assert_ne!(partition, initial_partition);
            }
            for (name, value) in [(consts::RESOURCE, 4), (consts::SCOPE, 7)] {
                let group = result.column_by_name(name).unwrap().as_struct();
                let ids = group.column_by_name(consts::ID).unwrap();
                assert_eq!(
                    ids.as_primitive::<UInt32Type>(),
                    &UInt32Array::from(vec![Some(offset + value), None])
                );
            }
        }
    }

    #[test]
    fn test_partition_sequence_id_generator_logs_with_overflow() {
        let mut id_generator = PartitionSequenceIdGenerator::new();
        id_generator.curr_max = u32::MAX - 5;
        let curr_partition_id = id_generator.part_id;

        let mut log_batch = create_simple_logs_arrow_record_batches(SimpleDataGenOptions {
            id_offset: 0,
            num_rows: 10,
            ..Default::default()
        });
        let mut consumer = Consumer::default();
        let record_messages = consumer.consume_bar(&mut log_batch).unwrap();
        let mut otap_batch: OtapParquetRecords =
            OtapArrowRecords::Logs(from_record_messages(record_messages).unwrap()).into();

        id_generator.generate_unique_ids(&mut otap_batch).unwrap();
        let expected_ids = UInt32Array::from_iter_values(vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        let logs_rb = otap_batch.get(ArrowPayloadType::Logs).unwrap();
        let id_col = logs_rb
            .column_by_name(consts::ID)
            .unwrap()
            .as_any()
            .downcast_ref::<UInt32Array>()
            .unwrap();
        assert_eq!(id_col, &expected_ids);

        // check that a new partition was created due to rollover
        assert_ne!(curr_partition_id, id_generator.part_id);
        let val = get_schema_metadata(logs_rb.schema_ref(), PARTITION_METADATA_KEY).unwrap();
        assert_eq!(val, &format!("{}", id_generator.part_id));
        assert_ne!(val, &format!("{curr_partition_id}"));
    }

    #[test]
    fn test_partition_sequence_id_generator_decodes_ids() {
        let mut id_generator = PartitionSequenceIdGenerator::new();

        let mut log_batch = create_simple_logs_arrow_record_batches(SimpleDataGenOptions {
            id_offset: 0,
            num_rows: 3,
            ids_decoded: false,
            ..Default::default()
        });
        let mut consumer = Consumer::default();
        let record_messages = consumer.consume_bar(&mut log_batch).unwrap();
        let mut otap_records =
            OtapArrowRecords::Logs(from_record_messages(record_messages).unwrap());
        // decode transport-optimized IDs before converting to parquet records
        otap_records.decode_transport_optimized_ids().unwrap();
        let mut otap_batch1: OtapParquetRecords = otap_records.into();
        id_generator.generate_unique_ids(&mut otap_batch1).unwrap();
        let expected_ids = UInt32Array::from_iter_values(vec![1, 2, 3]);

        let logs_rb = otap_batch1.get(ArrowPayloadType::Logs).unwrap();
        let id_col = logs_rb
            .column_by_name(consts::ID)
            .unwrap()
            .as_any()
            .downcast_ref::<UInt32Array>()
            .unwrap();
        assert_eq!(id_col, &expected_ids);

        // check that the schema metadata was correctly applied
        let val = get_schema_metadata(logs_rb.schema_ref(), PARTITION_METADATA_KEY).unwrap();
        assert_eq!(val, &format!("{}", id_generator.part_id));

        // expect that the parent IDs are also updated
        for payload_type in [
            ArrowPayloadType::ResourceAttrs,
            ArrowPayloadType::ScopeAttrs,
            ArrowPayloadType::LogAttrs,
        ] {
            let rb = otap_batch1.get(payload_type).unwrap();
            let parent_id_col = rb
                .column_by_name(consts::PARENT_ID)
                .unwrap()
                .as_any()
                .downcast_ref::<UInt32Array>()
                .unwrap();
            assert_eq!(parent_id_col, &expected_ids);
        }
    }

    #[test]
    fn test_can_handle_u32_ids() {
        use otel_arrow_dfe_pdata::otap::raw_batch_store::RawTracesStore;

        let span_events = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false).with_metadata(
                    HashMap::from_iter(vec![(
                        metadata::COLUMN_ENCODING.into(),
                        metadata::encodings::PLAIN.into(),
                    )]),
                ),
                Field::new(consts::ID, DataType::UInt32, true).with_metadata(HashMap::from_iter(
                    vec![(
                        metadata::COLUMN_ENCODING.into(),
                        metadata::encodings::PLAIN.into(),
                    )],
                )),
            ])),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0, 0, 0])),
                Arc::new(UInt32Array::from_iter_values(vec![1, 2, 3])),
            ],
        )
        .unwrap();

        let span_event_attrs = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt32, true).with_metadata(
                    HashMap::from_iter(vec![(
                        metadata::COLUMN_ENCODING.into(),
                        metadata::encodings::PLAIN.into(),
                    )]),
                ),
            ])),
            vec![Arc::new(UInt32Array::from_iter_values(vec![1, 2, 3]))],
        )
        .unwrap();

        // Use RawTracesStore directly since these batches have non-spec types
        let mut raw_store = RawTracesStore::new();
        raw_store.set(ArrowPayloadType::SpanEvents, span_events);
        raw_store.set(ArrowPayloadType::SpanEventAttrs, span_event_attrs);
        let mut traces_batch = OtapParquetRecords::Traces(raw_store);

        let mut id_generator = PartitionSequenceIdGenerator::new();
        id_generator.curr_max = 2;
        id_generator.generate_unique_ids(&mut traces_batch).unwrap();

        let spans_events_result = traces_batch.get(ArrowPayloadType::SpanEvents).unwrap();
        let id_column = spans_events_result
            .column_by_name(consts::ID)
            .unwrap()
            .as_any()
            .downcast_ref::<UInt32Array>()
            .unwrap();
        let expected_ids = UInt32Array::from_iter_values(vec![3, 4, 5]);
        assert_eq!(id_column, &expected_ids);

        let span_events_attrs_result = traces_batch.get(ArrowPayloadType::SpanEventAttrs).unwrap();
        let parent_id_column = span_events_attrs_result
            .column_by_name(consts::PARENT_ID)
            .unwrap()
            .as_any()
            .downcast_ref::<UInt32Array>()
            .unwrap();
        let expected_parent_ids = UInt32Array::from_iter_values(vec![3, 4, 5]);
        assert_eq!(parent_id_column, &expected_parent_ids);
    }

    #[test]
    fn test_partition_sequence_id_generator_update_root_payload_metadata() {
        // ensure that for other root payload types beyond logs, it also updates the metadata
        let root_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                consts::ID,
                DataType::UInt16,
                true,
            )])),
            vec![Arc::new(UInt16Array::from(vec![0u16]))],
        )
        .unwrap();

        let mut traces_batch: OtapParquetRecords = {
            let mut t = OtapArrowRecords::Traces(Traces::default());
            let spans_batch = complete_batch(ArrowPayloadType::Spans, root_batch.clone());
            t.set(ArrowPayloadType::Spans, spans_batch).unwrap();
            t.into()
        };
        let mut id_generator = PartitionSequenceIdGenerator::new();
        id_generator.generate_unique_ids(&mut traces_batch).unwrap();
        let spans_batch = traces_batch.get(ArrowPayloadType::Spans).unwrap();
        let partition_id =
            get_schema_metadata(spans_batch.schema_ref(), PARTITION_METADATA_KEY).unwrap();
        assert_eq!(partition_id, &format!("{}", id_generator.part_id));

        let mut metrics_batch: OtapParquetRecords = {
            let mut m = OtapArrowRecords::Metrics(Metrics::default());
            let metrics_root =
                complete_batch(ArrowPayloadType::UnivariateMetrics, root_batch.clone());
            m.set(ArrowPayloadType::UnivariateMetrics, metrics_root)
                .unwrap();
            m.into()
        };
        id_generator
            .generate_unique_ids(&mut metrics_batch)
            .unwrap();
        let spans_batch = metrics_batch
            .get(ArrowPayloadType::UnivariateMetrics)
            .unwrap();
        let partition_id =
            get_schema_metadata(spans_batch.schema_ref(), PARTITION_METADATA_KEY).unwrap();
        assert_eq!(partition_id, &format!("{}", id_generator.part_id));
    }
}
