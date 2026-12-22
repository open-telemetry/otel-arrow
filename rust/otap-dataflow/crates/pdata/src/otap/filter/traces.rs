// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! This module focuses on taking a filter definition for Traces and building a filter
//! as a BooleanArray for the Spans, ResourceAttr, SpansAttr, SpanEvents, SpanEventAttrs, and SpanLinkAttrs OTAP Record Batches
//!

use crate::arrays::{get_optional_array_from_struct_array_from_record_batch, get_required_array};
use crate::otap::OtapArrowRecords;
use crate::otap::error::{Error, Result};
use crate::otap::filter::{
    AttrMatcher, IdBitmapPool, MatchMode, Pattern, combine_masks, filter_otap_batch,
    nulls_to_false, parents_with_matching_attrs, records_with_matching_resource,
    selected_child_rows,
};
use crate::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use crate::schema::consts;
use arrow::array::{BooleanArray, RecordBatch};
use arrow::buffer::BooleanBuffer;
use arrow::compute::filter_record_batch;
use arrow::datatypes::UInt32Type;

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
    /// Include rules keep spans that match all of their configured criteria,
    /// where event and link criteria require the span to have at least one
    /// matching event or link. Exclude rules drop spans that match any of their
    /// span-level criteria (resource attributes, span names, span attributes);
    /// exclude event and link criteria only prune the matching events and links,
    /// they never drop the span. Child batches keep only rows whose parent is
    /// kept.
    ///
    /// `pool` is borrowed from the caller so that paged-bitmap allocations are
    /// reused across batches. See [`crate::otap::filter::IdBitmapPool`].
    ///
    /// returns tuple of (filtered batch, spans_consumed, spans_filtered)
    pub fn filter(
        &self,
        mut traces_payload: OtapArrowRecords,
        pool: &mut IdBitmapPool,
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

        let include = match &self.include {
            Some(include) => Some(include.match_spans(&traces_payload, MatchMode::All)?),
            None => None,
        };
        let exclude = match &self.exclude {
            Some(exclude) => Some(exclude.match_spans(&traces_payload, MatchMode::Any)?),
            None => None,
        };

        // Build the span keep mask from the span-level matches. Include keeps
        // only spans it matched; exclude drops spans it matched. Event and link
        // criteria already fed into the include span mask (presence required),
        // but never into the exclude span mask (prune only).
        let mut keep: Option<BooleanArray> = None;
        if let Some(include) = &include
            && let Some(spans) = &include.spans
        {
            keep = Some(spans.clone());
        }
        if let Some(exclude) = &exclude
            && let Some(spans) = &exclude.spans
        {
            let not_excluded = arrow::compute::not(spans)
                .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
            keep = Some(combine_masks(keep, not_excluded)?);
        }
        let span_filter =
            keep.unwrap_or_else(|| BooleanArray::from(BooleanBuffer::new_set(num_spans)));
        debug_assert_eq!(span_filter.len(), num_spans);

        // Row-level keep masks for events and links: keep events the include rule
        // matched (when it configures event criteria) and drop events the exclude
        // rule matched (its event criteria prune rows only).
        let event_keep = row_keep_mask(
            include.as_ref().and_then(|m| m.events.as_ref()),
            exclude.as_ref().and_then(|m| m.events.as_ref()),
        )?;
        let link_keep = row_keep_mask(
            include.as_ref().and_then(|m| m.links.as_ref()),
            exclude.as_ref().and_then(|m| m.links.as_ref()),
        )?;

        // Pre-prune event and link rows (and their attributes) by their own
        // criteria before the parent propagation. filter_otap_batch then
        // removes events/links of dropped spans and their attributes.
        prune_child_rows(
            &mut traces_payload,
            ArrowPayloadType::SpanEvents,
            ArrowPayloadType::SpanEventAttrs,
            event_keep,
            pool,
        )?;
        prune_child_rows(
            &mut traces_payload,
            ArrowPayloadType::SpanLinks,
            ArrowPayloadType::SpanLinkAttrs,
            link_keep,
            pool,
        )?;

        let filtered_count = num_spans as u64 - span_filter.true_count() as u64;
        let filtered = filter_otap_batch(&span_filter, &traces_payload, pool)?;
        Ok((filtered, num_spans as u64, filtered_count))
    }
}

/// Combines the row-level include and exclude masks for a child batch (events or
/// links) into a single keep mask: keep rows the include rule matched and drop
/// rows the exclude rule matched. Returns `None` when neither rule constrains
/// this child, meaning every row is kept by its parent alone.
fn row_keep_mask(
    include: Option<&BooleanArray>,
    exclude: Option<&BooleanArray>,
) -> Result<Option<BooleanArray>> {
    let mut keep: Option<BooleanArray> = include.cloned();
    if let Some(exclude) = exclude {
        let not_excluded =
            arrow::compute::not(exclude).map_err(|e| Error::ColumnLengthMismatch { source: e })?;
        keep = Some(combine_masks(keep, not_excluded)?);
    }
    Ok(keep)
}

/// Applies a row-level keep mask to a child batch (events or links) in place,
/// along with its attribute batch, if the batch and the mask are both present.
/// A no-op when the mask keeps every row.
///
/// The attribute batch is pruned here because `filter_otap_batch` only
/// propagates removals from the root; when every span survives it returns the
/// payload unchanged and would leave attributes of the pruned rows behind.
/// Batches left with no rows are removed rather than stored empty.
fn prune_child_rows(
    payload: &mut OtapArrowRecords,
    payload_type: ArrowPayloadType,
    attrs_payload_type: ArrowPayloadType,
    keep: Option<BooleanArray>,
    pool: &mut IdBitmapPool,
) -> Result<()> {
    let Some(keep) = keep else {
        return Ok(());
    };
    let Some(batch) = payload.get(payload_type) else {
        return Ok(());
    };
    if keep.false_count() == 0 {
        return Ok(());
    }

    let pruned_attrs = match payload.get(attrs_payload_type) {
        Some(attrs) => {
            let mut bitmap = pool.acquire();
            let selection = selected_child_rows::<UInt32Type>(
                batch,
                attrs,
                attrs_payload_type,
                &keep,
                &mut bitmap,
            );
            pool.release(bitmap);
            let selection = selection?;
            Some(
                filter_record_batch(attrs, &selection)
                    .map_err(|e| Error::ColumnLengthMismatch { source: e })?,
            )
        }
        None => None,
    };
    let pruned =
        filter_record_batch(batch, &keep).map_err(|e| Error::ColumnLengthMismatch { source: e })?;

    set_or_remove(payload, payload_type, pruned);
    if let Some(pruned_attrs) = pruned_attrs {
        set_or_remove(payload, attrs_payload_type, pruned_attrs);
    }
    Ok(())
}

/// Stores a pruned child batch, or removes the payload type when no rows remain.
fn set_or_remove(payload: &mut OtapArrowRecords, payload_type: ArrowPayloadType, rb: RecordBatch) {
    if rb.num_rows() == 0 {
        let _ = payload.remove(payload_type);
    } else {
        // Safety: removing rows from a valid child batch yields a valid child batch.
        payload
            .set(payload_type, rb)
            .expect("filter did not change validity");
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
    /// `mode`.
    ///
    /// The returned `spans` mask is `None` when the rule configures no criteria
    /// that select spans. For include rules (`MatchMode::All`) event and link
    /// criteria contribute to `spans`: the span is selected only if it has at
    /// least one event or link matching those criteria. For exclude rules
    /// (`MatchMode::Any`) event and link criteria never contribute to `spans`;
    /// they only populate `events` and `links` so the caller can prune those
    /// rows while keeping the span.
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

        // Span-level criteria (resource attributes, span names, span attributes)
        // contribute to the span mask directly. We only allocate the running
        // mask once the first such criterion is seen.
        let mut span_mask: Option<BooleanArray> = None;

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
            span_mask = Some(mode.fold(span_mask, criterion)?);
        }

        if !self.span_names.is_empty() {
            let criterion = self.get_span_filter(spans)?;
            span_mask = Some(mode.fold(span_mask, criterion)?);
        }

        if !self.span_attributes.is_empty() {
            let criterion = parents_with_matching_attrs(
                traces_payload,
                &self.span_attributes,
                ArrowPayloadType::SpanAttrs,
                span_ids,
                num_spans,
            )?;
            span_mask = Some(mode.fold(span_mask, criterion)?);
        }

        let mut events = None;
        if !self.event_names.is_empty() || !self.event_attributes.is_empty() {
            if let Some(span_events) = traces_payload.get(ArrowPayloadType::SpanEvents) {
                let event_matches = self.match_events(traces_payload, span_events, mode)?;
                // Include rules require the span to own a matching event.
                if mode == MatchMode::All {
                    let criterion =
                        spans_with_matching_children(span_events, span_ids, &event_matches)?;
                    span_mask = Some(mode.fold(span_mask, criterion)?);
                }
                events = Some(event_matches);
            } else if mode == MatchMode::All {
                // No events exist, so no span can own a matching event.
                let criterion = BooleanArray::from(BooleanBuffer::new_unset(num_spans));
                span_mask = Some(mode.fold(span_mask, criterion)?);
            }
        }

        let mut links = None;
        if !self.link_attributes.is_empty() {
            if let Some(span_links) = traces_payload.get(ArrowPayloadType::SpanLinks) {
                let link_matches = parents_with_matching_attrs(
                    traces_payload,
                    &self.link_attributes,
                    ArrowPayloadType::SpanLinkAttrs,
                    span_links.column_by_name(consts::ID),
                    span_links.num_rows(),
                )?;
                if mode == MatchMode::All {
                    let criterion =
                        spans_with_matching_children(span_links, span_ids, &link_matches)?;
                    span_mask = Some(mode.fold(span_mask, criterion)?);
                }
                links = Some(link_matches);
            } else if mode == MatchMode::All {
                let criterion = BooleanArray::from(BooleanBuffer::new_unset(num_spans));
                span_mask = Some(mode.fold(span_mask, criterion)?);
            }
        }

        Ok(SpanMatches {
            spans: span_mask,
            events,
            links,
        })
    }

    /// Matches span events against this rule's event name and event attribute
    /// criteria, combined by `mode`. The caller guarantees at least one of the
    /// two criteria is configured.
    fn match_events(
        &self,
        traces_payload: &OtapArrowRecords,
        span_events: &RecordBatch,
        mode: MatchMode,
    ) -> Result<BooleanArray> {
        let num_events = span_events.num_rows();
        let mut matched: Option<BooleanArray> = None;

        if !self.event_names.is_empty() {
            let criterion = self.get_span_event_filter(span_events)?;
            matched = Some(mode.fold(matched, criterion)?);
        }

        if !self.event_attributes.is_empty() {
            let criterion = parents_with_matching_attrs(
                traces_payload,
                &self.event_attributes,
                ArrowPayloadType::SpanEventAttrs,
                span_events.column_by_name(consts::ID),
                num_events,
            )?;
            matched = Some(mode.fold(matched, criterion)?);
        }

        Ok(matched.unwrap_or_else(|| mode.empty(num_events)))
    }

    /// Creates a booleanarray that will filter a span record batch based on the
    /// span name. A span should have one of the defined span names. The caller
    /// guarantees span_names is non-empty.
    fn get_span_filter(&self, spans: &RecordBatch) -> Result<BooleanArray> {
        debug_assert!(!self.span_names.is_empty());
        let num_rows = spans.num_rows();
        let mut filter: BooleanArray = BooleanArray::from(BooleanBuffer::new_unset(num_rows));
        let names_column = get_required_array(spans, consts::NAME)?;
        for name in &self.span_names {
            let name_filter = name.matches(names_column)?;
            filter = arrow::compute::or_kleene(&name_filter, &filter)
                .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
        }
        Ok(nulls_to_false(&filter))
    }

    /// Creates a booleanarray that will filter a span_event record batch based on
    /// the defined event names we want to match. The caller guarantees
    /// event_names is non-empty.
    fn get_span_event_filter(&self, span_events: &RecordBatch) -> Result<BooleanArray> {
        debug_assert!(!self.event_names.is_empty());
        let num_rows = span_events.num_rows();
        let mut filter: BooleanArray = BooleanArray::from(BooleanBuffer::new_unset(num_rows));
        let names_column = get_required_array(span_events, consts::NAME)?;
        for name in &self.event_names {
            let name_filter = name.matches(names_column)?;
            filter = arrow::compute::or_kleene(&name_filter, &filter)
                .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
        }
        Ok(nulls_to_false(&filter))
    }
}

/// The result of matching spans against one rule.
struct SpanMatches {
    /// Spans the rule selects at the span level, or `None` when the rule
    /// configures no span-selecting criteria.
    spans: Option<BooleanArray>,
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
    let parent_ids_column = get_required_array(children, consts::PARENT_ID)?;
    let matching_parent_ids = crate::otap::filter::get_ids(parent_ids_column, child_matches)?;
    crate::otap::filter::build_id_filter(span_ids, matching_parent_ids)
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
        let (result, spans_consumed, spans_filtered) =
            filter.filter(input, &mut IdBitmapPool::new()).unwrap();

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
        let (result, spans_consumed, spans_filtered) =
            filter.filter(input, &mut IdBitmapPool::new()).unwrap();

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

        let (result, spans_consumed, spans_filtered) =
            filter.filter(input, &mut IdBitmapPool::new()).unwrap();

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
        let (result, spans_consumed, spans_filtered) =
            filter.filter(input, &mut IdBitmapPool::new()).unwrap();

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
        let (result, spans_consumed, spans_filtered) =
            filter.filter(input, &mut IdBitmapPool::new()).unwrap();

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

        let result = filter.filter(input, &mut IdBitmapPool::new());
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

        let result = filter.filter(input, &mut IdBitmapPool::new());
        assert!(matches!(
            result,
            Err(Error::UnexpectedRecordBatchState { .. })
        ));
    }

    /// Scenario: A span-name-only include rule runs over two spans that both match
    /// the name but where only one has events, both when filtered together and
    /// each on its own.
    /// Guarantees: Both matching spans survive regardless of whether the
    /// SpanEvents table is present, so an unrelated child table never influences
    /// which parents a name-only rule keeps.
    #[test]
    fn test_filter_include_span_name_keeps_spans_without_events() {
        use crate::proto::opentelemetry::trace::v1::span::Event;

        let include = TraceMatchProperties::new(
            Vec::new(),
            Vec::new(),
            Pattern::many_exact(&["checkout"]),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        let filter = TraceFilter::new(Some(include), None);

        let with_event = Span::build()
            .name("checkout")
            .events(vec![Event::build().name("started").finish()])
            .finish();
        let without_event = Span::build().name("checkout").finish();

        // Run the filter over an explicit list of spans and return the kept set.
        let run = |spans: Vec<Span>| {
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
            // The filter processor normalizes ids before filtering; do the same.
            input.decode_transport_optimized_ids().unwrap();
            let (result, _, _) = filter.filter(input, &mut IdBitmapPool::new()).unwrap();
            otap_to_otlp(&result)
        };

        // Together: both checkout spans survive.
        let together = run(vec![with_event.clone(), without_event.clone()]);
        let expected_together = otlp_to_otap(&OtlpProtoMessage::Traces(TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![with_event.clone(), without_event.clone()],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));
        assert_equivalent(&[together], &[otap_to_otlp(&expected_together)]);

        // Individually: the event-less span survives on its own.
        let alone = run(vec![without_event.clone()]);
        let expected_alone = otlp_to_otap(&OtlpProtoMessage::Traces(TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![without_event],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));
        assert_equivalent(&[alone], &[otap_to_otlp(&expected_alone)]);
    }

    /// Scenario: A span has two events, A and B, and an exclude rule matches event
    /// B by name.
    /// Guarantees: The span is kept with only event A; exclude event criteria
    /// prune the matching event rather than dropping the whole span.
    #[test]
    fn test_filter_exclude_event_name_prunes_event_keeps_span() {
        use crate::proto::opentelemetry::trace::v1::span::Event;

        let exclude = TraceMatchProperties::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Pattern::many_exact(&["B"]),
            Vec::new(),
            Vec::new(),
        );
        let filter = TraceFilter::new(None, Some(exclude));

        let span = Span::build()
            .name("span_1")
            .events(vec![
                Event::build().name("A").finish(),
                Event::build().name("B").finish(),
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
        input.decode_transport_optimized_ids().unwrap();
        let (result, spans_consumed, spans_filtered) =
            filter.filter(input, &mut IdBitmapPool::new()).unwrap();

        assert_eq!(spans_consumed, 1);
        assert_eq!(spans_filtered, 0);

        let expected = otlp_to_otap(&OtlpProtoMessage::Traces(TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![
                        Span::build()
                            .name("span_1")
                            .events(vec![Event::build().name("A").finish()])
                            .finish(),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));
        assert_equivalent(&[otap_to_otlp(&result)], &[otap_to_otlp(&expected)]);
    }

    /// Scenario: A span has two links, one with `tier=internal` and one with
    /// `tier=external`, and an exclude rule matches the link attribute
    /// `tier=external`.
    /// Guarantees: The span is kept with only the internal link; exclude link
    /// criteria prune the matching link rather than dropping the whole span.
    #[test]
    fn test_filter_exclude_link_attribute_prunes_link_keeps_span() {
        use crate::otap::filter::ValueMatcher;
        use crate::proto::opentelemetry::common::v1::{AnyValue, KeyValue};
        use crate::proto::opentelemetry::trace::v1::span::Link;

        let exclude = TraceMatchProperties::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![AttrMatcher {
                key: "tier".into(),
                value: ValueMatcher::String(Pattern::Exact("external".into())),
            }],
        );
        let filter = TraceFilter::new(None, Some(exclude));

        let internal_link = Link::build()
            .trace_id([1u8; 16])
            .span_id([1u8; 8])
            .attributes(vec![KeyValue::new(
                "tier",
                AnyValue::new_string("internal"),
            )])
            .finish();
        let external_link = Link::build()
            .trace_id([2u8; 16])
            .span_id([2u8; 8])
            .attributes(vec![KeyValue::new(
                "tier",
                AnyValue::new_string("external"),
            )])
            .finish();

        let span = Span::build()
            .name("span_1")
            .links(vec![internal_link.clone(), external_link])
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
        input.decode_transport_optimized_ids().unwrap();
        let (result, spans_consumed, spans_filtered) =
            filter.filter(input, &mut IdBitmapPool::new()).unwrap();

        assert_eq!(spans_consumed, 1);
        assert_eq!(spans_filtered, 0);

        let expected = otlp_to_otap(&OtlpProtoMessage::Traces(TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![
                        Span::build()
                            .name("span_1")
                            .links(vec![internal_link])
                            .finish(),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));
        assert_equivalent(&[otap_to_otlp(&result)], &[otap_to_otlp(&expected)]);

        // Checked directly on OTAP: OTLP conversion hides dangling attribute rows.
        assert_attrs_reference_children(
            &result,
            ArrowPayloadType::SpanLinks,
            ArrowPayloadType::SpanLinkAttrs,
            1,
        );
    }

    /// Collects a u32 (possibly dictionary-encoded) id column as plain values.
    fn u32_column(rb: &RecordBatch, name: &str) -> Vec<u32> {
        use arrow::array::AsArray;
        let col = rb.column_by_name(name).expect("id column present");
        let col = arrow::compute::cast(col, &arrow::datatypes::DataType::UInt32).unwrap();
        col.as_primitive::<UInt32Type>()
            .iter()
            .map(|v| v.expect("non-null id"))
            .collect()
    }

    /// Asserts the attribute batch has `expected_rows` rows and every row's
    /// `parent_id` references a row that still exists in the child batch.
    fn assert_attrs_reference_children(
        result: &OtapArrowRecords,
        child_type: ArrowPayloadType,
        attrs_type: ArrowPayloadType,
        expected_rows: usize,
    ) {
        let attrs = result.get(attrs_type).expect("attribute batch present");
        assert_eq!(attrs.num_rows(), expected_rows);
        let child = result.get(child_type).expect("child batch present");
        let child_ids = u32_column(child, consts::ID);
        for parent_id in u32_column(attrs, consts::PARENT_ID) {
            assert!(
                child_ids.contains(&parent_id),
                "attribute parent_id {parent_id} has no matching {child_type:?} row"
            );
        }
    }

    /// Scenario: A single span has two events that each carry one attribute,
    /// and an exclude rule matches one event by name, so every span survives.
    /// Guarantees: The pruned event's attribute row is removed from the
    /// SpanEventAttrs batch and every remaining attribute row references a
    /// surviving event, even though no span is dropped.
    #[test]
    fn test_filter_exclude_event_name_prunes_event_attrs_when_all_spans_kept() {
        use crate::proto::opentelemetry::common::v1::{AnyValue, KeyValue};
        use crate::proto::opentelemetry::trace::v1::span::Event;

        let exclude = TraceMatchProperties::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Pattern::many_exact(&["B"]),
            Vec::new(),
            Vec::new(),
        );
        let filter = TraceFilter::new(None, Some(exclude));

        let event = |name: &str| {
            Event::build()
                .name(name)
                .attributes(vec![KeyValue::new("event", AnyValue::new_string(name))])
                .finish()
        };
        let span = Span::build()
            .name("span_1")
            .events(vec![event("A"), event("B")])
            .finish();

        let mut input = otlp_to_otap(&OtlpProtoMessage::Traces(TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![span],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));
        input.decode_transport_optimized_ids().unwrap();
        assert_eq!(
            input
                .get(ArrowPayloadType::SpanEventAttrs)
                .unwrap()
                .num_rows(),
            2
        );
        let (result, _, spans_filtered) = filter.filter(input, &mut IdBitmapPool::new()).unwrap();
        assert_eq!(spans_filtered, 0);

        assert_eq!(
            result.get(ArrowPayloadType::SpanEvents).unwrap().num_rows(),
            1
        );
        assert_attrs_reference_children(
            &result,
            ArrowPayloadType::SpanEvents,
            ArrowPayloadType::SpanEventAttrs,
            1,
        );
    }

    /// Scenario: A span's only events and links all match an exclude rule's
    /// event-name and link-attribute criteria, and every one carries an
    /// attribute, so the span survives with no events or links.
    /// Guarantees: The SpanEvents, SpanEventAttrs, SpanLinks, and SpanLinkAttrs
    /// batches are removed entirely rather than left empty or holding
    /// attributes of pruned rows, and the span itself is kept.
    #[test]
    fn test_filter_exclude_prunes_all_events_and_links_removes_attr_batches() {
        use crate::otap::filter::ValueMatcher;
        use crate::proto::opentelemetry::common::v1::{AnyValue, KeyValue};
        use crate::proto::opentelemetry::trace::v1::span::{Event, Link};

        let exclude = TraceMatchProperties::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Pattern::many_exact(&["B"]),
            Vec::new(),
            vec![AttrMatcher {
                key: "tier".into(),
                value: ValueMatcher::String(Pattern::Exact("external".into())),
            }],
        );
        let filter = TraceFilter::new(None, Some(exclude));

        let span = Span::build()
            .name("span_1")
            .events(vec![
                Event::build()
                    .name("B")
                    .attributes(vec![KeyValue::new("k", AnyValue::new_string("v"))])
                    .finish(),
            ])
            .links(vec![
                Link::build()
                    .trace_id([1u8; 16])
                    .span_id([1u8; 8])
                    .attributes(vec![KeyValue::new(
                        "tier",
                        AnyValue::new_string("external"),
                    )])
                    .finish(),
            ])
            .finish();

        let mut input = otlp_to_otap(&OtlpProtoMessage::Traces(TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![span],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));
        input.decode_transport_optimized_ids().unwrap();
        let (result, _, spans_filtered) = filter.filter(input, &mut IdBitmapPool::new()).unwrap();
        assert_eq!(spans_filtered, 0);

        assert_eq!(result.get(ArrowPayloadType::Spans).unwrap().num_rows(), 1);
        for payload_type in [
            ArrowPayloadType::SpanEvents,
            ArrowPayloadType::SpanEventAttrs,
            ArrowPayloadType::SpanLinks,
            ArrowPayloadType::SpanLinkAttrs,
        ] {
            assert!(
                result.get(payload_type).is_none(),
                "{payload_type:?} should be removed"
            );
        }
    }

    /// Scenario: Both include and exclude rules configure event name criteria.
    /// The include rule keeps spans with an event named A or B; the exclude rule
    /// drops event B. A span owns events A and B.
    /// Guarantees: The span survives (it has a matching include event) and keeps
    /// only event A: the kept events are the include matches minus the exclude
    /// matches.
    #[test]
    fn test_filter_include_and_exclude_event_criteria_combine() {
        use crate::proto::opentelemetry::trace::v1::span::Event;

        let include = TraceMatchProperties::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Pattern::many_exact(&["A", "B"]),
            Vec::new(),
            Vec::new(),
        );
        let exclude = TraceMatchProperties::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Pattern::many_exact(&["B"]),
            Vec::new(),
            Vec::new(),
        );
        let filter = TraceFilter::new(Some(include), Some(exclude));

        let span = Span::build()
            .name("span_1")
            .events(vec![
                Event::build().name("A").finish(),
                Event::build().name("B").finish(),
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
        input.decode_transport_optimized_ids().unwrap();
        let (result, spans_consumed, spans_filtered) =
            filter.filter(input, &mut IdBitmapPool::new()).unwrap();

        assert_eq!(spans_consumed, 1);
        assert_eq!(spans_filtered, 0);

        let expected = otlp_to_otap(&OtlpProtoMessage::Traces(TracesData {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![
                        Span::build()
                            .name("span_1")
                            .events(vec![Event::build().name("A").finish()])
                            .finish(),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }));
        assert_equivalent(&[otap_to_otlp(&result)], &[otap_to_otlp(&expected)]);
    }

    /// Scenario: A batch contains one span and a SpanEvents table with an event
    /// whose parent_id references a nonexistent span, while the exclude rule
    /// removes no spans (all spans survive the fast path).
    /// Guarantees: The filter is not an input validator; when no span is removed
    /// the batch passes through unchanged, so the orphan event row is preserved.
    #[test]
    fn test_filter_keeps_orphan_event_rows_when_nothing_removed() {
        use crate::proto::opentelemetry::trace::v1::span::Event;

        // Exclude a span name no span has, so no span is removed.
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
            .name("span_1")
            .events(vec![Event::build().name("event").finish()])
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
        input.decode_transport_optimized_ids().unwrap();

        // Point the single event at a span id that does not exist.
        let events = input
            .get(ArrowPayloadType::SpanEvents)
            .expect("span events present");
        let parent_ids = get_required_array(events, consts::PARENT_ID).unwrap();
        let orphan_parent_ids = arrow::array::UInt16Array::from(vec![u16::MAX; parent_ids.len()]);
        let schema = events.schema();
        let parent_idx = schema.index_of(consts::PARENT_ID).unwrap();
        let mut columns = events.columns().to_vec();
        columns[parent_idx] = std::sync::Arc::new(orphan_parent_ids);
        let orphan_events = RecordBatch::try_new(schema, columns).unwrap();
        input
            .set(ArrowPayloadType::SpanEvents, orphan_events)
            .unwrap();

        let events_before = input
            .get(ArrowPayloadType::SpanEvents)
            .expect("span events present")
            .num_rows();

        let (result, spans_consumed, spans_filtered) =
            filter.filter(input, &mut IdBitmapPool::new()).unwrap();

        assert_eq!(spans_consumed, 1);
        assert_eq!(spans_filtered, 0);
        // The orphan event row is preserved: the filter does not validate parent
        // references when no span is removed.
        assert_eq!(
            result
                .get(ArrowPayloadType::SpanEvents)
                .expect("span events present")
                .num_rows(),
            events_before
        );
    }
}
