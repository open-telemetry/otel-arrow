// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! This module focuses on taking a filter definition for Traces and building a filter
//! as a BooleanArray for the Spans, ResourceAttr, SpansAttr, SpanEvents, SpanEventAttrs, and SpanLinkAttrs OTAP Record Batches
//!

use crate::arrays::{
    get_optional_array_from_struct_array_from_record_batch, get_required_array,
    get_required_array_from_struct_array_from_record_batch,
};
use crate::otap::OtapArrowRecords;
use crate::otap::error::{Error, Result};
use crate::otap::filter::{
    AttrMatcher, MatchMode, NO_RECORD_BATCH_FILTER_SIZE, Pattern, apply_filter,
    new_child_record_batch_filter, new_parent_record_batch_filter, nulls_to_false,
    parents_with_matching_attrs, records_with_matching_resource,
};
use crate::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use crate::schema::consts;
use arrow::array::{BooleanArray, RecordBatch};
use arrow::buffer::BooleanBuffer;

/// Compiled filter that describes the overall requirements used to filter traces.
#[derive(Debug, Clone)]
pub struct TraceFilter {
    // Include match properties describe traces that should be included in the Collector Service pipeline,
    // all other traces should be dropped from further processing.
    // If both Include and Exclude are specified, Include filtering occurs first.
    include: Option<TraceMatchProperties>,
    // Exclude match properties describe traces that should be excluded from the Collector Service pipeline,
    // all other traces should be included.
    // If both Include and Exclude are specified, Include filtering occurs first.
    exclude: Option<TraceMatchProperties>,
    // ToDo: Add ottl support -> see golang version https://github.com/open-telemetry/opentelemetry-collector-contrib/blob/8558294afa723b9ed917ed5d6bb6c656bb096a49/processor/filterprocessor/config.go#L90
}

/// Compiled set of trace properties to match against.
#[derive(Debug, Clone)]
pub struct TraceMatchProperties {
    // ResourceAttributes defines a list of possible resource attributes to match traces against.
    // A match occurs if any resource attribute matches all expressions in this given list.
    resource_attributes: Vec<AttrMatcher>,

    // SpanAttributes defines a list of possible record attributes to match traces against.
    // A match occurs if any record attribute matches at least one expression in this given list.
    span_attributes: Vec<AttrMatcher>,

    // SpanNames is a list of patterns that the span's names field must match against.
    span_names: Vec<Pattern>,

    // EventNames is a list of patterns that the span's events field must match against.
    event_names: Vec<Pattern>,

    // EventsAttributes is a list of possible event attributes to match span events against.
    // A match occurs of any event attribute matches at least one expression in this given list.
    event_attributes: Vec<AttrMatcher>,

    // LinkAttributes is a list of possible link attributes to match span links against.
    // A match occurs of any link attribute matches at least one expression in this given list.
    link_attributes: Vec<AttrMatcher>,
}

impl TraceFilter {
    /// create a new trace filter
    #[must_use]
    pub const fn new(
        include: Option<TraceMatchProperties>,
        exclude: Option<TraceMatchProperties>,
    ) -> Self {
        Self { include, exclude }
    }

    /// take a traces payload and return the filtered result
    ///
    /// Include rules keep spans that match all of their configured criteria and
    /// exclude rules drop spans that match any of theirs. Child batches keep only
    /// rows whose parent is kept.
    ///
    /// returns tuple of (filtered batch, spans_consumed, spans_filtered)
    pub fn filter(
        &self,
        mut traces_payload: OtapArrowRecords,
    ) -> Result<(OtapArrowRecords, u64, u64)> {
        if traces_payload.num_items() == 0 {
            return Ok((traces_payload, 0, 0));
        }
        let num_spans = traces_payload
            .get(ArrowPayloadType::Spans)
            // Safety: We check at the top of this function whether the
            // number of items is 0 and return early. Items > 0 implies a
            // root record batch is present.
            .expect("Traces payload has a root record")
            .num_rows();
        if self.include.is_none() && self.exclude.is_none() {
            return Ok((traces_payload, num_spans as u64, 0));
        }

        // Reject payloads where a child attribute batch is present without its
        // parent batch. These orphaned attributes have no owning event or link,
        // so the payload is malformed.
        if traces_payload
            .get(ArrowPayloadType::SpanEventAttrs)
            .is_some()
            && traces_payload.get(ArrowPayloadType::SpanEvents).is_none()
        {
            return Err(Error::UnexpectedRecordBatchState {
                reason: "Span Event Attribute Record Batch found without Span Event Record Batch"
                    .to_string(),
            });
        }
        if traces_payload
            .get(ArrowPayloadType::SpanLinkAttrs)
            .is_some()
            && traces_payload.get(ArrowPayloadType::SpanLinks).is_none()
        {
            return Err(Error::UnexpectedRecordBatchState {
                reason: "Span Link Attribute Record Batch found without Span Link Record Batch"
                    .to_string(),
            });
        }

        let mut span_filter = BooleanArray::from(BooleanBuffer::new_set(num_spans));
        let mut include_events = None;
        let mut include_links = None;
        if let Some(include) = &self.include {
            let matches = include.match_spans(&traces_payload, MatchMode::All)?;
            span_filter = matches.spans;
            include_events = matches.events;
            include_links = matches.links;
        }
        if let Some(exclude) = &self.exclude {
            let matches = exclude.match_spans(&traces_payload, MatchMode::Any)?;
            let not_excluded = arrow::compute::not(&matches.spans)
                .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
            span_filter = arrow::compute::and(&span_filter, &not_excluded)
                .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
        }
        debug_assert_eq!(span_filter.len(), num_spans);

        // Nothing to remove, so leave the batch untouched.
        if span_filter.false_count() == 0 && include_events.is_none() && include_links.is_none() {
            return Ok((traces_payload, num_spans as u64, 0));
        }

        let child_filters = self.child_filters(
            &traces_payload,
            &span_filter,
            include_events.as_ref(),
            include_links.as_ref(),
        )?;

        let (span_rows_before, span_rows_removed) =
            apply_filter(&mut traces_payload, ArrowPayloadType::Spans, &span_filter)?;

        for (payload_type, filter) in child_filters {
            let (_, _) = apply_filter(&mut traces_payload, payload_type, &filter)?;
        }

        Ok((traces_payload, span_rows_before, span_rows_removed))
    }

    /// Builds a filter for each child batch present so it keeps only rows whose
    /// parent is kept. `include_events` and `include_links` further restrict
    /// events and links to those that matched the include rule's event and link
    /// criteria.
    fn child_filters(
        &self,
        traces_payload: &OtapArrowRecords,
        span_filter: &BooleanArray,
        include_events: Option<&BooleanArray>,
        include_links: Option<&BooleanArray>,
    ) -> Result<Vec<(ArrowPayloadType, BooleanArray)>> {
        let spans = traces_payload
            .get(ArrowPayloadType::Spans)
            .ok_or_else(|| Error::SpanRecordNotFound {})?;
        let span_ids = || {
            spans
                .column_by_name(consts::ID)
                .ok_or_else(|| Error::ColumnNotFound {
                    name: consts::ID.into(),
                })
        };
        let mut child_filters = Vec::with_capacity(7);

        if let Some(resource_attrs) = traces_payload.get(ArrowPayloadType::ResourceAttrs) {
            let resource_ids = get_required_array_from_struct_array_from_record_batch(
                spans,
                consts::RESOURCE,
                consts::ID,
            )?;
            child_filters.push((
                ArrowPayloadType::ResourceAttrs,
                new_child_record_batch_filter(resource_attrs, resource_ids, span_filter)?,
            ));
        }

        if let Some(scope_attrs) = traces_payload.get(ArrowPayloadType::ScopeAttrs) {
            let scope_ids = get_required_array_from_struct_array_from_record_batch(
                spans,
                consts::SCOPE,
                consts::ID,
            )?;
            child_filters.push((
                ArrowPayloadType::ScopeAttrs,
                new_child_record_batch_filter(scope_attrs, scope_ids, span_filter)?,
            ));
        }

        if let Some(span_attrs) = traces_payload.get(ArrowPayloadType::SpanAttrs) {
            child_filters.push((
                ArrowPayloadType::SpanAttrs,
                new_child_record_batch_filter(span_attrs, span_ids()?, span_filter)?,
            ));
        }

        if let Some(span_events) = traces_payload.get(ArrowPayloadType::SpanEvents) {
            let event_filter = keep_matching(
                new_child_record_batch_filter(span_events, span_ids()?, span_filter)?,
                include_events,
            )?;
            if let Some(event_attrs) = traces_payload.get(ArrowPayloadType::SpanEventAttrs) {
                let event_ids = get_required_array(span_events, consts::ID)?;
                child_filters.push((
                    ArrowPayloadType::SpanEventAttrs,
                    new_child_record_batch_filter(event_attrs, event_ids, &event_filter)?,
                ));
            }
            child_filters.push((ArrowPayloadType::SpanEvents, event_filter));
        }

        if let Some(span_links) = traces_payload.get(ArrowPayloadType::SpanLinks) {
            let link_filter = keep_matching(
                new_child_record_batch_filter(span_links, span_ids()?, span_filter)?,
                include_links,
            )?;
            if let Some(link_attrs) = traces_payload.get(ArrowPayloadType::SpanLinkAttrs) {
                let link_ids = get_required_array(span_links, consts::ID)?;
                child_filters.push((
                    ArrowPayloadType::SpanLinkAttrs,
                    new_child_record_batch_filter(link_attrs, link_ids, &link_filter)?,
                ));
            }
            child_filters.push((ArrowPayloadType::SpanLinks, link_filter));
        }

        Ok(child_filters)
    }
}

impl TraceMatchProperties {
    /// create a new TraceMatchProperties
    #[must_use]
    pub const fn new(
        resource_attributes: Vec<AttrMatcher>,
        span_attributes: Vec<AttrMatcher>,
        span_names: Vec<Pattern>,
        event_names: Vec<Pattern>,
        event_attributes: Vec<AttrMatcher>,
        link_attributes: Vec<AttrMatcher>,
    ) -> Self {
        Self {
            resource_attributes,
            span_attributes,
            span_names,
            event_names,
            event_attributes,
            link_attributes,
        }
    }

    /// Matches spans against the criteria this rule configures, combined by
    /// `mode`. Criteria that are not configured do not affect the result. A span
    /// with no rows in a child batch does not match criteria on that batch.
    fn match_spans(
        &self,
        traces_payload: &OtapArrowRecords,
        mode: MatchMode,
    ) -> Result<SpanMatches> {
        let spans = traces_payload
            .get(ArrowPayloadType::Spans)
            .ok_or_else(|| Error::SpanRecordNotFound {})?;
        let num_spans = spans.num_rows();
        let span_ids = spans.column_by_name(consts::ID);
        let mut matched = mode.empty(num_spans);

        if !self.resource_attributes.is_empty() {
            let resource_ids = get_optional_array_from_struct_array_from_record_batch(
                spans,
                consts::RESOURCE,
                consts::ID,
            )?;
            let criterion = records_with_matching_resource(
                traces_payload,
                &self.resource_attributes,
                resource_ids,
                num_spans,
            )?;
            matched = mode.combine(&matched, &criterion)?;
        }

        if !self.span_names.is_empty() {
            matched = mode.combine(&matched, &self.get_span_filter(traces_payload)?)?;
        }

        if !self.span_attributes.is_empty() {
            let criterion = parents_with_matching_attrs(
                traces_payload,
                &self.span_attributes,
                ArrowPayloadType::SpanAttrs,
                span_ids,
                num_spans,
            )?;
            matched = mode.combine(&matched, &criterion)?;
        }

        let mut events = None;
        if !self.event_names.is_empty() || !self.event_attributes.is_empty() {
            let criterion = match traces_payload.get(ArrowPayloadType::SpanEvents) {
                Some(span_events) => {
                    let event_matches = self.match_events(traces_payload, span_events, mode)?;
                    let criterion =
                        spans_with_matching_children(span_events, span_ids, &event_matches)?;
                    events = Some(event_matches);
                    criterion
                }
                None => BooleanArray::from(BooleanBuffer::new_unset(num_spans)),
            };
            matched = mode.combine(&matched, &criterion)?;
        }

        let mut links = None;
        if !self.link_attributes.is_empty() {
            let criterion = match traces_payload.get(ArrowPayloadType::SpanLinks) {
                Some(span_links) => {
                    let link_matches = parents_with_matching_attrs(
                        traces_payload,
                        &self.link_attributes,
                        ArrowPayloadType::SpanLinkAttrs,
                        span_links.column_by_name(consts::ID),
                        span_links.num_rows(),
                    )?;
                    let criterion =
                        spans_with_matching_children(span_links, span_ids, &link_matches)?;
                    links = Some(link_matches);
                    criterion
                }
                None => BooleanArray::from(BooleanBuffer::new_unset(num_spans)),
            };
            matched = mode.combine(&matched, &criterion)?;
        }

        Ok(SpanMatches {
            spans: matched,
            events,
            links,
        })
    }

    /// Matches span events against this rule's event name and event attribute
    /// criteria, combined by `mode`.
    fn match_events(
        &self,
        traces_payload: &OtapArrowRecords,
        span_events: &RecordBatch,
        mode: MatchMode,
    ) -> Result<BooleanArray> {
        let num_events = span_events.num_rows();
        let mut matched = mode.empty(num_events);

        if !self.event_names.is_empty() {
            matched = mode.combine(&matched, &self.get_span_event_filter(traces_payload)?)?;
        }

        if !self.event_attributes.is_empty() {
            let criterion = parents_with_matching_attrs(
                traces_payload,
                &self.event_attributes,
                ArrowPayloadType::SpanEventAttrs,
                span_events.column_by_name(consts::ID),
                num_events,
            )?;
            matched = mode.combine(&matched, &criterion)?;
        }

        Ok(matched)
    }

    /// Creates a booleanarray that will filter a span record batch based on the
    /// span name. A span should have one of the defined span names
    fn get_span_filter(&self, traces_payload: &OtapArrowRecords) -> Result<BooleanArray> {
        let spans = traces_payload
            .get(ArrowPayloadType::Spans)
            .ok_or_else(|| Error::SpanRecordNotFound)?;
        let num_rows = spans.num_rows();

        if !&self.span_names.is_empty() {
            let mut filter: BooleanArray = BooleanArray::from(BooleanBuffer::new_unset(num_rows));
            // create filter for span names
            let names_column = get_required_array(spans, consts::NAME)?;
            for name in &self.span_names {
                let name_filter = name.matches(names_column)?;
                filter = arrow::compute::or_kleene(&name_filter, &filter)
                    .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
                // combine the filters
            }

            Ok(nulls_to_false(&filter))
        } else {
            Ok(BooleanArray::from(BooleanBuffer::new_set(num_rows)))
        }
    }

    /// Creates a booleanarray that will filter a span_event record batch based on the
    /// defined event names we want to match
    fn get_span_event_filter(&self, traces_payload: &OtapArrowRecords) -> Result<BooleanArray> {
        let span_events = match traces_payload.get(ArrowPayloadType::SpanEvents) {
            Some(record_batch) => {
                if self.event_names.is_empty() {
                    return Ok(BooleanArray::from(BooleanBuffer::new_set(
                        record_batch.num_rows(),
                    )));
                }
                record_batch
            }
            None => {
                // if there is no record batch then
                // if we didn't plan to match any record attributes -> allow all values through
                if self.event_names.is_empty() {
                    return Ok(BooleanArray::from(BooleanBuffer::new_set(
                        NO_RECORD_BATCH_FILTER_SIZE,
                    )));
                } else {
                    // if we did match on record attributes then there are no attributes to match
                    return Ok(BooleanArray::from(BooleanBuffer::new_unset(
                        NO_RECORD_BATCH_FILTER_SIZE,
                    )));
                }
            }
        };

        let num_rows = span_events.num_rows();
        // create filter for span names
        let mut filter: BooleanArray = BooleanArray::from(BooleanBuffer::new_unset(num_rows));

        if !&self.event_names.is_empty() {
            // create filter for span names
            let names_column = get_required_array(span_events, consts::NAME)?;
            for name in &self.event_names {
                let name_filter = name.matches(names_column)?;
                filter = arrow::compute::or_kleene(&name_filter, &filter)
                    .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
                // combine the filters
            }
        }

        Ok(nulls_to_false(&filter))
    }
}

/// The result of matching spans against one rule.
struct SpanMatches {
    /// Spans that match the rule.
    spans: BooleanArray,
    /// Events that match the rule's event criteria, when it has any and the
    /// batch has events.
    events: Option<BooleanArray>,
    /// Links that match the rule's link criteria, when it has any and the batch
    /// has links.
    links: Option<BooleanArray>,
}

/// Selects the spans that have at least one row in `children` (events or links)
/// selected by `child_matches`. Spans with no such rows are not selected.
fn spans_with_matching_children(
    children: &RecordBatch,
    span_ids: Option<&arrow::array::ArrayRef>,
    child_matches: &BooleanArray,
) -> Result<BooleanArray> {
    let span_ids = span_ids.ok_or_else(|| Error::ColumnNotFound {
        name: consts::ID.into(),
    })?;
    new_parent_record_batch_filter(children, span_ids, child_matches)
}

/// Restricts `filter` to the rows also selected by `matches`, when given.
fn keep_matching(filter: BooleanArray, matches: Option<&BooleanArray>) -> Result<BooleanArray> {
    let Some(matches) = matches else {
        return Ok(filter);
    };
    arrow::compute::and(&filter, matches).map_err(|e| Error::ColumnLengthMismatch { source: e })
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::proto::OtlpProtoMessage;
    use crate::proto::opentelemetry::trace::v1::{ResourceSpans, ScopeSpans, Span, TracesData};
    use crate::testing::equiv::assert_equivalent;
    use crate::testing::round_trip::{otap_to_otlp, otlp_to_otap};

    #[test]
    fn test_filter_include_no_attributes() {
        let include = TraceMatchProperties::new(
            Vec::new(),
            Vec::new(),
            Pattern::many_exact(&["span_name_1"]),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );

        let filter = TraceFilter::new(Some(include), None);

        let spans = vec![
            Span::build().name("span_name_1").finish(),
            Span::build().name("span_name_1").finish(),
            Span::build().name("span_name_2").finish(),
            Span::build().name("span_name_2").finish(),
        ];

        let traces_data = TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: spans.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let input = otlp_to_otap(&OtlpProtoMessage::Traces(traces_data));
        let (result, spans_consumed, spans_filtered) = filter.filter(input).unwrap();

        assert_eq!(spans_consumed, 4);
        assert_eq!(spans_filtered, 2);

        let expected = otlp_to_otap(&OtlpProtoMessage::Traces(TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: spans[0..2].to_vec(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));

        assert_equivalent(&[otap_to_otlp(&result)], &[otap_to_otlp(&expected)]);
    }

    #[test]
    fn test_filter_exclude_no_attributes() {
        let exclude = TraceMatchProperties::new(
            Vec::new(),
            Vec::new(),
            Pattern::many_exact(&["span_name_1"]),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );

        let filter = TraceFilter::new(None, Some(exclude));

        let spans = vec![
            Span::build().name("span_name_1").finish(),
            Span::build().name("span_name_1").finish(),
            Span::build().name("span_name_2").finish(),
            Span::build().name("span_name_2").finish(),
        ];

        let traces_data = TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: spans.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let input = otlp_to_otap(&OtlpProtoMessage::Traces(traces_data));
        let (result, spans_consumed, spans_filtered) = filter.filter(input).unwrap();

        assert_eq!(spans_consumed, 4);
        assert_eq!(spans_filtered, 2);

        let expected = otlp_to_otap(&OtlpProtoMessage::Traces(TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: spans[2..4].to_vec(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));

        assert_equivalent(&[otap_to_otlp(&result)], &[otap_to_otlp(&expected)]);
    }

    /// Scenario: One exclude filter runs over two batches built from the same two
    /// span templates (one matching `url.path=/health`, one not), repeated a
    /// different number of times. Each span has exactly one attribute and no
    /// events, so only the batch size differs. The small batch stays below
    /// ID_COLUMN_LENGTH_MIN_THRESHOLD attribute rows; the large batch crosses it
    /// while keeping matches rare (<= ID_SET_MAX_LENGTH_THRESHOLD and
    /// <= IDS_PERCENTAGE_MAX_THRESHOLD), which selects the id-filter fast path.
    /// Guarantees: Filtering does not depend on batch size: in both batches
    /// exactly the matching spans are removed and every other span is kept.
    #[test]
    fn test_filter_exclude_span_attribute_same_result_for_any_batch_size() {
        use crate::otap::filter::{
            ID_COLUMN_LENGTH_MIN_THRESHOLD, ID_SET_MAX_LENGTH_THRESHOLD,
            IDS_PERCENTAGE_MAX_THRESHOLD, ValueMatcher,
        };
        use crate::proto::opentelemetry::common::v1::{AnyValue, KeyValue};

        let exclude = TraceMatchProperties::new(
            Vec::new(),
            vec![AttrMatcher {
                key: "url.path".into(),
                value: ValueMatcher::String(Pattern::Exact("/health".into())),
            }],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        let filter = TraceFilter::new(None, Some(exclude));

        let matching = Span::build()
            .name("health")
            .attributes(vec![KeyValue::new(
                "url.path",
                AnyValue::new_string("/health"),
            )])
            .finish();
        let non_matching = Span::build()
            .name("work")
            .attributes(vec![KeyValue::new(
                "url.path",
                AnyValue::new_string("/foo"),
            )])
            .finish();

        // Returns (spans consumed, spans removed) for a batch of repeated templates.
        let run = |num_matching: usize, num_non_matching: usize| -> (u64, u64) {
            let spans: Vec<Span> = std::iter::repeat_n(non_matching.clone(), num_non_matching)
                .chain(std::iter::repeat_n(matching.clone(), num_matching))
                .collect();
            let traces_data = TracesData {
                resource_spans: vec![ResourceSpans {
                    scope_spans: vec![ScopeSpans {
                        spans,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            };
            let mut input = otlp_to_otap(&OtlpProtoMessage::Traces(traces_data));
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

        // Spans kept after filtering, (small batch, large batch).
        let kept = (
            small_consumed - small_removed,
            large_consumed - large_removed,
        );
        assert_eq!(
            kept,
            (SMALL_NON_MATCHING as u64, large_non_matching as u64),
            "spans kept (small batch, large batch)"
        );
    }

    /// Scenario: A trace filter has neither an include nor an exclude rule.
    /// Guarantees: All spans pass through and the reported filtered count is zero.
    #[test]
    fn test_filter_pass_through_reports_no_filtered_spans() {
        let filter = TraceFilter::new(None, None);
        let spans = vec![
            Span::build().name("span_name_1").finish(),
            Span::build().name("span_name_2").finish(),
        ];
        let input = otlp_to_otap(&OtlpProtoMessage::Traces(TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: spans.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));

        let (result, spans_consumed, spans_filtered) = filter.filter(input).unwrap();

        assert_eq!(spans_consumed, 2);
        assert_eq!(spans_filtered, 0);
        let expected = otlp_to_otap(&OtlpProtoMessage::Traces(TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans,
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));
        assert_equivalent(&[otap_to_otlp(&result)], &[otap_to_otlp(&expected)]);
    }

    /// Scenario: An exclude rule on a span attribute runs over a batch where only
    /// some spans carry that attribute, some carry no attributes at all, and only
    /// one span has an event (so the SpanEvents table exists but most spans have
    /// no rows in it). This mirrors real recorded traffic, where ~98% of spans
    /// lack `url.path`.
    /// Guarantees: Only the span whose attribute matches is removed; spans that
    /// lack the attribute, lack attributes entirely, or lack events are kept.
    #[test]
    fn test_filter_exclude_span_attribute_keeps_spans_without_match() {
        use crate::otap::filter::ValueMatcher;
        use crate::proto::opentelemetry::common::v1::{AnyValue, KeyValue};
        use crate::proto::opentelemetry::trace::v1::span::Event;

        let exclude = TraceMatchProperties::new(
            Vec::new(),
            vec![AttrMatcher {
                key: "url.path".into(),
                value: ValueMatcher::String(Pattern::Exact("/health".into())),
            }],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        let filter = TraceFilter::new(None, Some(exclude));

        let spans = vec![
            // kept: has the key with a different value, no events
            Span::build()
                .name("other_path")
                .attributes(vec![KeyValue::new(
                    "url.path",
                    AnyValue::new_string("/foo"),
                )])
                .finish(),
            // kept: unrelated attribute only, has an event
            Span::build()
                .name("unrelated_attr")
                .attributes(vec![KeyValue::new(
                    "http.method",
                    AnyValue::new_string("GET"),
                )])
                .events(vec![Event::build().name("event").finish()])
                .finish(),
            // kept: no attributes, no events
            Span::build().name("bare").finish(),
            // removed: matches the exclude rule
            Span::build()
                .name("health")
                .attributes(vec![KeyValue::new(
                    "url.path",
                    AnyValue::new_string("/health"),
                )])
                .finish(),
        ];

        let traces_data = TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: spans.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let mut input = otlp_to_otap(&OtlpProtoMessage::Traces(traces_data));
        // The filter processor normalizes ids before filtering; do the same.
        input.decode_transport_optimized_ids().unwrap();
        let (result, spans_consumed, spans_filtered) = filter.filter(input).unwrap();

        assert_eq!(spans_consumed, 4);
        assert_eq!(spans_filtered, 1);

        let expected = otlp_to_otap(&OtlpProtoMessage::Traces(TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: spans[0..3].to_vec(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));

        assert_equivalent(&[otap_to_otlp(&result)], &[otap_to_otlp(&expected)]);
    }

    /// Scenario: An exclude rule on a span attribute runs over a span that carries
    /// the matching attribute alongside other attributes, as real `/health`
    /// spans do.
    /// Guarantees: The span is removed because one of its attributes matches,
    /// regardless of its other attributes.
    #[test]
    fn test_filter_exclude_span_attribute_removes_match_among_other_attrs() {
        use crate::otap::filter::ValueMatcher;
        use crate::proto::opentelemetry::common::v1::{AnyValue, KeyValue};

        let exclude = TraceMatchProperties::new(
            Vec::new(),
            vec![AttrMatcher {
                key: "url.path".into(),
                value: ValueMatcher::String(Pattern::Exact("/health".into())),
            }],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        let filter = TraceFilter::new(None, Some(exclude));

        let spans = vec![
            // kept
            Span::build()
                .name("other_path")
                .attributes(vec![
                    KeyValue::new("url.path", AnyValue::new_string("/foo")),
                    KeyValue::new("http.method", AnyValue::new_string("GET")),
                ])
                .finish(),
            // removed: url.path matches even though http.method does not
            Span::build()
                .name("health")
                .attributes(vec![
                    KeyValue::new("url.path", AnyValue::new_string("/health")),
                    KeyValue::new("http.method", AnyValue::new_string("GET")),
                ])
                .finish(),
        ];

        let traces_data = TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: spans.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let mut input = otlp_to_otap(&OtlpProtoMessage::Traces(traces_data));
        input.decode_transport_optimized_ids().unwrap();
        let (result, spans_consumed, spans_filtered) = filter.filter(input).unwrap();

        assert_eq!(spans_consumed, 2);
        assert_eq!(spans_filtered, 1);

        let expected = otlp_to_otap(&OtlpProtoMessage::Traces(TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: spans[0..1].to_vec(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));

        assert_equivalent(&[otap_to_otlp(&result)], &[otap_to_otlp(&expected)]);
    }

    /// Scenario: A traces payload carries a SpanEventAttrs batch but its parent
    /// SpanEvents batch is absent, while an exclude rule leaves every span kept.
    /// Guarantees: The orphan attribute batch is rejected with
    /// UnexpectedRecordBatchState even though no span would be removed.
    #[test]
    fn test_filter_rejects_span_event_attrs_without_span_events() {
        use crate::proto::opentelemetry::common::v1::{AnyValue, KeyValue};
        use crate::proto::opentelemetry::trace::v1::span::Event;

        // Exclude a name that no span has, so every span survives filtering.
        let exclude = TraceMatchProperties::new(
            Vec::new(),
            Vec::new(),
            Pattern::many_exact(&["never_matches"]),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        let filter = TraceFilter::new(None, Some(exclude));

        let span = Span::build()
            .name("span_name_1")
            .events(vec![
                Event::build()
                    .name("an_event")
                    .attributes(vec![KeyValue::new(
                        "event_attr1",
                        AnyValue::new_string("hi"),
                    )])
                    .finish(),
            ])
            .finish();

        let traces_data = TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![span],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let mut input = otlp_to_otap(&OtlpProtoMessage::Traces(traces_data));
        // Drop the parent SpanEvents batch, leaving the SpanEventAttrs orphaned.
        let _ = input.remove(ArrowPayloadType::SpanEvents);
        assert!(input.get(ArrowPayloadType::SpanEventAttrs).is_some());

        let result = filter.filter(input);
        assert!(matches!(
            result,
            Err(Error::UnexpectedRecordBatchState { .. })
        ));
    }

    /// Scenario: A traces payload carries a SpanLinkAttrs batch but its parent
    /// SpanLinks batch is absent, while an exclude rule leaves every span kept.
    /// Guarantees: The orphan attribute batch is rejected with
    /// UnexpectedRecordBatchState even though no span would be removed.
    #[test]
    fn test_filter_rejects_span_link_attrs_without_span_links() {
        use crate::proto::opentelemetry::common::v1::{AnyValue, KeyValue};
        use crate::proto::opentelemetry::trace::v1::span::Link;

        // Exclude a name that no span has, so every span survives filtering.
        let exclude = TraceMatchProperties::new(
            Vec::new(),
            Vec::new(),
            Pattern::many_exact(&["never_matches"]),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        let filter = TraceFilter::new(None, Some(exclude));

        let span = Span::build()
            .name("span_name_1")
            .links(vec![
                Link::build()
                    .trace_id(vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15])
                    .span_id(vec![17, 18, 19, 20, 21, 22, 23, 24])
                    .attributes(vec![KeyValue::new(
                        "link_attr1",
                        AnyValue::new_string("hello"),
                    )])
                    .finish(),
            ])
            .finish();

        let traces_data = TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![span],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let mut input = otlp_to_otap(&OtlpProtoMessage::Traces(traces_data));
        // Drop the parent SpanLinks batch, leaving the SpanLinkAttrs orphaned.
        let _ = input.remove(ArrowPayloadType::SpanLinks);
        assert!(input.get(ArrowPayloadType::SpanLinkAttrs).is_some());

        let result = filter.filter(input);
        assert!(matches!(
            result,
            Err(Error::UnexpectedRecordBatchState { .. })
        ));
    }
}
