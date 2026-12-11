// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Histogram encoding for the Geneva Metrics ingestion protocol.

use super::model::*;
use super::writer::{Writer, signed_base128_size, unsigned_base128_size};

const MIN_EXPONENTIAL_HISTOGRAM_SCALE: i8 = i8::MIN;
const MAX_EXPONENTIAL_HISTOGRAM_SCALE: i8 = 20;
const MAX_EXPONENTIAL_HISTOGRAM_BUCKETS_PER_RANGE: usize = 1_280;

pub(super) fn validate_histogram_encoding(histogram: &MetricHistogram) -> Result<(), EncodeError> {
    match histogram {
        MetricHistogram::Raw(_) => Err(EncodeError::UnsupportedRawHistogram),
        MetricHistogram::Explicit(buckets) => validate_explicit_histogram(buckets),
        MetricHistogram::Exponential(histogram) => validate_exponential_histogram(histogram),
    }
}

pub(super) fn write_histogram(
    writer: &mut Writer,
    histogram: &MetricHistogram,
    sampling_type: u32,
) -> Result<(), EncodeError> {
    let cumulative = matches!(
        sampling_type & METRIC_TYPE_MASK,
        METRIC_TYPE_CUMULATIVE_HISTOGRAM | METRIC_TYPE_CUMULATIVE_EXPONENTIAL_HISTOGRAM
    );
    match histogram {
        MetricHistogram::Raw(_) => Err(EncodeError::UnsupportedRawHistogram),
        MetricHistogram::Explicit(buckets) => write_explicit_histogram(writer, buckets, cumulative),
        MetricHistogram::Exponential(histogram) => {
            write_exponential_histogram(writer, histogram, cumulative)
        }
    }
}

fn write_explicit_histogram(
    writer: &mut Writer,
    buckets: &[(f64, u32)],
    cumulative: bool,
) -> Result<(), EncodeError> {
    let prefix_position = writer.reserve(size_of::<u32>());
    writer.write_unsigned_base128(buckets.len() as u64);
    let mut previous_count = None;
    for &(boundary, count) in buckets {
        writer.write_f64(boundary);
        if let Some(previous_count) = previous_count {
            writer.write_signed_base128(wrapping_i32_count_delta(count, previous_count));
        } else {
            writer.write_unsigned_base128(count as u64);
        }
        previous_count = Some(count);
    }
    debug_assert_eq!(
        explicit_histogram_body_size(buckets),
        Ok(writer.len() - prefix_position - size_of::<u32>())
    );
    let format = HISTOGRAM_FORMAT_DOUBLE
        | if cumulative {
            HISTOGRAM_FORMAT_CUMULATIVE
        } else {
            0
        };
    finish_histogram_prefix(writer, prefix_position, format)
}

fn validate_explicit_histogram(buckets: &[(f64, u32)]) -> Result<(), EncodeError> {
    validate_histogram_body_size(explicit_histogram_body_size(buckets)?)
}

/// Returns the exact explicit histogram body size written after the 4-byte prefix.
fn explicit_histogram_body_size(buckets: &[(f64, u32)]) -> Result<usize, EncodeError> {
    let mut size = buckets
        .len()
        .checked_mul(size_of::<f64>())
        .and_then(|size| size.checked_add(unsigned_base128_size(buckets.len() as u64)))
        .ok_or(EncodeError::LengthCalculationOverflow { field: "histogram" })?;
    let mut previous_count = None;
    for &(_, count) in buckets {
        let count_size = if let Some(previous_count) = previous_count {
            signed_base128_size(wrapping_i32_count_delta(count, previous_count))
        } else {
            unsigned_base128_size(count as u64)
        };
        size = size
            .checked_add(count_size)
            .ok_or(EncodeError::LengthCalculationOverflow { field: "histogram" })?;
        previous_count = Some(count);
    }
    Ok(size)
}

fn write_exponential_histogram(
    writer: &mut Writer,
    histogram: &ExponentialHistogram,
    cumulative: bool,
) -> Result<(), EncodeError> {
    validate_exponential_histogram(histogram)?;
    let negative_count = histogram
        .negative
        .iter()
        .filter(|(_, count)| *count != 0)
        .count();
    let positive_count = histogram
        .positive
        .iter()
        .filter(|(_, count)| *count != 0)
        .count();
    let prefix_position = writer.reserve(size_of::<u32>());
    writer.write_u8(histogram.scale as u8);
    let mut distribution = 0;
    if histogram.zero_count > 0 {
        distribution |= EXPONENTIAL_ZERO_RANGE;
    }
    if negative_count != 0 {
        distribution |= EXPONENTIAL_NEGATIVE_RANGE;
    }
    if positive_count != 0 {
        distribution |= EXPONENTIAL_POSITIVE_RANGE;
    }
    writer.write_u8(distribution);

    if histogram.zero_count > 0 {
        writer.write_unsigned_base128(histogram.zero_count);
    }
    if negative_count != 0 {
        writer.write_unsigned_base128(negative_count as u64);
    }
    if positive_count != 0 {
        writer.write_unsigned_base128(positive_count as u64);
    }

    write_exponential_buckets(writer, histogram.negative.iter().rev().copied())?;
    write_exponential_buckets(writer, histogram.positive.iter().copied())?;

    let format = HISTOGRAM_FORMAT_EXPONENTIAL
        | if cumulative {
            HISTOGRAM_FORMAT_CUMULATIVE
        } else {
            0
        };
    finish_histogram_prefix(writer, prefix_position, format)
}

fn validate_exponential_histogram(histogram: &ExponentialHistogram) -> Result<(), EncodeError> {
    if !(MIN_EXPONENTIAL_HISTOGRAM_SCALE..=MAX_EXPONENTIAL_HISTOGRAM_SCALE)
        .contains(&histogram.scale)
    {
        return Err(EncodeError::ExponentialHistogramScaleOutOfRange {
            scale: histogram.scale,
            minimum: MIN_EXPONENTIAL_HISTOGRAM_SCALE,
            maximum: MAX_EXPONENTIAL_HISTOGRAM_SCALE,
        });
    }
    let negative_count = histogram
        .negative
        .iter()
        .filter(|(_, count)| *count != 0)
        .count();
    let positive_count = histogram
        .positive
        .iter()
        .filter(|(_, count)| *count != 0)
        .count();
    validate_exponential_bucket_count("negative", negative_count)?;
    validate_exponential_bucket_count("positive", positive_count)?;
    validate_exponential_buckets(histogram.negative.iter().rev().copied())?;
    validate_exponential_buckets(histogram.positive.iter().copied())
}

fn validate_exponential_bucket_count(range: &'static str, count: usize) -> Result<(), EncodeError> {
    if count > MAX_EXPONENTIAL_HISTOGRAM_BUCKETS_PER_RANGE {
        return Err(EncodeError::ExponentialHistogramBucketCountOverflow {
            range,
            count,
            maximum: MAX_EXPONENTIAL_HISTOGRAM_BUCKETS_PER_RANGE,
        });
    }
    Ok(())
}

fn validate_exponential_buckets(
    buckets: impl Iterator<Item = (i32, u64)>,
) -> Result<(), EncodeError> {
    let mut previous = None;
    for (exponent, count) in buckets.filter(|(_, count)| *count != 0) {
        if let Some((previous_exponent, previous_count)) = previous {
            let exponent_delta = i64::from(exponent) - i64::from(previous_exponent);
            let _ = checked_i32_delta("exponential histogram bucket exponent", exponent_delta)?;
            let _ = wrapping_i64_count_delta(count, previous_count)?;
        }
        previous = Some((exponent, count));
    }
    Ok(())
}

fn write_exponential_buckets(
    writer: &mut Writer,
    buckets: impl Iterator<Item = (i32, u64)>,
) -> Result<(), EncodeError> {
    let mut previous = None;
    for (exponent, count) in buckets.filter(|(_, count)| *count != 0) {
        if let Some((previous_exponent, previous_count)) = previous {
            let exponent_delta = i64::from(exponent) - i64::from(previous_exponent);
            writer.write_signed_base128(checked_i32_delta(
                "exponential histogram bucket exponent",
                exponent_delta,
            )?);
            let count_delta = wrapping_i64_count_delta(count, previous_count)?;
            writer.write_signed_base128(count_delta);
        } else {
            writer.write_signed_base128(i64::from(exponent));
            writer.write_unsigned_base128(count);
        }
        previous = Some((exponent, count));
    }
    Ok(())
}

fn wrapping_i32_count_delta(count: u32, previous_count: u32) -> i64 {
    i64::from(count.wrapping_sub(previous_count) as i32)
}

fn wrapping_i64_count_delta(count: u64, previous_count: u64) -> Result<i64, EncodeError> {
    let delta = count.wrapping_sub(previous_count) as i64;
    if delta == i64::MIN {
        return Err(EncodeError::ExponentialHistogramCountDeltaOverflow {
            previous_count,
            count,
        });
    }
    Ok(delta)
}

fn checked_i32_delta(field: &'static str, delta: i64) -> Result<i64, EncodeError> {
    i32::try_from(delta)
        .map(i64::from)
        .map_err(|_| EncodeError::HistogramDeltaOverflow { field, delta })
}

fn validate_histogram_body_size(length: usize) -> Result<(), EncodeError> {
    if length > HISTOGRAM_SIZE_MASK as usize {
        return Err(EncodeError::LengthOverflow {
            field: "histogram",
            length,
            maximum: HISTOGRAM_SIZE_MASK as usize,
        });
    }
    Ok(())
}

fn finish_histogram_prefix(
    writer: &mut Writer,
    prefix_position: usize,
    format: u32,
) -> Result<(), EncodeError> {
    let length = writer.len() - prefix_position - size_of::<u32>();
    validate_histogram_body_size(length)?;
    writer.write_u32_at(prefix_position, format | length as u32);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::super::writer::Writer;
    use super::*;

    /// Scenario: The protocol-defined legacy raw histogram is passed directly to histogram validation and writing.
    /// Guarantees: Both paths return the unsupported-variant error and the writer emits no histogram bytes.
    #[test]
    fn rejects_unsupported_raw_histogram() {
        let histogram = MetricHistogram::Raw(vec![(10, 5)]);
        let mut writer = Writer::default();

        assert_eq!(
            validate_histogram_encoding(&histogram),
            Err(EncodeError::UnsupportedRawHistogram)
        );
        assert_eq!(
            write_histogram(&mut writer, &histogram, 0),
            Err(EncodeError::UnsupportedRawHistogram)
        );
        assert!(writer.bytes().is_empty());
    }

    /// Scenario: A cumulative explicit histogram contains multiple double boundaries and a decreasing count.
    /// Guarantees: The prefix carries double and cumulative flags while later counts use signed deltas.
    #[test]
    fn encodes_cumulative_explicit_histogram() {
        let mut writer = Writer::default();

        write_histogram(
            &mut writer,
            &MetricHistogram::Explicit(vec![(1.5, 10), (2.5, 7)]),
            METRIC_TYPE_CUMULATIVE_HISTOGRAM,
        )
        .expect("explicit histogram should encode");

        let mut expected = vec![
            0x13, 0x00, 0x00, 0xa0, // Double, cumulative, and body length.
            0x02, // Bucket count.
        ];
        expected.extend_from_slice(&1.5_f64.to_le_bytes());
        expected.push(0x0a);
        expected.extend_from_slice(&2.5_f64.to_le_bytes());
        expected.push(0x43); // Count delta -3.
        assert_eq!(writer.finish(), expected);
    }

    /// Scenario: Consecutive explicit histogram bucket counts span the full unsigned 32-bit range.
    /// Guarantees: Count subtraction wraps to the signed 32-bit wire delta.
    #[test]
    fn wraps_explicit_histogram_count_delta() {
        let mut writer = Writer::default();

        write_histogram(
            &mut writer,
            &MetricHistogram::Explicit(vec![(0.0, 0), (1.0, u32::MAX)]),
            0,
        )
        .expect("full-width count transition should encode");

        assert_eq!(writer.finish().last(), Some(&0x41));
    }

    /// Scenario: Explicit histograms use multi-byte bucket counts, first counts, and positive, negative, and wrapping count deltas.
    /// Guarantees: Pre-write validation calculates exactly the serialized body length and accepts these in-limit bodies.
    #[test]
    fn calculates_exact_explicit_histogram_body_size() {
        let with_counts = |counts: &[u32]| {
            counts
                .iter()
                .enumerate()
                .map(|(index, count)| (index as f64, *count))
                .collect::<Vec<_>>()
        };
        for buckets in [
            Vec::new(),
            with_counts(&[127]),
            with_counts(&[128]),
            with_counts(&[u32::MAX]),
            // Count deltas +63, +64, -63, -64, +8191, and +8193 cross signed base-128 byte boundaries.
            with_counts(&[0, 63, 127, 64, 0, 8_191, 16_384]),
            // Count deltas wrap to -1, +1, and i32::MIN.
            with_counts(&[0, u32::MAX, 0, 1 << 31]),
            // A 128-bucket histogram needs a two-byte bucket count.
            vec![(1.0, 1); 128],
        ] {
            let mut writer = Writer::default();
            write_histogram(&mut writer, &MetricHistogram::Explicit(buckets.clone()), 0)
                .expect("explicit histogram should encode");

            assert_eq!(
                explicit_histogram_body_size(&buckets),
                Ok(writer.len() - size_of::<u32>()),
                "{buckets:?}"
            );
            assert_eq!(
                validate_histogram_encoding(&MetricHistogram::Explicit(buckets)),
                Ok(())
            );
        }
    }

    /// Scenario: A histogram body is exactly the 28-bit protocol maximum or one byte larger.
    /// Guarantees: The check shared by pre-write validation and prefix finalization accepts the maximum and rejects the larger body with LengthOverflow.
    #[test]
    fn validates_histogram_body_size_boundary() {
        let maximum = HISTOGRAM_SIZE_MASK as usize;

        assert_eq!(validate_histogram_body_size(maximum), Ok(()));
        assert_eq!(
            validate_histogram_body_size(maximum + 1),
            Err(EncodeError::LengthOverflow {
                field: "histogram",
                length: maximum + 1,
                maximum,
            })
        );
    }

    /// Scenario: A cumulative exponential histogram has zero, negative, positive, and empty sparse buckets.
    /// Guarantees: Distribution flags and counts exclude empty buckets, negative exponents reverse, and both ranges delta encode.
    #[test]
    fn encodes_all_exponential_histogram_ranges() {
        let mut writer = Writer::default();

        write_histogram(
            &mut writer,
            &MetricHistogram::Exponential(ExponentialHistogram {
                scale: -2,
                zero_count: 4,
                negative: vec![(-5, 2), (-4, 0), (-2, 5)],
                positive: vec![(1, 3), (2, 0), (4, 8)],
            }),
            METRIC_TYPE_CUMULATIVE_EXPONENTIAL_HISTOGRAM,
        )
        .expect("exponential histogram should encode");

        assert_eq!(
            writer.finish(),
            vec![
                0x0d, 0x00, 0x00, 0xc0, // Exponential, cumulative, and body length.
                0xfe, // Scale -2.
                0x19, // Positive, zero, and negative ranges.
                0x04, // Zero count.
                0x02, 0x02, // Non-zero negative and positive bucket counts.
                0x42, 0x05, // First negative exponent -2 and count 5.
                0x43, 0x43, // Negative exponent and count deltas -3.
                0x01, 0x03, // First positive exponent 1 and count 3.
                0x03, 0x05, // Positive exponent delta 3 and count delta 5.
            ]
        );
    }

    /// Scenario: Exponential histogram scales cover the serialized i8 range and exceed the protocol's maximum input scale.
    /// Guarantees: Post-downscale negative values encode through i8::MIN, while scale 21 is rejected.
    #[test]
    fn validates_exponential_histogram_scale_boundaries() {
        for scale in [
            MIN_EXPONENTIAL_HISTOGRAM_SCALE,
            -12,
            MAX_EXPONENTIAL_HISTOGRAM_SCALE,
        ] {
            let mut writer = Writer::default();
            write_histogram(
                &mut writer,
                &MetricHistogram::Exponential(ExponentialHistogram {
                    scale,
                    zero_count: 0,
                    negative: Vec::new(),
                    positive: Vec::new(),
                }),
                METRIC_TYPE_DELTA_EXPONENTIAL_HISTOGRAM,
            )
            .expect("boundary scale should encode");
        }

        let scale = MAX_EXPONENTIAL_HISTOGRAM_SCALE + 1;
        let mut writer = Writer::default();
        assert_eq!(
            write_histogram(
                &mut writer,
                &MetricHistogram::Exponential(ExponentialHistogram {
                    scale,
                    zero_count: 0,
                    negative: Vec::new(),
                    positive: Vec::new(),
                }),
                METRIC_TYPE_DELTA_EXPONENTIAL_HISTOGRAM,
            ),
            Err(EncodeError::ExponentialHistogramScaleOutOfRange {
                scale,
                minimum: MIN_EXPONENTIAL_HISTOGRAM_SCALE,
                maximum: MAX_EXPONENTIAL_HISTOGRAM_SCALE,
            })
        );
        assert!(writer.bytes().is_empty());
    }

    /// Scenario: Positive and negative exponential ranges contain 1,280 or 1,281 non-zero buckets.
    /// Guarantees: Each range accepts the backend maximum and rejects one additional bucket before writing.
    #[test]
    fn validates_exponential_histogram_bucket_count_boundaries() {
        for negative in [false, true] {
            let range = if negative { "negative" } else { "positive" };
            for (count, should_encode) in [
                (MAX_EXPONENTIAL_HISTOGRAM_BUCKETS_PER_RANGE, true),
                (MAX_EXPONENTIAL_HISTOGRAM_BUCKETS_PER_RANGE + 1, false),
            ] {
                let buckets = (0..count as i32)
                    .map(|exponent| (exponent, 1))
                    .collect::<Vec<_>>();
                let histogram = ExponentialHistogram {
                    scale: 0,
                    zero_count: 0,
                    negative: if negative {
                        buckets.clone()
                    } else {
                        Vec::new()
                    },
                    positive: if negative { Vec::new() } else { buckets },
                };
                let mut writer = Writer::default();
                let result = write_histogram(
                    &mut writer,
                    &MetricHistogram::Exponential(histogram),
                    METRIC_TYPE_DELTA_EXPONENTIAL_HISTOGRAM,
                );

                if should_encode {
                    result.expect("backend bucket limit should encode");
                } else {
                    assert_eq!(
                        result,
                        Err(EncodeError::ExponentialHistogramBucketCountOverflow {
                            range,
                            count,
                            maximum: MAX_EXPONENTIAL_HISTOGRAM_BUCKETS_PER_RANGE,
                        })
                    );
                    assert!(writer.bytes().is_empty());
                }
            }
        }
    }

    /// Scenario: Consecutive exponential histogram buckets span the complete i32 exponent range.
    /// Guarantees: Encoding rejects the exponent delta instead of overflowing or exceeding the protocol field.
    #[test]
    fn rejects_exponential_histogram_exponent_delta_outside_i32_range() {
        let mut writer = Writer::default();
        let delta = i64::from(i32::MAX) - i64::from(i32::MIN);

        assert_eq!(
            write_exponential_buckets(&mut writer, [(i32::MIN, 1), (i32::MAX, 2)].into_iter()),
            Err(EncodeError::HistogramDeltaOverflow {
                field: "exponential histogram bucket exponent",
                delta,
            })
        );
    }

    /// Scenario: Consecutive exponential histogram counts cross the unsigned 64-bit wrap boundary.
    /// Guarantees: Wrapping subtraction emits the resulting positive signed delta.
    #[test]
    fn wraps_exponential_histogram_count_delta() {
        let mut writer = Writer::default();

        write_exponential_buckets(&mut writer, [(0, u64::MAX), (1, 1)].into_iter())
            .expect("wrapped exponential count delta should encode");

        assert_eq!(writer.finish().last(), Some(&0x02));
    }

    /// Scenario: Consecutive exponential histogram bucket counts have a delta of exactly i64::MIN.
    /// Guarantees: Encoding rejects the endpoint that the sign-magnitude writer cannot represent.
    #[test]
    fn rejects_exponential_histogram_count_delta_at_i64_min() {
        let mut writer = Writer::default();
        let previous_count = (1_u64 << 63) + 1;

        assert_eq!(
            write_exponential_buckets(&mut writer, [(0, previous_count), (1, 1)].into_iter()),
            Err(EncodeError::ExponentialHistogramCountDeltaOverflow {
                previous_count,
                count: 1,
            })
        );
    }

    /// Scenario: A delta explicit histogram contains one double boundary and one count.
    /// Guarantees: Scalar values, histogram prefix, boundary encoding, dictionaries, and CRC match the C++ packet.
    #[tokio::test]
    async fn matches_explicit_histogram_fixture() {
        let values = MetricValues::Double(NumericValues {
            min: Some(12.34),
            max: Some(12.34),
            sum: Some(12.34),
            count: Some(1),
            milliseconds: None,
            histogram: Some(MetricHistogram::Explicit(vec![(12.34, 1)])),
        });
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![standard_metric(
                values,
                MIN | MAX
                    | SUM
                    | COUNT
                    | HISTOGRAM
                    | DOUBLE_VALUE_TYPE
                    | METRIC_TYPE_DELTA_HISTOGRAM,
            )],
        };

        assert_fixture(
            packet,
            include_bytes!("fixtures/MinMaxHistoExplicitMetricDouble.bin"),
        )
        .await;
    }

    /// Scenario: A delta exponential histogram contains one positive bucket.
    /// Guarantees: Scale, distribution flags, sparse bucket encoding, scalar values, and packet framing match C++.
    #[tokio::test]
    async fn matches_exponential_histogram_fixture() {
        let values = MetricValues::Double(NumericValues {
            min: Some(12.34),
            max: Some(12.34),
            sum: Some(12.34),
            count: Some(1),
            milliseconds: None,
            histogram: Some(MetricHistogram::Exponential(ExponentialHistogram {
                scale: 1,
                zero_count: 0,
                negative: Vec::new(),
                positive: vec![(7, 1)],
            })),
        });
        let packet = Packet {
            current_time_bucket: DEFAULT_TIME_BUCKET,
            metrics: vec![standard_metric(
                values,
                MIN | MAX
                    | SUM
                    | COUNT
                    | HISTOGRAM
                    | DOUBLE_VALUE_TYPE
                    | METRIC_TYPE_DELTA_EXPONENTIAL_HISTOGRAM,
            )],
        };

        assert_fixture(
            packet,
            include_bytes!("fixtures/MinMaxHistoExponentialMetricDouble.bin"),
        )
        .await;
    }
}
