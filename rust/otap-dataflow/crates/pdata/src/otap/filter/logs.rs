// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! This module focuses on taking a filter definition for Logs and building a filter
//! as a BooleanArray for the Logs, ResourceAttr, and LogsAttr OTAP Record Batches

use crate::arrays::{
    get_optional_array_from_struct_array_from_record_batch, get_required_array_from_struct_array,
    get_required_array_from_struct_array_from_record_batch, get_required_struct_array,
};
use crate::otap::OtapArrowRecords;
use crate::otap::error::{Error, Result};
use crate::otap::filter::{
    AttrMatcher, Pattern, ValueMatcher, apply_filter, get_attr_filter, get_resource_attr_filter,
    new_child_record_batch_filter, nulls_to_false, update_child_record_batch_filter,
    update_parent_record_batch_filter,
};
use crate::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use crate::schema::consts;
use arrow::array::{BooleanArray, Float64Array, Int32Array, Int64Array};
use arrow::buffer::BooleanBuffer;
use std::collections::HashMap;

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
    /// returns tuple of (filtered batch, logs_consumed, logs_filtered)
    pub fn filter(
        &self,
        mut logs_payload: OtapArrowRecords,
    ) -> Result<(OtapArrowRecords, u64, u64)> {
        if logs_payload.num_items() == 0 {
            return Ok((logs_payload, 0, 0));
        }

        let (resource_attr_filter, log_record_filter, log_attr_filter) = if let Some(include_config) =
            &self.include
            && let Some(exclude_config) = &self.exclude
        {
            let (include_resource_attr_filter, include_log_record_filter, include_log_attr_filter) =
                include_config.create_filters(&logs_payload, false)?;
            let (exclude_resource_attr_filter, exclude_log_record_filter, exclude_log_attr_filter) =
                exclude_config.create_filters(&logs_payload, true)?;

            // combine the include and exclude filters
            let resource_attr_filter = arrow::compute::and_kleene(
                &include_resource_attr_filter,
                &exclude_resource_attr_filter,
            )
            .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
            let log_record_filter =
                arrow::compute::and_kleene(&include_log_record_filter, &exclude_log_record_filter)
                    .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
            let log_attr_filter =
                arrow::compute::and_kleene(&include_log_attr_filter, &exclude_log_attr_filter)
                    .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
            (resource_attr_filter, log_record_filter, log_attr_filter)
        } else if self.include.is_none()
            && let Some(exclude_config) = &self.exclude
        {
            exclude_config.create_filters(&logs_payload, true)?
        } else if let Some(include_config) = &self.include
            && self.exclude.is_none()
        {
            include_config.create_filters(&logs_payload, false)?
        } else {
            // Both include and exclude are absent, so every log record is kept.
            let num_rows = logs_payload
                .get(ArrowPayloadType::Logs)
                // Safety: We check at the top of this function whether the
                // number of rows is 0 and return early. Rows > 0 implies a
                // root record batch is present.
                .expect("Logs payload has a root record")
                .num_rows() as u64;
            return Ok((logs_payload, num_rows, 0));
        };

        let (log_record_filter, child_record_batch_filters) = self.sync_up_filters(
            &logs_payload,
            resource_attr_filter,
            log_record_filter,
            log_attr_filter,
        )?;

        let (log_rows_before, log_rows_removed) = apply_filter(
            &mut logs_payload,
            ArrowPayloadType::Logs,
            &log_record_filter,
        )?;

        for (payload_type, filter) in child_record_batch_filters {
            let (_, _) = apply_filter(&mut logs_payload, payload_type, &filter)?;
        }

        Ok((logs_payload, log_rows_before, log_rows_removed))
    }

    /// this function takes the filters for each record batch and makes sure that incomplete
    /// returns the cleaned up filters that can be immediately applied on the record batches
    fn sync_up_filters(
        &self,
        logs_payload: &OtapArrowRecords,
        resource_attr_filter: BooleanArray,
        mut log_record_filter: BooleanArray,
        log_attr_filter: BooleanArray,
    ) -> Result<(BooleanArray, HashMap<ArrowPayloadType, BooleanArray>)> {
        // get the record batches we are going to filter
        let resource_attrs = logs_payload.get(ArrowPayloadType::ResourceAttrs);
        let log_records = logs_payload
            .get(ArrowPayloadType::Logs)
            .ok_or_else(|| Error::LogRecordNotFound {})?;
        let log_attrs = logs_payload.get(ArrowPayloadType::LogAttrs);
        let scope_attrs = logs_payload.get(ArrowPayloadType::ScopeAttrs);

        // get the id columns from record batch
        let log_record_ids_column = log_records.column_by_name(consts::ID);
        let log_record_resource_ids_column =
            get_optional_array_from_struct_array_from_record_batch(
                log_records,
                consts::RESOURCE,
                consts::ID,
            )?;

        // optional record batch
        match resource_attrs {
            Some(resource_attrs_record_batch) => {
                log_record_filter = update_parent_record_batch_filter(
                    resource_attrs_record_batch,
                    log_record_resource_ids_column.ok_or_else(|| Error::ColumnNotFound {
                        name: format!("{}.{}", consts::RESOURCE, consts::ID),
                    })?,
                    &resource_attr_filter,
                    &log_record_filter,
                )?;
            }
            None => {
                if resource_attr_filter.true_count() == 0 {
                    // the configuration required certain resource_attributes but found none so we can return early
                    // remove all elements as nothing matches
                    return Ok((
                        BooleanArray::from(BooleanBuffer::new_unset(log_record_filter.len())),
                        HashMap::new(),
                    ));
                }
            }
        }

        match log_attrs {
            Some(log_attrs_record_batch) => {
                log_record_filter = update_parent_record_batch_filter(
                    log_attrs_record_batch,
                    log_record_ids_column.ok_or_else(|| Error::ColumnNotFound {
                        name: consts::ID.into(),
                    })?,
                    &log_attr_filter,
                    &log_record_filter,
                )?;
            }
            None => {
                if log_attr_filter.true_count() == 0 {
                    // the configuration required certain resource_attributes but found none so we can return early
                    // remove all elements as nothing matches
                    return Ok((
                        BooleanArray::from(BooleanBuffer::new_unset(log_record_filter.len())),
                        HashMap::new(),
                    ));
                }
            }
        }

        // now using the updated log_record_filter we need to update the rest of the filers

        // use hashmap to map filters to their payload types to return,
        // only record batches that exist will have their filter added to this hashmap
        let mut child_record_batch_filters = HashMap::new();

        if let Some(log_attrs_record_batch) = log_attrs {
            _ = child_record_batch_filters.insert(
                ArrowPayloadType::LogAttrs,
                update_child_record_batch_filter(
                    log_attrs_record_batch,
                    log_record_ids_column.ok_or_else(|| Error::ColumnNotFound {
                        name: consts::ID.into(),
                    })?,
                    &log_attr_filter,
                    &log_record_filter,
                )?,
            );
        }

        if let Some(resource_attrs_record_batch) = resource_attrs {
            _ = child_record_batch_filters.insert(
                ArrowPayloadType::ResourceAttrs,
                update_child_record_batch_filter(
                    resource_attrs_record_batch,
                    log_record_resource_ids_column.ok_or_else(|| Error::ColumnNotFound {
                        name: format!("{}.{}", consts::RESOURCE, consts::ID),
                    })?,
                    &resource_attr_filter,
                    &log_record_filter,
                )?,
            );
        }

        if let Some(scope_attrs_record_batch) = scope_attrs {
            let log_record_scope_ids_column =
                get_required_array_from_struct_array_from_record_batch(
                    log_records,
                    consts::SCOPE,
                    consts::ID,
                )?;
            _ = child_record_batch_filters.insert(
                ArrowPayloadType::ScopeAttrs,
                new_child_record_batch_filter(
                    scope_attrs_record_batch,
                    log_record_scope_ids_column,
                    &log_record_filter,
                )?,
            );
        }

        Ok((log_record_filter, child_record_batch_filters))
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

    /// create filter takes a logs_payload and returns the filters for each of the record batches, also takes a invert flag to determine if the filters will be inverted
    pub fn create_filters(
        &self,
        logs_payload: &OtapArrowRecords,
        invert: bool,
    ) -> Result<(BooleanArray, BooleanArray, BooleanArray)> {
        let (mut resource_attr_filter, mut log_record_filter, mut log_attr_filter) = (
            get_resource_attr_filter(logs_payload, &self.resource_attributes)?,
            self.get_log_record_filter(logs_payload)?,
            get_attr_filter(
                logs_payload,
                &self.record_attributes,
                ArrowPayloadType::LogAttrs,
            )?,
        );

        // invert flag depending on whether we are excluding or including
        if invert {
            // default filter is all true

            // if no resource_attributes to filter on are defined then we can ignore them
            // that is we will resort to the default filter otherwise we can invert if the flag is set
            if !self.resource_attributes.is_empty() {
                resource_attr_filter =
                    arrow::compute::not(&resource_attr_filter).expect("not doesn't fail");
            }

            // if no log records fields to filter on are defined then we can ignore them
            // that is we will resort to the default filter otherwise we can invert if the flag is set
            if !self.bodies.is_empty()
                || !self.severity_texts.is_empty()
                || self.severity_number.is_some()
            {
                log_record_filter =
                    arrow::compute::not(&log_record_filter).expect("not doesn't fail");
            }

            // if no record_attributes to filter on are defined then we can ignore them
            // that is we will resort to the default filter otherwise we can invert if the flag is set
            if !self.record_attributes.is_empty() {
                log_attr_filter = arrow::compute::not(&log_attr_filter).expect("not doesn't fail");
            }
        }

        Ok((resource_attr_filter, log_record_filter, log_attr_filter))
    }

    /// Creates a booleanarray that will filter a log record record batch based on the
    /// defined severity_text, log body, and severity_number (if definied). A log record should match all
    /// defined requirements.
    fn get_log_record_filter(&self, logs_payload: &OtapArrowRecords) -> Result<BooleanArray> {
        let log_records = logs_payload
            .get(ArrowPayloadType::Logs)
            .ok_or_else(|| Error::LogRecordNotFound)?;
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
            let (_, consumed, removed) = filter.filter(input).unwrap();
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

        let (result, logs_consumed, logs_filtered) = filter.filter(input).unwrap();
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

        let (result, logs_consumed, logs_filtered) = filter.filter(input).unwrap();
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

        let (result, logs_consumed, logs_filtered) = filter.filter(input).unwrap();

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
}
