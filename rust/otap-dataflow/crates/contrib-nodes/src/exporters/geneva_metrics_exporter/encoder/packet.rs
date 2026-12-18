// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Geneva Metrics ingestion protocol version 6 packet encoding.

use std::collections::HashMap;

use otel_arrow_dfe_pdata::arrays::sanitize::CooperativeBudget;

use super::exemplar::{validate_exemplars, write_exemplars};
use super::histogram::{validate_histogram_encoding, write_histogram};
use super::model::*;
use super::numeric::{can_store_double_values_as_long, required, write_double_or_long};
use super::writer::{Writer, unsigned_base128_size};

const MAX_DIMENSIONS: usize = 74;
const MAX_METRIC_NAME_LENGTH: usize = 512;
const MAX_DIMENSION_NAME_LENGTH: usize = 512;
const MAX_DIMENSION_VALUE_LENGTH: usize = 1_024;
const STALE_NAN_BITS: u64 = 0x7ff0_0000_0000_0002;
const TICKS_PER_MILLISECOND: u64 = 10_000;
const TICKS_PER_SECOND: u64 = 1_000 * TICKS_PER_MILLISECOND;
const MAX_TIME_BUCKET: u64 = u64::MAX / TICKS_PER_SECOND;
const CRC_CHUNK_BYTES: usize = 64 * 1024;

/// Encodes a packet using Geneva Metrics ingestion protocol version 6.
pub async fn encode(packet: &Packet) -> Result<Vec<u8>, EncodeError> {
    encode_metrics(packet.current_time_bucket, &packet.metrics).await
}

/// Validates and partitions metrics without retaining encoded packet buffers.
pub(crate) async fn partition_bounded(
    packet: Packet,
    maximum: usize,
) -> Result<Vec<Packet>, EncodeError> {
    let mut budget = CooperativeBudget::default();
    let mut counts = Vec::new();
    let mut remaining = packet.metrics.as_slice();
    while !remaining.is_empty() {
        let count = write_metrics(
            &mut Writer::counting(),
            packet.current_time_bucket,
            remaining,
            Some(maximum),
            &mut budget,
        )
        .await?;
        counts.push(count);
        remaining = &remaining[count..];
    }
    if counts.len() == 1 {
        // Avoid moving every metric when they all fit one packet.
        return Ok(vec![packet]);
    }
    let mut metrics = packet.metrics.into_iter();
    Ok(counts
        .into_iter()
        .map(|count| Packet {
            current_time_bucket: packet.current_time_bucket,
            metrics: metrics.by_ref().take(count).collect(),
        })
        .collect())
}

async fn encode_metrics(
    current_time_bucket: u64,
    metrics: &[Metric],
) -> Result<Vec<u8>, EncodeError> {
    let mut writer = Writer::default();
    _ = write_metrics(
        &mut writer,
        current_time_bucket,
        metrics,
        None,
        &mut CooperativeBudget::default(),
    )
    .await?;
    Ok(writer.finish())
}

async fn write_metrics(
    writer: &mut Writer,
    current_time_bucket: u64,
    metrics: &[Metric],
    maximum: Option<usize>,
    budget: &mut CooperativeBudget,
) -> Result<usize, EncodeError> {
    validate_timestamp("packet", current_time_bucket, 0)?;
    let metric_count = u32::try_from(metrics.len())
        .map_err(|_| EncodeError::MetricCountOverflow(metrics.len()))?;
    writer.write_u16(PROTOCOL_VERSION);
    let crc_position = writer.reserve(size_of::<u32>());
    writer.write_u32(TYPE_SERIALIZER_FLAGS);
    let metadata_offset_position = writer.reserve(size_of::<u64>());
    let string_offset_position = writer.reserve(size_of::<u64>());

    let mut metadata_table = OrderedInterner::<MetadataKey>::default();
    let mut string_table = OrderedInterner::<&str>::default();
    let mut metadata_bytes = 0;
    let mut string_bytes = 0;

    writer.write_unsigned_base128(current_time_bucket);
    writer.write_u32(metric_count);

    for (metric_index, metric) in metrics.iter().enumerate() {
        budget.consume(1, metric_work_bytes(metric)).await;
        validate_metric_for_packet(metric_index, metric, current_time_bucket)?;
        let namespace_index = string_table.intern_borrowed(&metric.namespace, &mut string_bytes)?;
        let name_index = string_table.intern_borrowed(&metric.name, &mut string_bytes)?;
        let metadata = MetadataKey {
            namespace_index,
            name_index,
            dimension_name_indexes: metric
                .dimensions
                .iter()
                .map(|dimension| {
                    if dimension.name.is_empty() {
                        Ok(None)
                    } else {
                        string_table
                            .intern_borrowed(&dimension.name, &mut string_bytes)
                            .map(Some)
                    }
                })
                .collect::<Result<Vec<_>, EncodeError>>()?,
        };
        let metadata_index = match metadata_table.indexes.get(&metadata) {
            Some(index) => *index,
            None => {
                if maximum.is_some() {
                    let mut size = Writer::counting();
                    write_metadata(&mut size, &metadata);
                    metadata_bytes += size.len();
                }
                metadata_table.insert_new(metadata)?
            }
        };
        writer.write_unsigned_base128(metadata_index as u64);
        let time_difference = i128::from(current_time_bucket) - i128::from(metric.time_bucket);
        writer.write_signed_base128(i64::try_from(time_difference).map_err(|_| {
            EncodeError::TimeDifferenceOverflow {
                current_time_bucket,
                metric_time_bucket: metric.time_bucket,
            }
        })?);

        for dimension in metric
            .dimensions
            .iter()
            .filter(|dimension| !dimension.name.is_empty())
        {
            let string_index = string_table.intern_borrowed(&dimension.value, &mut string_bytes)?;
            writer.write_unsigned_base128(string_index as u64);
        }

        write_metric(writer, metric)?;
        if let Some(maximum) = maximum {
            let size = writer.len()
                + metadata_bytes
                + string_bytes
                + unsigned_base128_size(metadata_table.indexes.len() as u64)
                + unsigned_base128_size(string_table.indexes.len() as u64);
            if size > maximum {
                if metric_index == 0 {
                    return Err(EncodeError::PacketSizeOverflow { size, maximum });
                }
                return Ok(metric_index);
            }
        }
    }

    if maximum.is_some() {
        return Ok(metrics.len());
    }
    let metadata_offset =
        u64::try_from(writer.len()).map_err(|_| EncodeError::OffsetOverflow(writer.len()))?;
    writer.write_u64_at(metadata_offset_position, metadata_offset);
    let metadata_values = metadata_table.into_values();
    writer.write_unsigned_base128(metadata_values.len() as u64);

    for metadata in &metadata_values {
        budget.consume(1, 0).await;
        write_metadata(writer, metadata);
    }

    let string_offset =
        u64::try_from(writer.len()).map_err(|_| EncodeError::OffsetOverflow(writer.len()))?;
    writer.write_u64_at(string_offset_position, string_offset);
    let string_values = string_table.into_values();
    writer.write_unsigned_base128(string_values.len() as u64);
    for value in &string_values {
        budget.consume(1, value.len()).await;
        writer.write_unsigned_base128(value.len() as u64);
        writer.write_bytes(value.as_bytes());
    }

    let mut crc = crc32fast::Hasher::new();
    for chunk in writer.bytes()[CRC_INPUT_OFFSET..].chunks(CRC_CHUNK_BYTES) {
        budget.consume(0, chunk.len()).await;
        crc.update(chunk);
    }
    writer.write_u32_at(crc_position, crc.finalize());
    Ok(metrics.len())
}

/// Bytes of strings and histogram buckets that mapping and encoding scan for one metric.
/// Charged to the cooperative budget so a few large metrics cannot defer yielding.
pub(crate) fn metric_work_bytes(metric: &Metric) -> usize {
    let histogram_bytes = match metric.values.histogram() {
        Some(MetricHistogram::Raw(buckets)) => size_of_val(buckets.as_slice()),
        Some(MetricHistogram::Explicit(buckets)) => size_of_val(buckets.as_slice()),
        Some(MetricHistogram::Exponential(histogram)) => {
            size_of_val(histogram.negative.as_slice()) + size_of_val(histogram.positive.as_slice())
        }
        None => 0,
    };
    metric.dimensions.iter().fold(
        histogram_bytes
            .saturating_add(metric.namespace.len())
            .saturating_add(metric.name.len()),
        |bytes, dimension| {
            bytes
                .saturating_add(dimension.name.len())
                .saturating_add(dimension.value.len())
        },
    )
}

fn write_metadata(writer: &mut Writer, metadata: &MetadataKey) {
    writer.write_unsigned_base128(metadata.namespace_index as u64);
    writer.write_unsigned_base128(metadata.name_index as u64);
    let dimension_count = metadata.dimension_name_indexes.iter().flatten().count();
    writer.write_unsigned_base128(dimension_count as u64);
    for dimension_index in metadata.dimension_name_indexes.iter().flatten() {
        writer.write_unsigned_base128(*dimension_index as u64);
    }
}

/// Validates one metric against packet-level encoding constraints.
pub fn validate_metric(metric: &Metric, current_time_bucket: u64) -> Result<(), EncodeError> {
    validate_timestamp("packet", current_time_bucket, 0)?;
    validate_metric_for_packet(0, metric, current_time_bucket)
}

fn validate_metric_for_packet(
    metric_index: usize,
    metric: &Metric,
    current_time_bucket: u64,
) -> Result<(), EncodeError> {
    if metric.time_bucket < 0 {
        return Err(EncodeError::NegativeTimeBucket(metric.time_bucket));
    }
    if metric.dimensions.len() > MAX_DIMENSIONS {
        return Err(EncodeError::DimensionCountOverflow {
            metric_index,
            count: metric.dimensions.len(),
            maximum: MAX_DIMENSIONS,
        });
    }
    validate_string_length("metric name", &metric.name, MAX_METRIC_NAME_LENGTH)?;
    if let Some((dimension_index, _)) = metric
        .dimensions
        .iter()
        .enumerate()
        .find(|(_, dimension)| dimension.value.contains('\0'))
    {
        return Err(EncodeError::InvalidDimensionValue {
            metric_index,
            dimension_index,
        });
    }
    for dimension in &metric.dimensions {
        validate_string_length("dimension name", &dimension.name, MAX_DIMENSION_NAME_LENGTH)?;
        validate_string_length(
            "dimension value",
            &dimension.value,
            MAX_DIMENSION_VALUE_LENGTH,
        )?;
    }
    let metric_time_bucket = metric.time_bucket as u64;
    let milliseconds = if metric.sampling_type & HIGH_RESOLUTION_TIMESTAMP != 0 {
        match &metric.values {
            MetricValues::Unsigned(values) => values.milliseconds,
            MetricValues::Double(values) => values.milliseconds,
        }
        .filter(|milliseconds| *milliseconds <= 999)
        .unwrap_or(0)
    } else {
        0
    };
    validate_timestamp("metric", metric_time_bucket, milliseconds)?;
    let time_difference = i128::from(current_time_bucket) - i128::from(metric.time_bucket);
    let _ = i64::try_from(time_difference).map_err(|_| EncodeError::TimeDifferenceOverflow {
        current_time_bucket,
        metric_time_bucket: metric.time_bucket,
    })?;
    validated_sampling_type(metric).map(|_| ())
}

fn validate_timestamp(
    field: &'static str,
    time_bucket: u64,
    milliseconds: u32,
) -> Result<(), EncodeError> {
    let ticks_overflow = time_bucket > MAX_TIME_BUCKET
        || time_bucket
            .checked_mul(TICKS_PER_SECOND)
            .and_then(|ticks| {
                u64::from(milliseconds)
                    .checked_mul(TICKS_PER_MILLISECOND)
                    .and_then(|millisecond_ticks| ticks.checked_add(millisecond_ticks))
            })
            .is_none();
    if ticks_overflow {
        return Err(EncodeError::TimestampOutOfRange {
            field,
            time_bucket,
            milliseconds,
        });
    }
    Ok(())
}

fn validate_string_length(
    field: &'static str,
    value: &str,
    maximum: usize,
) -> Result<(), EncodeError> {
    let length = value.encode_utf16().count();
    if length > maximum {
        return Err(EncodeError::StringLengthOverflow {
            field,
            length,
            maximum,
        });
    }
    Ok(())
}

pub(super) fn write_metric(writer: &mut Writer, metric: &Metric) -> Result<(), EncodeError> {
    let sampling_type = validated_sampling_type(metric)?;

    writer.write_unsigned_base128(sampling_type as u64);
    match &metric.values {
        MetricValues::Unsigned(values) => write_unsigned_values(writer, sampling_type, values)?,
        MetricValues::Double(values) => write_double_values(writer, sampling_type, values)?,
    }

    if sampling_type & EXEMPLAR != 0 {
        write_exemplars(writer, &metric.exemplars)?;
    }
    Ok(())
}

fn validated_sampling_type(metric: &Metric) -> Result<u32, EncodeError> {
    let histogram = metric.values.histogram();
    if matches!(histogram, Some(MetricHistogram::Raw(_))) {
        return Err(EncodeError::UnsupportedRawHistogram);
    }
    let mut sampling_type = metric.sampling_type;
    if histogram.is_none() {
        sampling_type &= !HISTOGRAM;
    }
    if metric.exemplars.is_empty() {
        sampling_type &= !EXEMPLAR;
    }
    if sampling_type & HYPER_LOG_LOG_SKETCH != 0 {
        return Err(EncodeError::UnsupportedSamplingFlag {
            flag: HYPER_LOG_LOG_SKETCH,
        });
    }
    if sampling_type & HIGH_RESOLUTION_TIMESTAMP != 0 && sampling_type & COUNT == 0 {
        return Err(EncodeError::MissingRequiredSamplingFlag {
            flag: HIGH_RESOLUTION_TIMESTAMP,
            required_flag: COUNT,
        });
    }
    let required_flags = SUM | COUNT;
    if sampling_type & required_flags != required_flags {
        return Err(EncodeError::MissingRequiredSamplingFlags {
            sampling_type,
            required_flags,
        });
    }

    match &metric.values {
        MetricValues::Unsigned(values) => {
            sampling_type &= !(DOUBLE_VALUE_TYPE | DOUBLE_VALUE_STORED_AS_LONG_TYPE);
            validate_unsigned_values(sampling_type, values)?;
        }
        MetricValues::Double(values) => {
            validate_double_values(sampling_type, values)?;
            sampling_type |= DOUBLE_VALUE_TYPE;
            sampling_type &= !DOUBLE_VALUE_STORED_AS_LONG_TYPE;
            if can_store_double_values_as_long(sampling_type, values) {
                sampling_type |= DOUBLE_VALUE_STORED_AS_LONG_TYPE;
            }
        }
    }
    validate_histogram(sampling_type, histogram)?;
    validate_exponential_histogram_count(sampling_type, &metric.values, histogram)?;
    match &metric.values {
        MetricValues::Unsigned(values) => {
            validate_count_and_milliseconds(sampling_type, values)?;
        }
        MetricValues::Double(values) => {
            validate_count_and_milliseconds(sampling_type, values)?;
        }
    }
    if sampling_type & HISTOGRAM != 0
        && let Some(histogram) = histogram
    {
        validate_histogram_encoding(histogram)?;
    }
    if sampling_type & EXEMPLAR != 0 {
        validate_exemplars(&metric.exemplars)?;
    }
    Ok(sampling_type)
}

fn validate_unsigned_values(
    sampling_type: u32,
    values: &NumericValues<u64>,
) -> Result<(), EncodeError> {
    for (flag, field, value) in [
        (MIN, "min", values.min),
        (MAX, "max", values.max),
        (SUM, "sum", values.sum),
    ] {
        if sampling_type & flag != 0 {
            let _ = required(value, flag, field)?;
        }
    }
    Ok(())
}

fn validate_count_and_milliseconds<T>(
    sampling_type: u32,
    values: &NumericValues<T>,
) -> Result<(), EncodeError> {
    if sampling_type & HIGH_RESOLUTION_TIMESTAMP != 0 {
        let milliseconds = required(
            values.milliseconds,
            HIGH_RESOLUTION_TIMESTAMP,
            "milliseconds",
        )?;
        if milliseconds > 999 {
            return Err(EncodeError::ValueOverflow {
                field: "milliseconds",
                value: u64::from(milliseconds),
                maximum: 999,
            });
        }
    } else if sampling_type & COUNT != 0 {
        let count = required(values.count, COUNT, "count")?;
        // Unlike existing behavior, counts above u32::MAX are rejected instead of wrapping.
        let _ = u32::try_from(count).map_err(|_| EncodeError::ValueOverflow {
            field: "count",
            value: count,
            maximum: u64::from(u32::MAX),
        })?;
    }
    Ok(())
}

fn validate_double_values(
    sampling_type: u32,
    values: &NumericValues<f64>,
) -> Result<(), EncodeError> {
    for (flag, field, value) in [
        (MIN, "min", values.min),
        (MAX, "max", values.max),
        (SUM, "sum", values.sum),
    ] {
        if sampling_type & flag == 0 {
            continue;
        }
        let value = required(value, flag, field)?;
        if !value.is_finite() && value.to_bits() != STALE_NAN_BITS {
            return Err(EncodeError::InvalidDoubleValue {
                field,
                bits: value.to_bits(),
            });
        }
    }
    Ok(())
}

fn validate_histogram(
    sampling_type: u32,
    histogram: Option<&MetricHistogram>,
) -> Result<(), EncodeError> {
    if sampling_type & HISTOGRAM == 0 {
        return Ok(());
    }

    let metric_type = sampling_type & METRIC_TYPE_MASK;
    let incompatible = match histogram {
        Some(MetricHistogram::Raw(_)) => return Err(EncodeError::UnsupportedRawHistogram),
        Some(MetricHistogram::Explicit(_))
            if sampling_type & DOUBLE_VALUE_TYPE != 0
                && matches!(
                    metric_type,
                    METRIC_TYPE_CUMULATIVE_HISTOGRAM | METRIC_TYPE_DELTA_HISTOGRAM
                ) =>
        {
            None
        }
        Some(MetricHistogram::Explicit(_)) => Some("explicit"),
        Some(MetricHistogram::Exponential(_))
            if matches!(
                metric_type,
                METRIC_TYPE_CUMULATIVE_EXPONENTIAL_HISTOGRAM
                    | METRIC_TYPE_DELTA_EXPONENTIAL_HISTOGRAM
            ) =>
        {
            None
        }
        Some(MetricHistogram::Exponential(_)) => Some("exponential"),
        None => None,
    };

    if let Some(histogram) = incompatible {
        return Err(EncodeError::IncompatibleHistogram {
            histogram,
            sampling_type,
        });
    }
    Ok(())
}

fn validate_exponential_histogram_count(
    sampling_type: u32,
    values: &MetricValues,
    histogram: Option<&MetricHistogram>,
) -> Result<(), EncodeError> {
    let Some(MetricHistogram::Exponential(histogram)) = histogram else {
        return Ok(());
    };
    if sampling_type & HISTOGRAM == 0 {
        return Ok(());
    }

    let count = if sampling_type & HIGH_RESOLUTION_TIMESTAMP != 0 {
        1
    } else {
        match values {
            MetricValues::Unsigned(values) => required(values.count, COUNT, "count")?,
            MetricValues::Double(values) => required(values.count, COUNT, "count")?,
        }
    };
    let bucket_count = histogram
        .negative
        .iter()
        .chain(&histogram.positive)
        .try_fold(u128::from(histogram.zero_count), |total, (_, count)| {
            total.checked_add(u128::from(*count))
        })
        .ok_or(EncodeError::ExponentialHistogramBucketTotalOverflow)?;
    let narrowed_bucket_count = u64::from(bucket_count as u32);
    if count != narrowed_bucket_count {
        return Err(EncodeError::ExponentialHistogramCountMismatch {
            count,
            bucket_count,
        });
    }
    Ok(())
}

fn write_unsigned_values(
    writer: &mut Writer,
    sampling_type: u32,
    values: &NumericValues<u64>,
) -> Result<(), EncodeError> {
    if sampling_type & MIN != 0 {
        writer.write_unsigned_base128(required(values.min, MIN, "min")?);
    }
    if sampling_type & MAX != 0 {
        writer.write_unsigned_base128(required(values.max, MAX, "max")?);
    }
    if sampling_type & SUM != 0 {
        writer.write_unsigned_base128(required(values.sum, SUM, "sum")?);
    }
    write_count_and_histogram(writer, sampling_type, values)
}

fn write_double_values(
    writer: &mut Writer,
    sampling_type: u32,
    values: &NumericValues<f64>,
) -> Result<(), EncodeError> {
    let stored_as_long = sampling_type & DOUBLE_VALUE_STORED_AS_LONG_TYPE != 0;
    if sampling_type & MIN != 0 {
        write_double_or_long(writer, required(values.min, MIN, "min")?, stored_as_long);
    }
    if sampling_type & MAX != 0 {
        write_double_or_long(writer, required(values.max, MAX, "max")?, stored_as_long);
    }
    if sampling_type & SUM != 0 {
        write_double_or_long(writer, required(values.sum, SUM, "sum")?, stored_as_long);
    }
    write_count_and_histogram(writer, sampling_type, values)
}

fn write_count_and_histogram<T>(
    writer: &mut Writer,
    sampling_type: u32,
    values: &NumericValues<T>,
) -> Result<(), EncodeError> {
    if sampling_type & HIGH_RESOLUTION_TIMESTAMP != 0 {
        writer.write_unsigned_base128(1);
        let milliseconds = required(
            values.milliseconds,
            HIGH_RESOLUTION_TIMESTAMP,
            "milliseconds",
        )?;
        if milliseconds > 999 {
            return Err(EncodeError::ValueOverflow {
                field: "milliseconds",
                value: u64::from(milliseconds),
                maximum: 999,
            });
        }
        writer.write_unsigned_base128(u64::from(milliseconds));
    } else if sampling_type & COUNT != 0 {
        let count = required(values.count, COUNT, "count")?;
        let count = u32::try_from(count).map_err(|_| EncodeError::ValueOverflow {
            field: "count",
            value: count,
            maximum: u64::from(u32::MAX),
        })?;
        writer.write_unsigned_base128(u64::from(count));
    }

    if sampling_type & HISTOGRAM != 0 {
        write_histogram(
            writer,
            required(values.histogram.as_ref(), HISTOGRAM, "histogram")?,
            sampling_type,
        )?;
    }
    Ok(())
}

#[derive(Debug, Hash, PartialEq, Eq)]
struct MetadataKey {
    namespace_index: u32,
    name_index: u32,
    dimension_name_indexes: Vec<Option<u32>>,
}

#[derive(Debug)]
struct OrderedInterner<T> {
    indexes: HashMap<T, u32>,
}

impl<T> Default for OrderedInterner<T> {
    fn default() -> Self {
        Self {
            indexes: HashMap::new(),
        }
    }
}

impl<T> OrderedInterner<T>
where
    T: Eq + std::hash::Hash,
{
    fn insert_new(&mut self, value: T) -> Result<u32, EncodeError> {
        let index = u32::try_from(self.indexes.len())
            .map_err(|_| EncodeError::DictionaryCountOverflow(self.indexes.len()))?;
        let _ = self.indexes.insert(value, index);
        Ok(index)
    }

    fn into_values(self) -> Vec<T> {
        let mut values = std::iter::repeat_with(|| None)
            .take(self.indexes.len())
            .collect::<Vec<_>>();
        for (value, index) in self.indexes {
            values[index as usize] = Some(value);
        }
        values
            .into_iter()
            .map(|value| value.expect("interner indexes are assigned contiguously"))
            .collect()
    }
}

impl<'a> OrderedInterner<&'a str> {
    fn intern_borrowed(
        &mut self,
        value: &'a str,
        encoded_bytes: &mut usize,
    ) -> Result<u32, EncodeError> {
        if let Some(index) = self.indexes.get(value) {
            return Ok(*index);
        }

        let index = self.insert_new(value)?;
        *encoded_bytes += unsigned_base128_size(value.len() as u64) + value.len();
        Ok(index)
    }
}

trait HistogramValues {
    fn histogram(&self) -> Option<&MetricHistogram>;
}

impl HistogramValues for MetricValues {
    fn histogram(&self) -> Option<&MetricHistogram> {
        match self {
            Self::Unsigned(values) => values.histogram.as_ref(),
            Self::Double(values) => values.histogram.as_ref(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use crate::exporters::geneva_metrics_exporter::test_support::{
        assert_yields_for_many, count_polls,
    };

    fn read_unsigned_base128_at(bytes: &[u8], position: &mut usize) -> u64 {
        let mut value = 0;
        let mut shift = 0;
        loop {
            let byte = bytes[*position];
            *position += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return value;
            }
            shift += 7;
        }
    }

    fn read_u64(bytes: &[u8], position: usize) -> u64 {
        u64::from_le_bytes(
            bytes[position..position + size_of::<u64>()]
                .try_into()
                .expect("u64 field"),
        )
    }

    fn read_string_table(bytes: &[u8]) -> Vec<(usize, String)> {
        let mut position = read_u64(bytes, 18) as usize;
        let count = read_unsigned_base128_at(bytes, &mut position);
        (0..count)
            .map(|_| {
                let length = read_unsigned_base128_at(bytes, &mut position) as usize;
                let value = String::from_utf8(bytes[position..position + length].to_vec())
                    .expect("string table value");
                position += length;
                (length, value)
            })
            .collect()
    }

    /// Scenario: Every metric in a packet fits within one publication.
    /// Guarantees: Partitioning returns the packet's own metrics allocation instead of moving every metric into a new one.
    #[tokio::test]
    async fn single_partition_keeps_metrics_allocation() {
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![standard_metric(unsigned_values(1, 1), SUM | COUNT); 4],
        };
        let allocation = packet.metrics.as_ptr();
        let packets = partition_bounded(packet, usize::MAX)
            .await
            .expect("packet should partition");
        assert_eq!(packets.len(), 1);
        assert_eq!(
            packets[0].metrics.as_ptr(),
            allocation,
            "a single partition must not re-collect its metrics"
        );
    }

    /// Scenario: A packet's full wire size is exactly at or just beyond its publication limit.
    /// Guarantees: Splitting accounts for tables and CRC, preserves order and counts, and rejects an indivisible oversized metric.
    #[tokio::test]
    async fn bounds_complete_packets_without_losing_metrics() {
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: (0..16)
                .map(|index| {
                    let mut metric = standard_metric(unsigned_values(index, 1), SUM | COUNT);
                    metric.dimensions[0].value = format!("{index:04}{}", "x".repeat(100)).into();
                    metric
                })
                .collect(),
        };
        let complete = encode(&packet).await.expect("packet should encode");
        let exact = partition_bounded(packet.clone(), complete.len())
            .await
            .expect("exact limit should fit");
        assert_eq!(exact.len(), 1);
        assert_eq!(
            encode(&exact[0]).await.expect("packet should encode"),
            complete
        );

        let split = partition_bounded(packet.clone(), complete.len() - 1)
            .await
            .expect("packet should split");
        assert!(split.len() > 1);
        let mut offset = 0;
        for partition in split {
            let bytes = encode(&partition).await.expect("packet should encode");
            assert!(bytes.len() < complete.len());
            let end = offset + partition.metrics.len();
            let expected = encode_metrics(packet.current_time_bucket, &packet.metrics[offset..end])
                .await
                .expect("independent packet should encode");
            assert_eq!(bytes, expected);
            offset = end;
        }
        assert_eq!(offset, packet.metrics.len());

        let single = Packet {
            current_time_bucket: packet.current_time_bucket,
            metrics: vec![packet.metrics[0].clone()],
        };
        let size = encode(&single)
            .await
            .expect("single metric should encode")
            .len();
        assert_eq!(
            partition_bounded(single, size - 1)
                .await
                .expect_err("indivisible metric must be rejected"),
            EncodeError::PacketSizeOverflow {
                size,
                maximum: size - 1
            },
        );
        assert!(
            partition_bounded(
                Packet {
                    current_time_bucket: packet.current_time_bucket,
                    metrics: Vec::new()
                },
                size,
            )
            .await
            .expect("empty input should succeed")
            .is_empty()
        );
    }

    /// Scenario: A large inherited namespace is repeated across many independently bounded packets.
    /// Guarantees: Pending packets share the namespace allocation and preserve every point without retaining encoded copies.
    #[tokio::test]
    async fn shares_large_namespace_across_pending_packets() {
        let namespace: std::rc::Rc<str> = "n".repeat(16_384).into();
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: (0..64)
                .map(|index| {
                    let mut metric = standard_metric(unsigned_values(1, 1), SUM | COUNT);
                    metric.namespace = namespace.clone();
                    metric.dimensions[0].value = format!("{index:04}{}", "x".repeat(100)).into();
                    metric
                })
                .collect(),
        };
        let maximum = encode_metrics(packet.current_time_bucket, &packet.metrics[..1])
            .await
            .expect("one point should encode")
            .len();
        let packets = partition_bounded(packet, maximum)
            .await
            .expect("points should be partitioned");
        assert_eq!(packets.len(), 64);
        for packet in packets {
            assert_eq!(packet.metrics.len(), 1);
            assert!(std::rc::Rc::ptr_eq(
                &packet.metrics[0].namespace,
                &namespace
            ));
            let bytes = encode(&packet)
                .await
                .expect("encode only the current packet");
            assert_eq!(bytes.len(), maximum);
        }
    }

    /// Scenario: A later point is invalid after an earlier point fills a packet.
    /// Guarantees: Partitioning rejects the entire input before any packet can be published.
    #[tokio::test]
    async fn preflights_invalid_later_packet() {
        let metric = standard_metric(unsigned_values(1, 1), SUM | COUNT);
        let maximum = encode_metrics(DEFAULT_TIME_BUCKET, std::slice::from_ref(&metric))
            .await
            .expect("valid point should encode")
            .len();
        let mut invalid = metric.clone();
        invalid.time_bucket = -1;
        assert_eq!(
            partition_bounded(
                Packet {
                    current_time_bucket: DEFAULT_TIME_BUCKET,
                    metrics: vec![metric, invalid],
                },
                maximum,
            )
            .await,
            Err(EncodeError::NegativeTimeBucket(-1)),
        );
    }

    /// Scenario: A single histogram with exemplars exceeds the publication limit.
    /// Guarantees: Preflight reports the exact full packet size without allocating a packet buffer.
    #[tokio::test]
    async fn preflights_oversized_metric_without_packet_allocation() {
        let mut metric = standard_metric(
            double_values(1.0, 1),
            SUM | COUNT | HISTOGRAM | EXEMPLAR | METRIC_TYPE_DELTA_HISTOGRAM,
        );
        if let MetricValues::Double(values) = &mut metric.values {
            values.histogram = Some(MetricHistogram::Explicit(vec![(1.0, 1); 1_000]));
        }
        metric.exemplars.push(MetricExemplar {
            value: 1.0,
            time_unix_nano: None,
            trace_id: None,
            span_id: None,
            sample_count: None,
            filtered_attributes: vec![("key".to_string(), "value".to_string())],
        });
        let metrics = [metric];
        let size = encode_metrics(DEFAULT_TIME_BUCKET, &metrics)
            .await
            .expect("reference packet")
            .len();
        let mut writer = Writer::counting();
        assert_eq!(
            write_metrics(
                &mut writer,
                DEFAULT_TIME_BUCKET,
                &metrics,
                Some(256),
                &mut CooperativeBudget::default(),
            )
            .await,
            Err(EncodeError::PacketSizeOverflow { size, maximum: 256 })
        );
        assert_eq!(writer.finish().capacity(), 0);
    }

    /// Scenario: Packets hold 1 or 1,000 metrics.
    /// Guarantees: Small packets partition and encode in one poll; large ones yield between metrics and still succeed.
    #[tokio::test]
    async fn cooperative_encoding_yields_between_metrics() {
        for count in [1_usize, 1_000] {
            let packet = Packet {
                current_time_bucket: DEFAULT_TIME_BUCKET,
                metrics: (0..)
                    .take(count)
                    .map(|index| standard_metric(unsigned_values(index, 1), SUM | COUNT))
                    .collect(),
            };
            let (bytes, encode_polls) = count_polls(encode(&packet)).await;
            let (packets, partition_polls) =
                count_polls(partition_bounded(packet, usize::MAX)).await;

            _ = bytes.expect("packet should encode");
            _ = packets.expect("packet should partition");
            assert_yields_for_many(count, encode_polls, "encoding", "between metrics");
            assert_yields_for_many(count, partition_polls, "partitioning", "between metrics");
        }
    }

    /// A metric with the maximum number of maximum-length dimensions, with values unique to `id`.
    fn maximal_dimensions_metric(id: usize) -> Metric {
        let mut metric = standard_metric(unsigned_values(1, 1), SUM | COUNT);
        metric.dimensions = (0..MAX_DIMENSIONS)
            .map(|index| {
                dimension(
                    &format!("{index:02}{}", "n".repeat(MAX_DIMENSION_NAME_LENGTH - 2)),
                    &format!(
                        "{id:02}{index:02}{}",
                        "v".repeat(MAX_DIMENSION_VALUE_LENGTH - 4)
                    ),
                )
            })
            .collect();
        metric
    }

    /// A metric with an explicit histogram of `buckets` distinct bounds.
    fn explicit_histogram_metric(buckets: u32) -> Metric {
        let values = MetricValues::Double(NumericValues {
            min: None,
            max: None,
            sum: Some(1.0),
            count: Some(1),
            milliseconds: None,
            histogram: Some(MetricHistogram::Explicit(
                (0..buckets).map(|bucket| (f64::from(bucket), 1)).collect(),
            )),
        });
        standard_metric(
            values,
            SUM | COUNT | HISTOGRAM | DOUBLE_VALUE_TYPE | METRIC_TYPE_DELTA_HISTOGRAM,
        )
    }

    /// Scenario: Packets hold 1 or 3 metrics, each with maximal dimensions or a 10,000-bucket explicit histogram.
    /// Guarantees: Partitioning yields once string or bucket bytes exceed the cooperative byte quantum, well before the item quantum.
    #[tokio::test]
    async fn cooperative_partitioning_yields_on_large_metrics() {
        for metric in [
            maximal_dimensions_metric(0),
            explicit_histogram_metric(10_000),
        ] {
            for count in [1, 3] {
                let packet = Packet {
                    current_time_bucket: DEFAULT_TIME_BUCKET,
                    metrics: vec![metric.clone(); count],
                };
                let (packets, polls) = count_polls(partition_bounded(packet, usize::MAX)).await;

                _ = packets.expect("packet should partition");
                assert_yields_for_many(count, polls, "partitioning", "on metric bytes");
            }
        }
    }

    /// Scenario: A packet holds 2 maximal-dimension metrics whose strings stay below the byte quantum while partitioning.
    /// Guarantees: Encoding still yields while writing the string table and checksum, so the packet tail is not one unbounded step.
    #[tokio::test]
    async fn cooperative_encoding_yields_while_writing_packet_tail() {
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![maximal_dimensions_metric(0), maximal_dimensions_metric(1)],
        };
        let (packets, partition_polls) =
            count_polls(partition_bounded(packet.clone(), usize::MAX)).await;
        let (bytes, encode_polls) = count_polls(encode(&packet)).await;

        _ = packets.expect("packet should partition");
        _ = bytes.expect("packet should encode");
        assert_eq!(
            partition_polls, 1,
            "metric loop should stay within one quantum"
        );
        assert!(encode_polls > 1, "encoding should yield in the packet tail");
    }

    /// Scenario: String and metadata dictionaries cross base-128 count, index, and string-length boundaries.
    /// Guarantees: Preflight packs the exact fitting prefix and preserves every packet's complete wire bytes and point order.
    #[tokio::test]
    async fn bounds_packets_across_dictionary_boundaries() {
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: (0..256)
                .map(|index| {
                    let mut metric = standard_metric(unsigned_values(index, 1), SUM | COUNT);
                    metric.name = format!("metric{index}");
                    metric.dimensions[0].value = format!("value{index}{}", "x".repeat(128)).into();
                    metric
                })
                .collect(),
        };
        let limit = encode_metrics(packet.current_time_bucket, &packet.metrics[..160])
            .await
            .expect("reference packet")
            .len();
        let packets = partition_bounded(packet.clone(), limit)
            .await
            .expect("bounded packets");
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].metrics.len(), 160);
        let mut offset = 0;
        for partition in packets {
            let bytes = encode(&partition).await.expect("packet should encode");
            assert!(bytes.len() <= limit);
            let end = offset + partition.metrics.len();
            assert_eq!(
                bytes,
                encode_metrics(packet.current_time_bucket, &packet.metrics[offset..end])
                    .await
                    .expect("reference packet")
            );
            offset = end;
        }
        assert_eq!(offset, packet.metrics.len());
    }

    /// Scenario: Core OTLP gauge and sum metric types are encoded as raw protocol v6 entries.
    /// Guarantees: Sampling flags, value encodings, metadata interning, string interning, offsets, and CRC match the C++ packet.
    #[tokio::test]
    async fn matches_core_metric_types_fixture() {
        let dimensions = vec![dimension("region", "eastus")];
        let metric = |name: &str, sampling_type: u32, values: MetricValues| Metric {
            time_bucket: DEFAULT_TIME_BUCKET as i64,
            namespace: "Compatibility".into(),
            name: name.to_string(),
            dimensions: dimensions.clone(),
            sampling_type,
            values,
            exemplars: Vec::new(),
        };
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![
                metric(
                    "gauge",
                    SUM | COUNT
                        | IS_RAW_DATA
                        | DOUBLE_VALUE_TYPE
                        | METRIC_TYPE_GAUGE
                        | METRIC_ORIGIN_OPEN_TELEMETRY,
                    double_values(12.5, 1),
                ),
                metric(
                    "delta_counter",
                    SUM | COUNT
                        | IS_RAW_DATA
                        | DOUBLE_VALUE_TYPE
                        | METRIC_TYPE_DELTA_COUNTER
                        | METRIC_ORIGIN_OPEN_TELEMETRY,
                    double_values(22.5, 1),
                ),
                metric(
                    "cumulative_counter",
                    SUM | COUNT
                        | IS_RAW_DATA
                        | METRIC_TYPE_CUMULATIVE_COUNTER
                        | METRIC_ORIGIN_OPEN_TELEMETRY,
                    unsigned_values(32, 1),
                ),
                metric(
                    "cumulative_up_down_counter",
                    SUM | COUNT
                        | IS_RAW_DATA
                        | DOUBLE_VALUE_TYPE
                        | METRIC_TYPE_CUMULATIVE_UP_DOWN_COUNTER
                        | METRIC_ORIGIN_OPEN_TELEMETRY,
                    double_values(-42.5, 1),
                ),
            ],
        };

        assert_fixture(
            packet,
            include_bytes!("fixtures/CompatibilityFixtureCoreMetricTypes.bin"),
        )
        .await;
    }

    /// Scenario: An unsigned metric contains two dimensions.
    /// Guarantees: Dimension values precede metadata strings in the intern table and match the C++ packet byte-for-byte.
    #[tokio::test]
    async fn matches_dimension_fixture() {
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![standard_metric(unsigned_values(100, 1), SUM | COUNT)],
        };

        assert_fixture(packet, include_bytes!("fixtures/MetricWithDimsULong.bin")).await;
    }

    /// Scenario: A metric timestamp is twelve seconds after the packet serialization timestamp.
    /// Guarantees: The negative signed base-128 time difference and complete packet match the C++ protocol v6 fixture.
    #[tokio::test]
    async fn matches_timestamp_fixture() {
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![Metric {
                time_bucket: DEFAULT_TIME_BUCKET as i64 + 12,
                namespace: "MetricNamespace".into(),
                name: "MetricName".to_string(),
                dimensions: Vec::new(),
                sampling_type: SUM | COUNT,
                values: unsigned_values(100, 1),
                exemplars: Vec::new(),
            }],
        };

        assert_fixture(
            packet,
            include_bytes!("fixtures/MetricTimeStampProtocol6.bin"),
        )
        .await;
    }

    /// Scenario: Raw double metrics use high-resolution timestamps from the C++ DeserializeRawTypedMetricsWithMilliseconds inputs, excluding its unsupported legacy raw histogram entry, with a supplied count of 1, 7, or none.
    /// Guarantees: Each metric writes a fixed count of 1 followed by its millisecond component, independent of the supplied count, and the packet matches the C++ protocol v6 fixture.
    #[tokio::test]
    async fn matches_high_resolution_timestamp_fixture() {
        let expected =
            include_bytes!("fixtures/CompatibilityFixtureRawTypedMetricsWithMilliseconds.bin");
        let metric = |values: [&str; 2], seconds: i64, sum: f64, milliseconds: u32| Metric {
            time_bucket: DEFAULT_TIME_BUCKET as i64 + seconds,
            namespace: "MetricNamespace".into(),
            name: "MetricName".to_string(),
            dimensions: vec![
                dimension("DimensionName1", values[0]),
                dimension("DimensionName2", values[1]),
            ],
            sampling_type: IS_RAW_DATA
                | SUM
                | COUNT
                | DOUBLE_VALUE_TYPE
                | HIGH_RESOLUTION_TIMESTAMP,
            values: MetricValues::Double(NumericValues {
                min: None,
                max: None,
                sum: Some(sum),
                count: Some(1),
                milliseconds: Some(milliseconds),
                histogram: None,
            }),
            exemplars: Vec::new(),
        };
        // C++ rounds each event time up to a whole-second bucket and records the event's millisecond component separately.
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![
                metric(["DimensionValue11", "DimensionValue21"], 2, 1.5, 450),
                metric(["DimensionValue11", "DimensionValue21"], 30, 2.5, 0),
                metric(["DimensionValue12", "DimensionValue22"], 62, 10.2, 0),
                metric(["DimensionValue12", "DimensionValue22"], 62, 20.3, 500),
            ],
        };

        // C++ always writes a count of 1 with millisecond precision, so the supplied count must not change the bytes.
        for count in [Some(1), Some(7), None] {
            let mut packet = packet.clone();
            for metric in &mut packet.metrics {
                let MetricValues::Double(values) = &mut metric.values else {
                    unreachable!("test metric should use double values");
                };
                values.count = count;
            }
            assert_fixture(packet, expected).await;
        }
    }

    /// Scenario: A histogram sampling flag is present without histogram data.
    /// Guarantees: The encoder removes the empty histogram flag like the C++ serializer.
    #[test]
    fn removes_empty_histogram_flag() {
        let metric = Metric {
            time_bucket: DEFAULT_TIME_BUCKET as i64,
            namespace: "namespace".into(),
            name: "metric".to_string(),
            dimensions: Vec::new(),
            sampling_type: SUM | COUNT | HISTOGRAM,
            values: unsigned_values(1, 1),
            exemplars: Vec::new(),
        };
        let mut writer = Writer::default();

        write_metric(&mut writer, &metric).expect("metric should encode");
        assert_eq!(
            read_unsigned_base128(writer.bytes()),
            u64::from(SUM | COUNT)
        );
    }

    /// Scenario: A metric carries the protocol-defined legacy raw histogram with or without buckets and the histogram flag.
    /// Guarantees: Validation and encoding return the unsupported-variant error instead of encoding or silently dropping the histogram.
    #[tokio::test]
    async fn rejects_unsupported_raw_histogram() {
        let raw_metric = |buckets: Vec<(u64, u32)>, sampling_type: u32| {
            standard_metric(
                MetricValues::Unsigned(NumericValues {
                    min: None,
                    max: None,
                    sum: Some(1),
                    count: Some(1),
                    milliseconds: None,
                    histogram: Some(MetricHistogram::Raw(buckets)),
                }),
                sampling_type,
            )
        };

        for (case, metric) in [
            ("flagged", raw_metric(vec![(1, 1)], SUM | COUNT | HISTOGRAM)),
            ("unflagged", raw_metric(vec![(1, 1)], SUM | COUNT)),
            ("empty", raw_metric(Vec::new(), SUM | COUNT | HISTOGRAM)),
        ] {
            let mut writer = Writer::default();
            assert_eq!(
                write_metric(&mut writer, &metric),
                Err(EncodeError::UnsupportedRawHistogram),
                "{case}"
            );
            assert!(writer.bytes().is_empty(), "{case}");
            assert_eq!(
                validate_metric(&metric, DEFAULT_TIME_BUCKET),
                Err(EncodeError::UnsupportedRawHistogram),
                "{case}"
            );
            assert_eq!(
                encode(&Packet {
                    current_time_bucket: DEFAULT_TIME_BUCKET,
                    metrics: vec![metric],
                })
                .await,
                Err(EncodeError::UnsupportedRawHistogram),
                "{case}"
            );
        }
    }

    /// Scenario: Histogram bodies contradict their normalized numeric or histogram metric type.
    /// Guarantees: Explicit and exponential bodies are rejected before emitting misleading sampling flags.
    #[test]
    fn rejects_incompatible_histogram_bodies() {
        let cases = [
            (
                standard_metric(
                    MetricValues::Unsigned(NumericValues {
                        min: None,
                        max: None,
                        sum: Some(1),
                        count: Some(1),
                        milliseconds: None,
                        histogram: Some(MetricHistogram::Explicit(vec![(1.0, 1)])),
                    }),
                    SUM | COUNT | HISTOGRAM | METRIC_TYPE_DELTA_HISTOGRAM,
                ),
                "explicit",
                SUM | COUNT | HISTOGRAM | METRIC_TYPE_DELTA_HISTOGRAM,
            ),
            (
                standard_metric(
                    MetricValues::Double(NumericValues {
                        min: None,
                        max: None,
                        sum: Some(1.0),
                        count: Some(1),
                        milliseconds: None,
                        histogram: Some(MetricHistogram::Exponential(ExponentialHistogram {
                            scale: 0,
                            zero_count: 0,
                            negative: Vec::new(),
                            positive: vec![(0, 1)],
                        })),
                    }),
                    SUM | COUNT | HISTOGRAM | METRIC_TYPE_DELTA_HISTOGRAM,
                ),
                "exponential",
                SUM | COUNT | HISTOGRAM | DOUBLE_VALUE_TYPE | METRIC_TYPE_DELTA_HISTOGRAM,
            ),
        ];

        for (metric, histogram, sampling_type) in cases {
            let mut writer = Writer::default();
            assert_eq!(
                write_metric(&mut writer, &metric),
                Err(EncodeError::IncompatibleHistogram {
                    histogram,
                    sampling_type,
                })
            );
            assert!(writer.bytes().is_empty());
        }
    }

    /// Scenario: An exponential histogram scalar count differs from the sum of its buckets.
    /// Guarantees: Encoding rejects the inconsistent histogram before emitting metric bytes.
    #[test]
    fn rejects_exponential_histogram_count_mismatch() {
        let metric = standard_metric(
            MetricValues::Double(NumericValues {
                min: None,
                max: None,
                sum: Some(1.0),
                count: Some(1),
                milliseconds: None,
                histogram: Some(MetricHistogram::Exponential(ExponentialHistogram {
                    scale: 0,
                    zero_count: 2,
                    negative: Vec::new(),
                    positive: Vec::new(),
                })),
            }),
            SUM | COUNT | HISTOGRAM | METRIC_TYPE_DELTA_EXPONENTIAL_HISTOGRAM,
        );
        let mut writer = Writer::default();

        assert_eq!(
            write_metric(&mut writer, &metric),
            Err(EncodeError::ExponentialHistogramCountMismatch {
                count: 1,
                bucket_count: 2,
            })
        );
        assert!(writer.bytes().is_empty());
    }

    /// Scenario: Exponential histogram bucket totals exceed u32::MAX but narrow to the scalar count.
    /// Guarantees: Validation applies u32 narrowing semantics and permits the metric to encode.
    #[test]
    fn accepts_narrowed_exponential_histogram_counts() {
        for (bucket_total, scalar_count) in [
            (u64::from(u32::MAX) + 1, 0),
            (u64::MAX, u64::from(u32::MAX)),
        ] {
            let metric = standard_metric(
                MetricValues::Double(NumericValues {
                    min: None,
                    max: None,
                    sum: Some(1.0),
                    count: Some(scalar_count),
                    milliseconds: None,
                    histogram: Some(MetricHistogram::Exponential(ExponentialHistogram {
                        scale: 0,
                        zero_count: bucket_total,
                        negative: Vec::new(),
                        positive: Vec::new(),
                    })),
                }),
                SUM | COUNT | HISTOGRAM | METRIC_TYPE_DELTA_EXPONENTIAL_HISTOGRAM,
            );
            let mut writer = Writer::default();

            write_metric(&mut writer, &metric)
                .expect("narrowed exponential histogram count should encode");
            assert!(!writer.bytes().is_empty());
        }
    }

    /// Scenario: An exponential histogram bucket total exceeds the scalar count's unsigned 64-bit range.
    /// Guarantees: Widened summation reports the exact total instead of wrapping before comparison.
    #[test]
    fn rejects_exponential_histogram_bucket_total_above_u64_range() {
        let metric = standard_metric(
            MetricValues::Double(NumericValues {
                min: None,
                max: None,
                sum: Some(1.0),
                count: Some(u64::MAX),
                milliseconds: None,
                histogram: Some(MetricHistogram::Exponential(ExponentialHistogram {
                    scale: 0,
                    zero_count: u64::MAX,
                    negative: Vec::new(),
                    positive: vec![(0, 1)],
                })),
            }),
            SUM | COUNT | HISTOGRAM | METRIC_TYPE_DELTA_EXPONENTIAL_HISTOGRAM,
        );
        let mut writer = Writer::default();

        assert_eq!(
            write_metric(&mut writer, &metric),
            Err(EncodeError::ExponentialHistogramCountMismatch {
                count: u64::MAX,
                bucket_count: u128::from(u64::MAX) + 1,
            })
        );
        assert!(writer.bytes().is_empty());
    }

    /// Scenario: Numeric type flags conflict with the typed metric value representation.
    /// Guarantees: Unsigned values clear double flags, while doubles set their type and recalculate integer storage.
    #[test]
    fn normalizes_numeric_type_flags() {
        let unsigned_metric = standard_metric(
            unsigned_values(1, 1),
            SUM | COUNT | DOUBLE_VALUE_TYPE | DOUBLE_VALUE_STORED_AS_LONG_TYPE,
        );
        let double_metric = standard_metric(
            double_values(1.5, 1),
            SUM | COUNT | DOUBLE_VALUE_STORED_AS_LONG_TYPE,
        );
        let mut unsigned_writer = Writer::default();
        let mut double_writer = Writer::default();

        write_metric(&mut unsigned_writer, &unsigned_metric).expect("metric should encode");
        write_metric(&mut double_writer, &double_metric).expect("metric should encode");

        assert_eq!(
            read_unsigned_base128(unsigned_writer.bytes()),
            u64::from(SUM | COUNT)
        );
        assert_eq!(
            read_unsigned_base128(double_writer.bytes()),
            u64::from(SUM | COUNT | DOUBLE_VALUE_TYPE)
        );
    }

    /// Scenario: Selected metric doubles contain generic NaN or positive/negative infinity.
    /// Guarantees: Encoding rejects every non-finite value except the supported stale-NaN sentinel.
    #[test]
    fn rejects_unsupported_non_finite_metric_values() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let metric = standard_metric(double_values(value, 1), SUM | COUNT);
            let mut writer = Writer::default();

            assert_eq!(
                write_metric(&mut writer, &metric),
                Err(EncodeError::InvalidDoubleValue {
                    field: "sum",
                    bits: value.to_bits(),
                })
            );
            assert!(writer.bytes().is_empty());
        }
    }

    /// Scenario: A selected metric sum uses the exact Prometheus stale-NaN representation.
    /// Guarantees: The sentinel remains accepted and is serialized with its original IEEE 754 bits.
    #[test]
    fn preserves_stale_nan_metric_value() {
        let value = f64::from_bits(STALE_NAN_BITS);
        let metric = standard_metric(double_values(value, 1), SUM | COUNT);
        let mut writer = Writer::default();

        write_metric(&mut writer, &metric).expect("stale NaN should encode");

        let mut position = 0;
        let sampling_type = read_unsigned_base128_at(writer.bytes(), &mut position) as u32;
        assert_eq!(
            sampling_type,
            SUM | COUNT | DOUBLE_VALUE_TYPE,
            "stale NaN must not use compact integer storage"
        );
        assert_eq!(
            u64::from_le_bytes(
                writer.bytes()[position..position + size_of::<u64>()]
                    .try_into()
                    .expect("double sum"),
            ),
            STALE_NAN_BITS
        );
    }

    /// Scenario: A delta non-monotonic sum uses Geneva's delta up-down-counter metric type.
    /// Guarantees: The encoder preserves the metric-type bits instead of dropping or rewriting them.
    #[test]
    fn preserves_delta_up_down_counter_type() {
        let metric = standard_metric(
            unsigned_values(1, 1),
            SUM | COUNT | METRIC_TYPE_DELTA_UP_DOWN_COUNTER,
        );
        let mut writer = Writer::default();

        write_metric(&mut writer, &metric).expect("metric should encode");

        assert_eq!(
            read_unsigned_base128(writer.bytes()),
            u64::from(SUM | COUNT | METRIC_TYPE_DELTA_UP_DOWN_COUNTER)
        );
    }

    /// Scenario: A sampling flag selects a scalar value that is absent.
    /// Guarantees: Encoding fails explicitly instead of producing a malformed packet.
    #[tokio::test]
    async fn rejects_missing_required_value() {
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![Metric {
                time_bucket: DEFAULT_TIME_BUCKET as i64,
                namespace: "namespace".into(),
                name: "metric".to_string(),
                dimensions: Vec::new(),
                sampling_type: SUM | COUNT,
                values: MetricValues::Unsigned(NumericValues {
                    min: None,
                    max: None,
                    sum: None,
                    count: Some(1),
                    milliseconds: None,
                    histogram: None,
                }),
                exemplars: Vec::new(),
            }],
        };

        assert_eq!(
            encode(&packet).await,
            Err(EncodeError::MissingValue {
                flag: SUM,
                field: "sum"
            })
        );
    }

    /// Scenario: A metric sampling type contains only one of the mandatory sum and count flags.
    /// Guarantees: Encoding rejects both incomplete combinations before writing metric bytes.
    #[test]
    fn rejects_sampling_type_missing_sum_or_count() {
        for sampling_type in [SUM, COUNT] {
            let metric = standard_metric(unsigned_values(1, 1), sampling_type);
            let mut writer = Writer::default();

            assert_eq!(
                write_metric(&mut writer, &metric),
                Err(EncodeError::MissingRequiredSamplingFlags {
                    sampling_type,
                    required_flags: SUM | COUNT,
                })
            );
            assert!(writer.bytes().is_empty());
        }
    }

    /// Scenario: A metric sets the HyperLogLog sketch flag without a supported sketch body model.
    /// Guarantees: Encoding rejects the unsupported flag instead of emitting a truncated metric payload.
    #[tokio::test]
    async fn rejects_unsupported_hyper_log_log_sketch() {
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![standard_metric(
                unsigned_values(1, 1),
                SUM | COUNT | HYPER_LOG_LOG_SKETCH,
            )],
        };

        assert_eq!(
            encode(&packet).await,
            Err(EncodeError::UnsupportedSamplingFlag {
                flag: HYPER_LOG_LOG_SKETCH,
            })
        );
    }

    /// Scenario: A high-resolution timestamp metric omits the count sampling flag required by the protocol.
    /// Guarantees: Encoding rejects the invalid flag combination before count and milliseconds lose alignment.
    #[tokio::test]
    async fn rejects_high_resolution_timestamp_without_count() {
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![standard_metric(
                MetricValues::Unsigned(NumericValues {
                    min: None,
                    max: None,
                    sum: Some(1),
                    count: None,
                    milliseconds: Some(500),
                    histogram: None,
                }),
                SUM | HIGH_RESOLUTION_TIMESTAMP,
            )],
        };

        assert_eq!(
            encode(&packet).await,
            Err(EncodeError::MissingRequiredSamplingFlag {
                flag: HIGH_RESOLUTION_TIMESTAMP,
                required_flag: COUNT,
            })
        );
    }

    /// Scenario: An OTLP-sized sample count exceeds Geneva's unsigned 32-bit count field.
    /// Guarantees: Encoding reports the exact protocol limit instead of truncating the count.
    #[tokio::test]
    async fn rejects_unrepresentable_count() {
        let count = u64::from(u32::MAX) + 1;
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![standard_metric(unsigned_values(1, count), SUM | COUNT)],
        };

        assert_eq!(
            encode(&packet).await,
            Err(EncodeError::ValueOverflow {
                field: "count",
                value: count,
                maximum: u64::from(u32::MAX),
            })
        );
    }

    /// Scenario: A high-resolution metric supplies a millisecond component outside one second.
    /// Guarantees: Encoding rejects the invalid component rather than publishing an ambiguous timestamp.
    #[tokio::test]
    async fn rejects_invalid_millisecond_component() {
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![standard_metric(
                MetricValues::Unsigned(NumericValues {
                    min: None,
                    max: None,
                    sum: Some(1),
                    count: Some(1),
                    milliseconds: Some(1_000),
                    histogram: None,
                }),
                SUM | COUNT | HIGH_RESOLUTION_TIMESTAMP,
            )],
        };

        assert_eq!(
            encode(&packet).await,
            Err(EncodeError::ValueOverflow {
                field: "milliseconds",
                value: 1_000,
                maximum: 999,
            })
        );
    }

    /// Scenario: Callers validate representative valid and invalid metrics before packet construction.
    /// Guarantees: The public metric validator returns the same result as encoding a one-metric packet.
    #[tokio::test]
    async fn validate_metric_matches_single_metric_packet_encoding() {
        let valid = standard_metric(unsigned_values(1, 1), SUM | COUNT);

        let mut missing_sum = valid.clone();
        let MetricValues::Unsigned(values) = &mut missing_sum.values else {
            unreachable!("test metric should use unsigned values");
        };
        values.sum = None;

        let invalid_histogram = standard_metric(
            MetricValues::Double(NumericValues {
                min: None,
                max: None,
                sum: Some(1.0),
                count: Some(0),
                milliseconds: None,
                histogram: Some(MetricHistogram::Exponential(ExponentialHistogram {
                    scale: 21,
                    zero_count: 0,
                    negative: Vec::new(),
                    positive: Vec::new(),
                })),
            }),
            SUM | COUNT | HISTOGRAM | METRIC_TYPE_DELTA_EXPONENTIAL_HISTOGRAM,
        );

        let mut invalid_exemplar = valid.clone();
        invalid_exemplar.sampling_type |= EXEMPLAR;
        invalid_exemplar.exemplars.push(MetricExemplar {
            value: 1.0,
            time_unix_nano: None,
            trace_id: None,
            span_id: None,
            sample_count: None,
            filtered_attributes: vec![
                ("key".to_string(), "value".to_string());
                usize::from(u8::MAX) + 1
            ],
        });

        for (case, current_time_bucket, metric) in [
            ("valid", DEFAULT_TIME_BUCKET, valid.clone()),
            ("missing scalar", DEFAULT_TIME_BUCKET, missing_sum),
            ("invalid histogram", DEFAULT_TIME_BUCKET, invalid_histogram),
            ("invalid exemplar", DEFAULT_TIME_BUCKET, invalid_exemplar),
            ("invalid packet timestamp", MAX_TIME_BUCKET + 1, valid),
        ] {
            let validation = validate_metric(&metric, current_time_bucket);
            let encoding = encode(&Packet {
                current_time_bucket,
                metrics: vec![metric],
            })
            .await
            .map(|_| ());

            assert_eq!(validation, encoding, "{case}");
        }
    }

    /// Scenario: Packet and metric whole-second buckets reach and exceed the protocol's maximum u64 tick value.
    /// Guarantees: The largest reconstructable bucket is accepted and either field rejects one additional second.
    #[tokio::test]
    async fn validates_whole_second_tick_boundary() {
        let _ = encode(&Packet {
            current_time_bucket: MAX_TIME_BUCKET,
            metrics: Vec::new(),
        })
        .await
        .expect("maximum packet time bucket should encode");

        assert_eq!(
            encode(&Packet {
                current_time_bucket: MAX_TIME_BUCKET + 1,
                metrics: Vec::new(),
            })
            .await,
            Err(EncodeError::TimestampOutOfRange {
                field: "packet",
                time_bucket: MAX_TIME_BUCKET + 1,
                milliseconds: 0,
            })
        );

        let packet = Packet {
            current_time_bucket: MAX_TIME_BUCKET,
            metrics: vec![Metric {
                time_bucket: (MAX_TIME_BUCKET + 1) as i64,
                namespace: "namespace".into(),
                name: "metric".to_string(),
                dimensions: Vec::new(),
                sampling_type: SUM | COUNT,
                values: unsigned_values(1, 1),
                exemplars: Vec::new(),
            }],
        };

        assert_eq!(
            encode(&packet).await,
            Err(EncodeError::TimestampOutOfRange {
                field: "metric",
                time_bucket: MAX_TIME_BUCKET + 1,
                milliseconds: 0,
            })
        );
    }

    /// Scenario: A metric at the maximum whole-second bucket uses the last valid and first invalid millisecond.
    /// Guarantees: Tick reconstruction accepts 955 milliseconds and rejects 956 before u64 overflow.
    #[tokio::test]
    async fn validates_high_resolution_tick_boundary() {
        let maximum_milliseconds = ((u64::MAX % TICKS_PER_SECOND) / TICKS_PER_MILLISECOND) as u32;
        assert_eq!(maximum_milliseconds, 955);

        let metric = |milliseconds| Metric {
            time_bucket: MAX_TIME_BUCKET as i64,
            namespace: "namespace".into(),
            name: "metric".to_string(),
            dimensions: Vec::new(),
            sampling_type: SUM | COUNT | HIGH_RESOLUTION_TIMESTAMP,
            values: MetricValues::Unsigned(NumericValues {
                min: None,
                max: None,
                sum: Some(1),
                count: Some(1),
                milliseconds: Some(milliseconds),
                histogram: None,
            }),
            exemplars: Vec::new(),
        };

        let _ = encode(&Packet {
            current_time_bucket: MAX_TIME_BUCKET,
            metrics: vec![metric(maximum_milliseconds)],
        })
        .await
        .expect("last reconstructable millisecond should encode");

        assert_eq!(
            encode(&Packet {
                current_time_bucket: MAX_TIME_BUCKET,
                metrics: vec![metric(maximum_milliseconds + 1)],
            })
            .await,
            Err(EncodeError::TimestampOutOfRange {
                field: "metric",
                time_bucket: MAX_TIME_BUCKET,
                milliseconds: maximum_milliseconds + 1,
            })
        );
    }

    /// Scenario: A metric time bucket predates the .NET epoch used by Geneva timestamps.
    /// Guarantees: Encoding rejects the negative bucket instead of producing a timestamp that wraps on decode.
    #[tokio::test]
    async fn rejects_negative_metric_time_bucket() {
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![Metric {
                time_bucket: -1,
                namespace: "namespace".into(),
                name: "metric".to_string(),
                dimensions: Vec::new(),
                sampling_type: SUM | COUNT,
                values: unsigned_values(1, 1),
                exemplars: Vec::new(),
            }],
        };

        assert_eq!(
            encode(&packet).await,
            Err(EncodeError::NegativeTimeBucket(-1))
        );
    }

    /// Scenario: A metric dimension value contains an embedded NUL character.
    /// Guarantees: Encoding rejects the invalid aggregation key instead of silently skipping the value.
    #[tokio::test]
    async fn rejects_nul_in_dimension_value() {
        let mut metric = standard_metric(unsigned_values(1, 1), SUM | COUNT);
        metric.dimensions[1].value = "invalid\0value".into();
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![metric],
        };

        assert_eq!(
            encode(&packet).await,
            Err(EncodeError::InvalidDimensionValue {
                metric_index: 0,
                dimension_index: 1,
            })
        );
    }

    /// Scenario: Metrics contain 74 and 75 original dimensions that would all be trimmed from the wire.
    /// Guarantees: The Geneva maximum is accepted, while one extra original dimension is rejected before trimming.
    #[tokio::test]
    async fn validates_original_dimension_count_limit() {
        let dimensions = |count| {
            (0..count)
                .map(|index| dimension("", &format!("ignored-{index}")))
                .collect::<Vec<_>>()
        };
        let mut accepted = standard_metric(unsigned_values(1, 1), SUM | COUNT);
        accepted.dimensions = dimensions(MAX_DIMENSIONS);
        let _ = encode(&Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![accepted],
        })
        .await
        .expect("74 dimensions should encode");

        let mut rejected = standard_metric(unsigned_values(1, 1), SUM | COUNT);
        rejected.dimensions = dimensions(MAX_DIMENSIONS + 1);
        assert_eq!(
            encode(&Packet {
                current_time_bucket: DEFAULT_TIME_BUCKET,
                metrics: vec![rejected],
            })
            .await,
            Err(EncodeError::DimensionCountOverflow {
                metric_index: 0,
                count: MAX_DIMENSIONS + 1,
                maximum: MAX_DIMENSIONS,
            })
        );
    }

    /// Scenario: Metric and dimension strings are exactly at and one character beyond protocol limits.
    /// Guarantees: Every maximum is accepted and oversized strings are rejected before interning.
    #[tokio::test]
    async fn validates_string_length_limits() {
        async fn assert_limit(
            field: &'static str,
            maximum: usize,
            set_value: impl Fn(&mut Metric, String),
        ) {
            let mut accepted = standard_metric(unsigned_values(1, 1), SUM | COUNT);
            set_value(&mut accepted, "a".repeat(maximum));
            let _ = encode(&Packet {
                current_time_bucket: DEFAULT_TIME_BUCKET,
                metrics: vec![accepted],
            })
            .await
            .expect("maximum string length should encode");

            let mut rejected = standard_metric(unsigned_values(1, 1), SUM | COUNT);
            set_value(&mut rejected, "a".repeat(maximum + 1));
            assert_eq!(
                encode(&Packet {
                    current_time_bucket: DEFAULT_TIME_BUCKET,
                    metrics: vec![rejected],
                })
                .await,
                Err(EncodeError::StringLengthOverflow {
                    field,
                    length: maximum + 1,
                    maximum,
                })
            );
        }

        assert_limit("metric name", MAX_METRIC_NAME_LENGTH, |metric, value| {
            metric.name = value;
        })
        .await;
        assert_limit(
            "dimension name",
            MAX_DIMENSION_NAME_LENGTH,
            |metric, value| {
                metric.dimensions[0].name = value.into();
            },
        )
        .await;
        assert_limit(
            "dimension value",
            MAX_DIMENSION_VALUE_LENGTH,
            |metric, value| {
                metric.dimensions[0].value = value.into();
            },
        )
        .await;
    }

    /// Scenario: A metric name contains non-BMP characters that occupy two UTF-16 code units each.
    /// Guarantees: String limits count UTF-16 code units rather than Unicode scalar values.
    #[tokio::test]
    async fn counts_string_limits_in_utf16_code_units() {
        let supplementary_character = "\u{1f600}";
        let mut accepted = standard_metric(unsigned_values(1, 1), SUM | COUNT);
        accepted.name = supplementary_character.repeat(MAX_METRIC_NAME_LENGTH / 2);
        let _ = encode(&Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![accepted],
        })
        .await
        .expect("512 UTF-16 code units should encode");

        let mut rejected = standard_metric(unsigned_values(1, 1), SUM | COUNT);
        rejected.name = supplementary_character.repeat(MAX_METRIC_NAME_LENGTH / 2 + 1);
        assert_eq!(
            encode(&Packet {
                current_time_bucket: DEFAULT_TIME_BUCKET,
                metrics: vec![rejected],
            })
            .await,
            Err(EncodeError::StringLengthOverflow {
                field: "metric name",
                length: MAX_METRIC_NAME_LENGTH + 2,
                maximum: MAX_METRIC_NAME_LENGTH,
            })
        );
    }

    /// Scenario: A packet is encoded with a protocol header and checksum.
    /// Guarantees: Version, serializer flags, and CRC32 match the documented Geneva packet layout.
    #[tokio::test]
    async fn writes_version_flags_and_crc() {
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![standard_metric(unsigned_values(1, 1), SUM | COUNT)],
        };
        let bytes = encode(&packet).await.expect("packet should encode");

        assert_eq!(
            u16::from_le_bytes(bytes[0..2].try_into().expect("version field")),
            PROTOCOL_VERSION
        );
        assert_eq!(
            u32::from_le_bytes(bytes[6..10].try_into().expect("serializer flags")),
            TYPE_SERIALIZER_FLAGS
        );
        assert_eq!(
            u32::from_le_bytes(bytes[2..6].try_into().expect("CRC field")),
            crc32fast::hash(&bytes[CRC_INPUT_OFFSET..])
        );
    }

    /// Scenario: Borrowed strings are interned with a duplicate after a distinct value.
    /// Guarantees: Duplicate lookups reuse the original index and first-seen ordering stores each unique string once.
    #[test]
    fn borrowed_string_interning_reuses_indexes_and_preserves_order() {
        let mut interner = OrderedInterner::<&str>::default();
        let mut encoded_bytes = 0;

        assert_eq!(
            interner
                .intern_borrowed("namespace", &mut encoded_bytes)
                .expect("first string should intern"),
            0
        );
        assert_eq!(
            interner
                .intern_borrowed("metric", &mut encoded_bytes)
                .expect("second string should intern"),
            1
        );
        assert_eq!(
            interner
                .intern_borrowed("namespace", &mut encoded_bytes)
                .expect("duplicate string should reuse its index"),
            0
        );
        assert_eq!(interner.into_values(), ["namespace", "metric"]);
    }

    /// Scenario: Two metrics have identical namespace, name, and dimension names but different values.
    /// Guarantees: Metadata is interned once while each distinct dimension value remains in the string table.
    #[tokio::test]
    async fn interns_shared_metadata_and_distinct_values() {
        let metric = |value: &str| Metric {
            time_bucket: DEFAULT_TIME_BUCKET as i64,
            namespace: "namespace".into(),
            name: "metric".to_string(),
            dimensions: vec![dimension("region", value)],
            sampling_type: SUM | COUNT,
            values: unsigned_values(1, 1),
            exemplars: Vec::new(),
        };
        let bytes = encode(&Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![metric("east"), metric("west")],
        })
        .await
        .expect("packet should encode");

        let mut metadata_position = read_u64(&bytes, 10) as usize;
        assert_eq!(read_unsigned_base128_at(&bytes, &mut metadata_position), 1);
        assert_eq!(
            read_string_table(&bytes)
                .into_iter()
                .map(|(_, value)| value)
                .collect::<Vec<_>>(),
            ["namespace", "metric", "region", "east", "west"]
        );
    }

    /// Scenario: Two metrics emit the same non-empty dimension names but have different original name lists.
    /// Guarantees: Empty-name trimming does not collapse distinct metadata identities into one index.
    #[tokio::test]
    async fn preserves_original_dimension_names_for_metadata_identity() {
        let mut with_empty_name = standard_metric(unsigned_values(1, 1), SUM | COUNT);
        with_empty_name.dimensions = vec![dimension("", "ignored"), dimension("region", "east")];
        let mut without_empty_name = standard_metric(unsigned_values(1, 1), SUM | COUNT);
        without_empty_name.dimensions = vec![dimension("region", "west")];

        let bytes = encode(&Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![with_empty_name, without_empty_name],
        })
        .await
        .expect("packet should encode");

        let mut metadata_position = read_u64(&bytes, 10) as usize;
        assert_eq!(read_unsigned_base128_at(&bytes, &mut metadata_position), 2);
        assert!(
            !read_string_table(&bytes)
                .into_iter()
                .any(|(_, value)| value.is_empty() || value == "ignored")
        );
    }

    /// Scenario: A metric contains a dimension with an empty name.
    /// Guarantees: The invalid dimension name and its value are omitted from metadata and string tables.
    #[tokio::test]
    async fn omits_empty_dimension_names_and_values() {
        let mut metric = standard_metric(unsigned_values(1, 1), SUM | COUNT);
        metric.dimensions = vec![dimension("", "ignored")];
        let bytes = encode(&Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![metric],
        })
        .await
        .expect("packet should encode");

        let mut metadata_position = read_u64(&bytes, 10) as usize;
        assert_eq!(read_unsigned_base128_at(&bytes, &mut metadata_position), 1);
        let _namespace_index = read_unsigned_base128_at(&bytes, &mut metadata_position);
        let _name_index = read_unsigned_base128_at(&bytes, &mut metadata_position);
        assert_eq!(read_unsigned_base128_at(&bytes, &mut metadata_position), 0);
        assert_eq!(
            read_string_table(&bytes)
                .into_iter()
                .map(|(_, value)| value)
                .collect::<Vec<_>>(),
            ["MetricNamespace", "MetricName"]
        );
    }

    /// Scenario: A metric name contains a non-ASCII character represented by an ASCII Rust escape.
    /// Guarantees: String-table lengths count UTF-8 bytes rather than Unicode scalar values.
    #[tokio::test]
    async fn writes_utf8_string_lengths_in_bytes() {
        let mut metric = standard_metric(unsigned_values(1, 1), SUM | COUNT);
        metric.name = "m\u{00e9}tric".to_string();
        let bytes = encode(&Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![metric],
        })
        .await
        .expect("packet should encode");

        let (_, name) = &read_string_table(&bytes)[1];
        assert_eq!(name, "m\u{00e9}tric");
        assert_eq!(name.len(), 7);
        assert_eq!(name.chars().count(), 6);
    }
}
