// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! This module focuses on taking a filter definition for Logs and building a filter
//! as a BooleanArray for the Logs, ResourceAttr, and LogsAttr OTAP Record Batches

use crate::arrays::{
    get_optional_array_from_struct_array_from_record_batch, get_required_array_from_struct_array,
    get_required_struct_array,
};
use crate::otap::OtapArrowRecords;
use crate::otap::error::{Error, Result};
use crate::otap::filter::{
    AttrMatcher, IdBitmapPool, MatchMode, Pattern, ValueMatcher, combine_masks, filter_otap_batch,
    nulls_to_false, parents_with_matching_attrs, records_with_matching_resource,
};
use crate::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use crate::schema::consts;
use arrow::array::{BooleanArray, Float64Array, Int32Array, Int64Array, RecordBatch};
use arrow::buffer::BooleanBuffer;

/// Describes which logs should be kept or excluded from a batch. Includes are
/// processed first, then the excludes are applied to the remaining records.
#[derive(Debug, Clone)]
pub struct LogFilter {
    // Include match properties describe logs that should be retained and are
    // applied first
    include: Option<LogMatchProperties>,
    // Exclude match properties describe logs that should be excluded and are
    // applied second.
    exclude: Option<LogMatchProperties>,
}

/// Compiled set of log properties to match against.
#[derive(Debug, Clone)]
pub struct LogMatchProperties {
    // ResourceAttributes defines a list of possible resource attributes to match logs against.
    // A match occurs if any resource attribute matches all expressions in this given list.
    resource_attributes: Vec<AttrMatcher>,

    // RecordAttributes defines a list of possible record attributes to match logs against.
    // A match occurs if any record attribute matches at least one expression in this given list.
    record_attributes: Vec<AttrMatcher>,

    // SeverityTexts is a list of patterns that the LogRecord's severity text field must match
    // against.
    severity_texts: Vec<Pattern>,

    // SeverityNumberProperties defines how to match against a log record's SeverityNumber, if defined.
    severity_number: Option<LogSeverityNumberMatchProperties>,

    // LogBodies is a list of values that the LogRecord's body field must match
    // against.
    bodies: Vec<ValueMatcher>,
}

/// LogSeverityNumberMatchProperties specifies the requirements needed to match on the log severity field
#[derive(Debug, Clone)]
pub struct LogSeverityNumberMatchProperties {
    // Min is the minimum severity needed for the log record to match.
    // This corresponds to the short names specified here:
    // https://github.com/open-telemetry/opentelemetry-specification/blob/main/specification/logs/data-model.md#displaying-severity
    // this field is case-insensitive ("INFO" == "info")
    min: i32,
    // MatchUndefined lets logs records with "unknown" severity match.
    // If MinSeverity is not set, this field is ignored, as fields are not matched based on severity.
    match_undefined: bool,
}

impl LogFilter {
    /// create a new log filter
    #[must_use]
    pub const fn new(
        include: Option<LogMatchProperties>,
        exclude: Option<LogMatchProperties>,
    ) -> Self {
        Self { include, exclude }
    }

    /// take a logs payload and return the filtered result
    ///
    /// Include rules keep records that match all of their configured criteria
    /// and exclude rules drop records that match any of theirs. Child batches
    /// keep only rows whose parent is kept.
    ///
    /// `pool` is borrowed from the caller so that paged-bitmap allocations are
    /// reused across batches. See [`crate::otap::filter::IdBitmapPool`].
    ///
    /// returns tuple of (filtered batch, logs_consumed, logs_filtered)
    pub fn filter(
        &self,
        logs_payload: OtapArrowRecords,
        pool: &mut IdBitmapPool,
    ) -> Result<(OtapArrowRecords, u64, u64)> {
        if logs_payload.num_items() == 0 {
            return Ok((logs_payload, 0, 0));
        }
        let num_logs = logs_payload
            .get(ArrowPayloadType::Logs)
            // Safety: We check at the top of this function whether the
            // number of items is 0 and return early. Items > 0 implies a
            // root record batch is present.
            .expect("Logs payload has a root record")
            .num_rows();

        // Combine the include and exclude matches into a single keep mask,
        // avoiding an all-true allocation when only one side is configured.
        let mut keep: Option<BooleanArray> = None;
        if let Some(include) = &self.include {
            keep = Some(include.match_logs(&logs_payload, MatchMode::All)?);
        }
        if let Some(exclude) = &self.exclude {
            let excluded = exclude.match_logs(&logs_payload, MatchMode::Any)?;
            let not_excluded = arrow::compute::not(&excluded)
                .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
            keep = Some(combine_masks(keep, not_excluded)?);
        }

        let Some(log_record_filter) = keep else {
            // Neither include nor exclude configured; keep everything.
            return Ok((logs_payload, num_logs as u64, 0));
        };
        debug_assert_eq!(log_record_filter.len(), num_logs);

        let filtered_count = num_logs as u64 - log_record_filter.true_count() as u64;
        let filtered = filter_otap_batch(&log_record_filter, &logs_payload, pool)?;
        Ok((filtered, num_logs as u64, filtered_count))
    }
}

impl LogMatchProperties {
    /// create a new LogMatchProperties
    #[must_use]
    pub const fn new(
        resource_attributes: Vec<AttrMatcher>,
        record_attributes: Vec<AttrMatcher>,
        severity_texts: Vec<Pattern>,
        severity_number: Option<LogSeverityNumberMatchProperties>,
        bodies: Vec<ValueMatcher>,
    ) -> Self {
        Self {
            resource_attributes,
            record_attributes,
            severity_texts,
            severity_number,
            bodies,
        }
    }

    /// Matches log records against the criteria this rule configures, combined
    /// by `mode`. The record fields (severity texts, severity number, bodies)
    /// form one criterion that requires all of them to match. Criteria that are
    /// not configured do not affect the result. A record with no rows in a child
    /// batch does not match criteria on that batch.
    fn match_logs(&self, logs_payload: &OtapArrowRecords, mode: MatchMode) -> Result<BooleanArray> {
        let log_records = logs_payload
            .get(ArrowPayloadType::Logs)
            .ok_or_else(|| Error::LogRecordNotFound {})?;
        let num_logs = log_records.num_rows();
        let mut matched: Option<BooleanArray> = None;

        if !self.resource_attributes.is_empty() {
            let resource_ids = get_optional_array_from_struct_array_from_record_batch(
                log_records,
                consts::RESOURCE,
                consts::ID,
            )?;
            let criterion = records_with_matching_resource(
                logs_payload,
                &self.resource_attributes,
                resource_ids,
                num_logs,
            )?;
            matched = Some(mode.fold(matched, criterion)?);
        }

        if !self.bodies.is_empty()
            || !self.severity_texts.is_empty()
            || self.severity_number.is_some()
        {
            let criterion = self.get_log_record_filter(log_records)?;
            matched = Some(mode.fold(matched, criterion)?);
        }

        if !self.record_attributes.is_empty() {
            let criterion = parents_with_matching_attrs(
                logs_payload,
                &self.record_attributes,
                ArrowPayloadType::LogAttrs,
                log_records.column_by_name(consts::ID),
                num_logs,
            )?;
            matched = Some(mode.fold(matched, criterion)?);
        }

        Ok(matched.unwrap_or_else(|| mode.empty(num_logs)))
    }

    /// Creates a booleanarray that will filter a log record record batch based on the
    /// defined severity_text, log body, and severity_number (if definied). A log record should match all
    /// defined requirements.
    ///
    /// The caller guarantees at least one of severity_texts, bodies, or
    /// severity_number is configured.
    fn get_log_record_filter(&self, log_records: &RecordBatch) -> Result<BooleanArray> {
        let num_rows = log_records.num_rows();
        // create filter for severity texts
        let mut filter: BooleanArray = BooleanArray::from(BooleanBuffer::new_set(num_rows));
        if !&self.severity_texts.is_empty() {
            // get he severity text column
            let severity_texts_column = match log_records.column_by_name(consts::SEVERITY_TEXT) {
                Some(column) => column,
                None => {
                    // any columns that don't exist means we can't match so we default to all false boolean array
                    return Ok(BooleanArray::from(BooleanBuffer::new_unset(num_rows)));
                }
            };
            let mut severity_texts_filter = BooleanArray::new_null(num_rows);
            for severity_text in &self.severity_texts {
                let severity_text_filter = severity_text.matches(severity_texts_column)?;
                severity_texts_filter =
                    arrow::compute::or_kleene(&severity_texts_filter, &severity_text_filter)
                        .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
            }
            filter = arrow::compute::and_kleene(&filter, &severity_texts_filter)
                .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
        }

        if !&self.bodies.is_empty() {
            // create filter for log bodies
            let mut bodies_filter = BooleanArray::new_null(num_rows);
            let bodies_column = get_required_struct_array(log_records, consts::BODY)?;
            for body in &self.bodies {
                // match on body value. The body is a struct column rather than a
                // record batch, so the typed-column lookups are done inline here.
                let body_filter = match body {
                    ValueMatcher::String(pattern) => {
                        let string_column = get_required_array_from_struct_array(
                            bodies_column,
                            consts::ATTRIBUTE_STR,
                        )?;
                        pattern.matches(string_column)?
                    }
                    ValueMatcher::Int(value) => {
                        match bodies_column.column_by_name(consts::ATTRIBUTE_INT) {
                            Some(column) => {
                                let value_scalar = Int64Array::new_scalar(*value);
                                arrow::compute::kernels::cmp::eq(column, &value_scalar)
                                    .map_err(|e| Error::ColumnLengthMismatch { source: e })?
                            }
                            None => continue,
                        }
                    }
                    ValueMatcher::Double(value) => {
                        match bodies_column.column_by_name(consts::ATTRIBUTE_DOUBLE) {
                            Some(column) => {
                                let value_scalar = Float64Array::new_scalar(*value);
                                arrow::compute::kernels::cmp::eq(column, &value_scalar)
                                    .map_err(|e| Error::ColumnLengthMismatch { source: e })?
                            }
                            None => continue,
                        }
                    }
                    ValueMatcher::Bool(value) => {
                        match bodies_column.column_by_name(consts::ATTRIBUTE_BOOL) {
                            Some(column) => {
                                let value_scalar = BooleanArray::new_scalar(*value);
                                arrow::compute::kernels::cmp::eq(column, &value_scalar)
                                    .map_err(|e| Error::ColumnLengthMismatch { source: e })?
                            }
                            None => continue,
                        }
                    }
                };
                bodies_filter = arrow::compute::or_kleene(&body_filter, &bodies_filter)
                    .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
                // combine the filters
            }
            filter = arrow::compute::and_kleene(&filter, &bodies_filter)
                .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
        }

        // if the severity_number field is defined then we create the severity_number filter
        if let Some(severity_number_properties) = &self.severity_number {
            let severity_number_column = match log_records.column_by_name(consts::SEVERITY_NUMBER) {
                Some(column) => column,
                None => {
                    return Ok(BooleanArray::from(BooleanBuffer::new_unset(num_rows)));
                }
            };

            // TODO make min a string that contains the severity number type and map to the int instead
            let min_severity_number = severity_number_properties.min;
            let min_severity_scalar = Int32Array::new_scalar(min_severity_number);
            let mut severity_numbers_filter =
                        // since we use a scalar here we don't have to worry a column length mismatch when we compare

                arrow::compute::kernels::cmp::gt_eq(&severity_number_column, &min_severity_scalar)
                    .expect("can compare i32 severity number column to i32 scalar");
            // update the filter if we allow unknown
            if severity_number_properties.match_undefined {
                let unknown_severity_scalar = Int32Array::new_scalar(0);
                // since we use a scalar here we don't have to worry a column length mismatch when we compare

                let unknown_severity_number_filter = arrow::compute::kernels::cmp::eq(
                    &severity_number_column,
                    &unknown_severity_scalar,
                )
                .expect("can compare i32 severity number column to i32 scalar");
                severity_numbers_filter = arrow::compute::or_kleene(
                    &severity_numbers_filter,
                    &unknown_severity_number_filter,
                )
                .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
            }
            // combine severity number filter to the log record filter
            filter = arrow::compute::and_kleene(&filter, &severity_numbers_filter)
                .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
        }
        Ok(nulls_to_false(&filter))
    }
}
impl LogSeverityNumberMatchProperties {
    /// create a new LogSeverityNumberMatchProperties
    #[must_use]
    pub const fn new(min: i32, match_undefined: bool) -> Self {
        Self {
            min,
            match_undefined,
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::proto::OtlpProtoMessage;
    use crate::proto::opentelemetry::logs::v1::{LogRecord, LogsData, ResourceLogs, ScopeLogs};

    use crate::testing::equiv::assert_equivalent;
    use crate::testing::round_trip::{otap_to_otlp, otlp_to_otap};

    /// Scenario: One exclude filter runs over two batches built from the same two
    /// log record templates (one matching `url.path=/health`, one not), repeated
    /// a different number of times. Each record has exactly one attribute, so
    /// only the batch size differs. The small batch stays below
    /// ID_COLUMN_LENGTH_MIN_THRESHOLD attribute rows; the large batch crosses it
    /// while keeping matches rare (<= ID_SET_MAX_LENGTH_THRESHOLD and
    /// <= IDS_PERCENTAGE_MAX_THRESHOLD), which selects the id-filter fast path.
    /// Guarantees: Filtering does not depend on batch size: in both batches
    /// exactly the matching records are removed and every other record is kept.
    #[test]
    fn test_filter_exclude_log_attribute_same_result_for_any_batch_size() {
        use crate::otap::filter::{
            ID_COLUMN_LENGTH_MIN_THRESHOLD, ID_SET_MAX_LENGTH_THRESHOLD,
            IDS_PERCENTAGE_MAX_THRESHOLD,
        };
        use crate::proto::opentelemetry::common::v1::{AnyValue, KeyValue};

        let exclude = LogMatchProperties::new(
            Vec::new(),
            vec![AttrMatcher {
                key: "url.path".into(),
                value: ValueMatcher::String(Pattern::Exact("/health".into())),
            }],
            Vec::new(),
            None,
            Vec::new(),
        );
        let filter = LogFilter::new(None, Some(exclude));

        let matching = LogRecord::build()
            .attributes(vec![KeyValue::new(
                "url.path",
                AnyValue::new_string("/health"),
            )])
            .finish();
        let non_matching = LogRecord::build()
            .attributes(vec![KeyValue::new(
                "url.path",
                AnyValue::new_string("/foo"),
            )])
            .finish();

        // Returns (records consumed, records removed) for a batch of repeated templates.
        let run = |num_matching: usize, num_non_matching: usize| -> (u64, u64) {
            let log_records: Vec<LogRecord> =
                std::iter::repeat_n(non_matching.clone(), num_non_matching)
                    .chain(std::iter::repeat_n(matching.clone(), num_matching))
                    .collect();
            let logs_data = LogsData {
                resource_logs: vec![ResourceLogs {
                    scope_logs: vec![ScopeLogs {
                        log_records,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            };
            let mut input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
            // The filter processor normalizes ids before filtering; do the same.
            input.decode_transport_optimized_ids().unwrap();
            let (_, consumed, removed) = filter.filter(input, &mut IdBitmapPool::new()).unwrap();
            (consumed, removed)
        };

        // Small batch: well below the fast-path threshold.
        const SMALL_MATCHING: usize = 10;
        const SMALL_NON_MATCHING: usize = 90;
        // Large batch: above the threshold, with matches still rare enough to
        // select the fast path.
        const LARGE_MATCHING: usize = 10;
        let large_non_matching = ID_COLUMN_LENGTH_MIN_THRESHOLD + 100;
        let large_total = LARGE_MATCHING + large_non_matching;
        const { assert!(SMALL_MATCHING + SMALL_NON_MATCHING < ID_COLUMN_LENGTH_MIN_THRESHOLD) };
        const { assert!(LARGE_MATCHING <= ID_SET_MAX_LENGTH_THRESHOLD) };
        assert!(LARGE_MATCHING as f64 / large_total as f64 <= IDS_PERCENTAGE_MAX_THRESHOLD);

        let (small_consumed, small_removed) = run(SMALL_MATCHING, SMALL_NON_MATCHING);
        let (large_consumed, large_removed) = run(LARGE_MATCHING, large_non_matching);
        assert_eq!(small_consumed, (SMALL_MATCHING + SMALL_NON_MATCHING) as u64);
        assert_eq!(large_consumed, large_total as u64);

        // Records kept after filtering, (small batch, large batch).
        let kept = (
            small_consumed - small_removed,
            large_consumed - large_removed,
        );
        assert_eq!(
            kept,
            (SMALL_NON_MATCHING as u64, large_non_matching as u64),
            "log records kept (small batch, large batch)"
        );
    }

    /// Scenario: An exclude rule on a log attribute runs over a small batch (below
    /// the id-filter fast-path threshold) where only some records carry that
    /// attribute and one record carries no attributes at all.
    /// Guarantees: Only the record whose attribute matches is removed; records
    /// that lack the attribute or lack attributes entirely are kept.
    #[test]
    fn test_filter_exclude_log_attribute_keeps_records_without_match() {
        use crate::proto::opentelemetry::common::v1::{AnyValue, KeyValue};

        let exclude = LogMatchProperties::new(
            Vec::new(),
            vec![AttrMatcher {
                key: "url.path".into(),
                value: ValueMatcher::String(Pattern::Exact("/health".into())),
            }],
            Vec::new(),
            None,
            Vec::new(),
        );
        let filter = LogFilter::new(None, Some(exclude));

        let log_records = vec![
            // kept: has the key with a different value
            LogRecord::build()
                .severity_text("other_path")
                .attributes(vec![KeyValue::new(
                    "url.path",
                    AnyValue::new_string("/foo"),
                )])
                .finish(),
            // kept: unrelated attribute only
            LogRecord::build()
                .severity_text("unrelated_attr")
                .attributes(vec![KeyValue::new(
                    "http.method",
                    AnyValue::new_string("GET"),
                )])
                .finish(),
            // kept: no attributes
            LogRecord::build().severity_text("bare").finish(),
            // removed: matches the exclude rule
            LogRecord::build()
                .severity_text("health")
                .attributes(vec![KeyValue::new(
                    "url.path",
                    AnyValue::new_string("/health"),
                )])
                .finish(),
        ];

        let logs_data = LogsData {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: log_records.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let mut input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        // The filter processor normalizes ids before filtering; do the same.
        input.decode_transport_optimized_ids().unwrap();
        let (result, logs_consumed, logs_filtered) =
            filter.filter(input, &mut IdBitmapPool::new()).unwrap();

        assert_eq!(logs_consumed, 4);
        assert_eq!(logs_filtered, 1);

        let expected = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: log_records[0..3].to_vec(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));

        assert_equivalent(&[otap_to_otlp(&result)], &[otap_to_otlp(&expected)]);
    }

    #[test]
    fn test_filter_include_no_attributes() {
        // Filter only for WARN logs
        let include = LogMatchProperties::new(
            Vec::new(),
            Vec::new(),
            Pattern::many_exact(&["WARN"]),
            None,
            Vec::new(),
        );

        let filter = LogFilter::new(Some(include), None);

        let log_records = vec![
            LogRecord::build().severity_text("WARN").finish(),
            LogRecord::build().severity_text("WARN").finish(),
            LogRecord::build().severity_text("INFO").finish(),
            LogRecord::build().severity_text("INFO").finish(),
        ];

        let logs_data = LogsData {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: log_records.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let (result, logs_consumed, logs_filtered) =
            filter.filter(input, &mut IdBitmapPool::new()).unwrap();
        assert_eq!(logs_consumed, 4);
        assert_eq!(logs_filtered, 2);

        let expected = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: log_records[0..2].to_vec(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));

        assert_equivalent(&[otap_to_otlp(&result)], &[otap_to_otlp(&expected)]);
    }

    #[test]
    fn test_filter_exclude_no_attributes() {
        // Filter only for WARN logs
        let exclude = LogMatchProperties::new(
            Vec::new(),
            Vec::new(),
            Pattern::many_exact(&["WARN"]),
            None,
            Vec::new(),
        );

        let filter = LogFilter::new(None, Some(exclude));

        let log_records = vec![
            LogRecord::build().severity_text("WARN").finish(),
            LogRecord::build().severity_text("WARN").finish(),
            LogRecord::build().severity_text("INFO").finish(),
            LogRecord::build().severity_text("INFO").finish(),
        ];

        let logs_data = LogsData {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: log_records.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let (result, logs_consumed, logs_filtered) =
            filter.filter(input, &mut IdBitmapPool::new()).unwrap();
        assert_eq!(logs_consumed, 4);
        assert_eq!(logs_filtered, 2);

        let expected = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: log_records[2..4].to_vec(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));

        assert_equivalent(&[otap_to_otlp(&result)], &[otap_to_otlp(&expected)]);
    }

    /// Scenario: A log filter has neither an include nor an exclude rule.
    /// Guarantees: All records pass through and the reported filtered count is zero.
    #[test]
    fn test_filter_pass_through_reports_no_filtered_records() {
        let filter = LogFilter::new(None, None);
        let log_records = vec![
            LogRecord::build().severity_text("WARN").finish(),
            LogRecord::build().severity_text("INFO").finish(),
        ];
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: log_records.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));

        let (result, logs_consumed, logs_filtered) =
            filter.filter(input, &mut IdBitmapPool::new()).unwrap();

        assert_eq!(logs_consumed, 2);
        assert_eq!(logs_filtered, 0);
        let expected = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records,
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));
        assert_equivalent(&[otap_to_otlp(&result)], &[otap_to_otlp(&expected)]);
    }

    /// Scenario: A severity-only include rule (ERROR) runs over two ERROR log
    /// records where only one carries attributes, both when they are filtered in
    /// the same batch and each on its own.
    /// Guarantees: Both ERROR records survive regardless of whether an unrelated
    /// log attribute table is present, so a child table never influences which
    /// parents a name-only rule keeps.
    #[test]
    fn test_filter_include_severity_keeps_records_without_attributes() {
        use crate::proto::opentelemetry::common::v1::{AnyValue, KeyValue};

        let include = LogMatchProperties::new(
            Vec::new(),
            Vec::new(),
            Pattern::many_exact(&["ERROR"]),
            None,
            Vec::new(),
        );
        let filter = LogFilter::new(Some(include), None);

        let with_attrs = LogRecord::build()
            .severity_text("ERROR")
            .attributes(vec![KeyValue::new(
                "url.path",
                AnyValue::new_string("/health"),
            )])
            .finish();
        let without_attrs = LogRecord::build().severity_text("ERROR").finish();

        // Run the filter over an explicit list of records and return the kept set.
        let run = |records: Vec<LogRecord>| {
            let logs_data = LogsData {
                resource_logs: vec![ResourceLogs {
                    scope_logs: vec![ScopeLogs {
                        log_records: records,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            };
            let mut input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
            // The filter processor normalizes ids before filtering; do the same.
            input.decode_transport_optimized_ids().unwrap();
            let (result, _, _) = filter.filter(input, &mut IdBitmapPool::new()).unwrap();
            otap_to_otlp(&result)
        };

        // Together: both ERROR records survive.
        let together = run(vec![with_attrs.clone(), without_attrs.clone()]);
        let expected_together = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![with_attrs.clone(), without_attrs.clone()],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));
        assert_equivalent(&[together], &[otap_to_otlp(&expected_together)]);

        // Individually: the attribute-less record survives on its own, confirming
        // the result does not depend on the other record's attribute rows.
        let alone = run(vec![without_attrs.clone()]);
        let expected_alone = otlp_to_otap(&OtlpProtoMessage::Logs(LogsData {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![without_attrs],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));
        assert_equivalent(&[alone], &[otap_to_otlp(&expected_alone)]);
    }
}
