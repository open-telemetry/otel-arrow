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

    /// Scenario: Two producers send logs, traces with span events and links,
    /// and metrics with exemplars, each numbering its IDs from zero.
    /// Guarantees: Within one Parquet partition, every child `parent_id`
    /// (attributes, events, links, data points, exemplars, and the nested
    /// resource and scope IDs) joins to a parent row of its own batch only.
    #[test]
    fn parent_joins_survive_partition_id_remapping() {
        use crate::exporters::parquet_exporter::schema::transform_to_known_schema;
        use ArrowPayloadType as P;
        use otel_arrow_dfe_pdata::encode::{
            encode_logs_otap_batch, encode_metrics_otap_batch, encode_spans_otap_batch,
        };
        use otel_arrow_dfe_pdata::proto::opentelemetry::{
            common::v1::{AnyValue, InstrumentationScope, KeyValue},
            logs::v1::{LogRecord, LogsData, ResourceLogs, ScopeLogs},
            metrics::v1::{
                AggregationTemporality, Exemplar, Metric, MetricsData, NumberDataPoint,
                ResourceMetrics, ScopeMetrics, Sum,
            },
            resource::v1::Resource,
            trace::v1::{
                ResourceSpans, ScopeSpans, Span, TracesData,
                span::{Event, Link},
            },
        };

        fn kv(key: &str, producer: &str) -> Vec<KeyValue> {
            vec![KeyValue::new(key, AnyValue::new_string(producer))]
        }
        fn resource(p: &str) -> Resource {
            Resource::build().attributes(kv("service.name", p)).finish()
        }
        fn scope(p: &str) -> InstrumentationScope {
            InstrumentationScope::build()
                .attributes(kv("worker", p))
                .finish()
        }
        fn logs(p: &str) -> OtapArrowRecords {
            let log = LogRecord::build().attributes(kv("log", p)).finish();
            let scopes = vec![ScopeLogs::new(scope(p), vec![log])];
            encode_logs_otap_batch(&LogsData::new(vec![ResourceLogs::new(resource(p), scopes)]))
                .unwrap()
        }
        fn traces(p: &str) -> OtapArrowRecords {
            let span = Span {
                trace_id: vec![1; 16],
                span_id: vec![1; 8],
                attributes: kv("span", p),
                events: vec![Event {
                    attributes: kv("event", p),
                    ..Default::default()
                }],
                links: vec![Link {
                    trace_id: vec![2; 16],
                    span_id: vec![2; 8],
                    attributes: kv("link", p),
                    ..Default::default()
                }],
                ..Default::default()
            };
            let scopes = vec![ScopeSpans::new(scope(p), vec![span])];
            encode_spans_otap_batch(&TracesData::new(vec![ResourceSpans::new(
                resource(p),
                scopes,
            )]))
            .unwrap()
        }
        fn metrics(p: &str) -> OtapArrowRecords {
            let point = NumberDataPoint {
                attributes: kv("point", p),
                exemplars: vec![Exemplar {
                    filtered_attributes: kv("exemplar", p),
                    ..Default::default()
                }],
                ..Default::default()
            };
            let sum = Sum::new(AggregationTemporality::Cumulative, true, vec![point]);
            let metric = Metric::build().name("m").data_sum(sum).finish();
            let scopes = vec![ScopeMetrics::new(scope(p), vec![metric])];
            encode_metrics_otap_batch(&MetricsData::new(vec![ResourceMetrics::new(
                resource(p),
                scopes,
            )]))
            .unwrap()
        }
        // IDs of a top-level column, or of `id` inside a struct column.
        fn ids(rb: &RecordBatch, name: &str) -> Vec<Option<u32>> {
            let column = rb.column_by_name(name).unwrap();
            let column = match column.as_struct_opt() {
                Some(group) => group.column_by_name(consts::ID).unwrap(),
                None => column,
            };
            let column = cast(column, &DataType::UInt32).unwrap();
            column.as_primitive::<UInt32Type>().iter().collect()
        }

        let shared = |root| {
            [
                (root, consts::RESOURCE, P::ResourceAttrs),
                (root, consts::SCOPE, P::ScopeAttrs),
            ]
        };
        let signals: [(fn(&str) -> OtapArrowRecords, Vec<_>); 3] = [
            (logs, vec![(P::Logs, consts::ID, P::LogAttrs)]),
            (
                traces,
                vec![
                    (P::Spans, consts::ID, P::SpanAttrs),
                    (P::Spans, consts::ID, P::SpanEvents),
                    (P::Spans, consts::ID, P::SpanLinks),
                    (P::SpanEvents, consts::ID, P::SpanEventAttrs),
                    (P::SpanLinks, consts::ID, P::SpanLinkAttrs),
                ],
            ),
            (
                metrics,
                vec![
                    (P::UnivariateMetrics, consts::ID, P::NumberDataPoints),
                    (P::NumberDataPoints, consts::ID, P::NumberDpAttrs),
                    (P::NumberDataPoints, consts::ID, P::NumberDpExemplars),
                    (P::NumberDpExemplars, consts::ID, P::NumberDpExemplarAttrs),
                ],
            ),
        ];
        for (encode, mut edges) in signals {
            edges.extend(shared(edges[0].0));
            let mut generator = PartitionSequenceIdGenerator::new();
            let mut previous: HashMap<_, Vec<_>> = HashMap::new();
            for producer in ["first", "second"] {
                let mut records = encode(producer);
                records.decode_transport_optimized_ids().unwrap();
                let mut batch = OtapParquetRecords::from(records);
                generator.generate_unique_ids(&mut batch).unwrap();
                transform_to_known_schema(&mut batch).unwrap();
                let mut current = HashMap::new();
                for &(parent, column, child) in &edges {
                    // Parents may lack an ID; every child row must name a parent.
                    let parents: Vec<u32> = ids(batch.get(parent).unwrap(), column)
                        .into_iter()
                        .flatten()
                        .collect();
                    let children = ids(batch.get(child).unwrap(), consts::PARENT_ID);
                    let earlier = previous.get(&(parent, column));
                    assert!(
                        !children.is_empty()
                            && children
                                .iter()
                                .all(|id| id.is_some_and(|id| parents.contains(&id)))
                            && earlier.is_none_or(|e| {
                                children.iter().flatten().all(|id| !e.contains(id))
                            }),
                        "{producer} {child:?}.parent_id {children:?} must join only to \
                         {parent:?}.{column} {parents:?} of the same batch"
                    );
                    let _ = current.insert((parent, column), parents);
                }
                previous = current;
            }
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
