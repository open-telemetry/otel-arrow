// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::num::NonZeroU32;
use std::ops::{Range, RangeInclusive};

use arrow::array::{
    Array, ArrayRef, ArrowPrimitiveType, DictionaryArray, PrimitiveArray, RecordBatch,
};
use arrow::datatypes::{ArrowDictionaryKeyType, DataType, UInt8Type, UInt16Type, UInt32Type};

use crate::error::{Error, Result};
use crate::otap::raw_batch_store::POSITION_LOOKUP;
use crate::otap::transform::util::{id_column_dispatch, sort_otap_batch_by_parent_then_id};
use crate::otap::{Logs, Metrics, OtapBatchStore, Traces, num_items};
use crate::otlp::metrics::MetricType;
use crate::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use crate::schema::consts::{ID, METRIC_TYPE, PARENT_ID};

use super::util::{access_column, payload_relations, payload_to_idx, take_record_batch_ranges};

type SplitResult<const N: usize> = Result<Vec<[Option<RecordBatch>; N]>>;

/// Perform a naive split of the provided record batches ensuring that each
/// batch has no more than `max_items` items.
///
/// This is broadly done in two stages:
///
/// 1. Planning - Computes the split boundaries based on the root record batch.
/// 2. Splitting - Splits each record batch into non-overlapping ranges starting
///    with the root record batch.
///
/// # Planning
///
/// Logs and Traces are relatively trivial to plan because every entry in the
/// root record batch represents a single item. To chunk a record batch into
/// items of at most `max_items`, we simply chunk the range 0..len into `max_items`
/// sized pieces with some offset for the first chunk to make it fit evenly.
///
/// For metrics we need to handle the fact that each metric row corresponds to
/// multiple data points in one of four data point tables. That requires effectively
/// a join between the root metrics table and the data points tables to compute
/// how many items each row accounts for.
///
/// Uneven item sizes also introduces the problem of infeasibility where we may
/// have to break up individual metrics into more than one metric. The current
/// implementation does not handle this case, but rather emits a single metric
/// in its own batch in the case that there is a single one with more than max items.
///
/// # Splitting
///
/// Splitting is done starting at the root. We sort all record batches
/// by their parent_id if present and then id. For each batch, we identify the
/// id ranges that are a part of the current slice. Then we recursively split the
/// children by matching their parent_id column to our id ranges. This continues
/// until we hit a record batch without an id column.
pub fn split<const N: usize>(
    batches: &mut [[Option<RecordBatch>; N]],
    max_items: NonZeroU32,
) -> SplitResult<N> {
    split_with_sources(batches, max_items, |_, _| {})
}

/// Reports the input index and number of fragments as each split is executed.
/// The callback observes provenance before later concatenation can redact rows.
pub(crate) fn split_with_sources<const N: usize>(
    batches: &mut [[Option<RecordBatch>; N]],
    max_items: NonZeroU32,
    mut fragments: impl FnMut(usize, usize),
) -> SplitResult<N> {
    if batches.is_empty() {
        return Ok(vec![]);
    }

    let root_type = match N {
        Logs::COUNT => ArrowPayloadType::Logs,
        Metrics::COUNT => ArrowPayloadType::UnivariateMetrics,
        Traces::COUNT => ArrowPayloadType::Spans,
        _ => unreachable!(),
    };
    let root_idx = payload_to_idx(root_type);

    let original_len = batches.len();
    let mut output = Vec::with_capacity(original_len);
    // Track total items seen across batches so that split boundaries align
    // with the downstream concatenation step. Without this, trailing chunks
    // from one batch may be too small to meet the batch processor's
    // lower_limit when concatenated.
    let mut total_items: usize = 0;
    #[allow(clippy::needless_range_loop)]
    for i in 0..original_len {
        // TODO: Can we make this impossible by OtapBatchStore guarantees?
        if batches[i][root_idx].is_none() {
            continue;
        };

        // Sort
        let mut batch = std::mem::replace(&mut batches[i], std::array::from_fn(|_| None));
        sort_otap_batch_by_parent_then_id(&mut batch)?;

        // Plan
        let root_rb = batch[root_idx].as_ref().expect("root");
        let ranges = match N {
            Metrics::COUNT => plan_metrics_split(root_rb, &batch, max_items)?,
            Logs::COUNT | Traces::COUNT => plan_split(root_rb, max_items, total_items)?,
            _ => unreachable!(),
        };

        total_items += num_items(&batch);

        // Execute
        let start = output.len();
        execute_split(batch, root_type, &ranges, &mut output)?;
        fragments(i, output.len() - start);
    }

    Ok(output)
}

/// Compute split boundaries as row ranges over the sorted root table, requires
/// that all record batches in the input are sorted first by parent_id (if present)
/// then id. Also requires the root record batch is present.
///
///  Returns `N` non-overlapping,
/// sorted ranges that cover the entire root.
fn plan_split(
    root_rb: &RecordBatch,
    max_items: NonZeroU32,
    offset: usize,
) -> Result<Vec<Range<usize>>> {
    let n_rows = root_rb.num_rows();
    let max = max_items.get() as usize;

    // Size the first chunk to fill the remainder of the current
    // concatenation bin. This ensures that when `generic_concatenate`
    // later processes the split output, the trailing chunk from the
    // previous batch plus this first chunk fit exactly into `max_items`.
    // This may not be a behavior that's important in the future.
    let remainder = offset % max;
    let first_chunk_size = max - remainder;

    let mut ranges = Vec::new();
    let mut pos = 0;
    let mut chunk_size = first_chunk_size;
    while pos < n_rows {
        let end = (pos + chunk_size).min(n_rows);
        ranges.push(pos..end);
        pos = end;
        chunk_size = max;
    }

    Ok(ranges)
}

/// Compute split boundaries for metrics based on data point counts.
///
/// Unlike logs/traces where each root row is one item, each metric row may
/// correspond to many data points. The `metric_type` column indicates which
/// data points table to look in, and [`find_rows_by_parent_id_range`] counts
/// matching rows.
///
/// Dispatches on the id column's native type (UInt16/UInt32), following the
/// same pattern as [`get_contiguous_id_ranges`].
fn plan_metrics_split(
    root_rb: &RecordBatch,
    batch: &[Option<RecordBatch>],
    max_items: NonZeroU32,
) -> Result<Vec<Range<usize>>> {
    let row_count = root_rb.num_rows();
    if row_count == 0 {
        return Ok(vec![]);
    }

    let max_items = max_items.get() as usize;
    let scan = MetricDataPointsIter::new(batch)?;

    let mut ranges = Vec::new();
    let mut range_start = 0;
    let mut item_count: usize = 0;

    for (row, (_payload_type, data_points)) in scan.enumerate() {
        let points = match data_points {
            Some(dp) => dp.range.len(),
            None => 0,
        };

        // If adding this metric would exceed the limit, cut the current range
        // and start a new one.
        //
        // Note: A single metric that exceeds the limit will always cause
        // item_count + points > max_items on the next iteration. This causes
        // the metric to be emitted as its own range.
        //
        // FIXME: We should split metrics that exceed the limit into multiple metrics.
        if item_count + points > max_items && row > range_start {
            ranges.push(range_start..row);
            range_start = row;
            item_count = 0;
        }

        item_count += points;
    }

    // Push the final range.
    if range_start < row_count {
        ranges.push(range_start..row_count);
    }

    Ok(ranges)
}

/// Cursor over sorted `parent_id` values in a data points table.
struct DpCursor<'a> {
    parent_ids: &'a [u16],
    pos: usize,
}

impl DpCursor<'_> {
    /// Advance the cursor to find all rows where `parent_id == id`.
    ///
    /// Returns the row range in the full table (accounting for
    /// the null rows at the front).
    fn advance_to(&mut self, id: u16) -> Range<usize> {
        let pids = self.parent_ids;

        // Skip past any parent_ids that are less than the target id.
        while self.pos < pids.len() && pids[self.pos] < id {
            self.pos += 1;
        }

        // Count consecutive matching parent_ids.
        let start = self.pos;
        while self.pos < pids.len() && pids[self.pos] == id {
            self.pos += 1;
        }

        start..self.pos
    }
}

/// Iterator performing a merge-join between the sorted `UnivariateMetrics`
/// id column and each data points table's sorted `parent_id` column.
///
/// Yields `(metric_id, payload_type, dp_row_range)` for every metric row.
/// Null-id rows (sorted to front) yield an empty range. The `dp_row_range`
/// is a half-open range into the full data points record batch (i.e. it
/// accounts for the null `parent_id` rows that sort to the front).
struct MetricDataPointsIter<'a> {
    metric_ids: &'a [u16],
    metric_types: &'a [u8],
    null_count: usize,
    pos: usize,
    datapoints: [Option<DpCursor<'a>>; 4],
}

impl<'a> MetricDataPointsIter<'a> {
    fn new(batch: &'a [Option<RecordBatch>]) -> Result<Self> {
        let metrics_idx = payload_to_idx(ArrowPayloadType::UnivariateMetrics);
        let Some(ref metrics_rb) = batch[metrics_idx] else {
            return Err(Error::MetricRecordNotFound);
        };

        let id_col = metrics_rb
            .column_by_name(ID)
            .ok_or_else(|| Error::ColumnNotFound {
                name: ID.to_string(),
            })?
            .as_any()
            .downcast_ref::<PrimitiveArray<UInt16Type>>()
            .expect("Metrics have u16 ids");

        let metric_type_col = metrics_rb
            .column_by_name(METRIC_TYPE)
            .ok_or_else(|| Error::ColumnNotFound {
                name: METRIC_TYPE.to_string(),
            })?
            .as_any()
            .downcast_ref::<PrimitiveArray<UInt8Type>>()
            .expect("metric_type is UInt8");

        let mut ret = Self {
            metric_ids: id_col.values(),
            metric_types: metric_type_col.values(),
            null_count: id_col.null_count(),
            pos: 0,
            datapoints: [const { None }; 4],
        };

        let metric_types = [
            MetricType::Gauge,
            MetricType::Sum,
            MetricType::Histogram,
            MetricType::ExponentialHistogram,
            MetricType::Summary,
        ];

        for m_type in metric_types {
            // safety: the metric types defined above are the "valid" ones
            let slot = Self::dp_idx(m_type).expect("Valid metrics types");
            if ret.datapoints[slot].is_some() {
                // Gauge and Sum share slot 0 (both use NumberDataPoints).
                continue;
            }

            let dp_payload = payload_from_metric_type(m_type as u8)?;
            let dp_idx = payload_to_idx(dp_payload);
            let Some(ref dp_rb) = batch[dp_idx] else {
                continue;
            };

            let parent_id_col = dp_rb
                .column_by_name(PARENT_ID)
                .ok_or_else(|| Error::ColumnNotFound {
                    name: PARENT_ID.to_string(),
                })?
                .as_any()
                .downcast_ref::<PrimitiveArray<UInt16Type>>()
                .expect("Data points have u16 parent_ids");

            ret.datapoints[slot] = Some(DpCursor {
                parent_ids: parent_id_col.values(),
                pos: parent_id_col.null_count(),
            });
        }

        Ok(ret)
    }

    /// Map a [`MetricType`] to the data-points cursor slot (0..4).
    fn dp_idx(m_type: MetricType) -> Result<usize> {
        match m_type {
            MetricType::Empty => Err(Error::EmptyMetricType),
            MetricType::Gauge | MetricType::Sum => Ok(0),
            _ => Ok(m_type as usize - 2),
        }
    }
}

struct DataPointRange {
    // Knowing what payload this joined to is probably nice information to track
    #[allow(unused)]
    payload_type: ArrowPayloadType,
    range: Range<usize>,
}

impl<'a> Iterator for MetricDataPointsIter<'a> {
    type Item = (u16, Option<DataPointRange>);

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.metric_ids.len() {
            return None;
        }

        let pos = self.pos;
        let id = self.metric_ids[pos];
        let mt = self.metric_types[pos];
        self.pos += 1;

        let Ok(metric_type) = MetricType::try_from(mt) else {
            return Some((id, None));
        };

        let Ok(payload_type) = payload_from_metric_type(mt) else {
            return Some((id, None));
        };

        // Null id rows are sorted to the front and have no data points.
        if pos < self.null_count {
            return Some((id, None));
        }

        // safety: payload_from_metric_type only returns Ok() if that metric
        // type is valid and not empty.
        let slot = Self::dp_idx(metric_type).expect("Valid metric type");
        let Some(cursor) = &mut self.datapoints[slot] else {
            return Some((id, None));
        };

        let range = cursor.advance_to(id);
        let data_points = DataPointRange {
            payload_type,
            range,
        };

        Some((id, Some(data_points)))
    }
}

/// Execute a split according to the given ranges.
///
/// The batch **must** already be sorted (e.g. by [`sort_otap_batch_by_parent_then_id`]).
/// Produces one `[Option<RecordBatch>; N]` per range, pushed to `output` in
/// the same order as `ranges`.
fn execute_split<const N: usize>(
    mut batch: [Option<RecordBatch>; N],
    root_type: ArrowPayloadType,
    ranges: &[Range<usize>],
    output: &mut Vec<[Option<RecordBatch>; N]>,
) -> Result<()> {
    // Entire batch fits into the required limit -- push as-is.
    if ranges.len() == 1 {
        output.push(batch);
        return Ok(());
    }

    let root_idx = POSITION_LOOKUP[root_type as usize];
    let root = batch[root_idx].take().expect("root must be present");

    // Range preconditions
    debug_assert!(!ranges.is_empty());
    debug_assert!(ranges.iter().all(|r| r.start < r.end));
    debug_assert!(ranges.windows(2).all(|w| w[0].end == w[1].start));
    debug_assert_eq!(ranges.first().expect("one range").start, 0);
    debug_assert_eq!(ranges.last().expect("one range").end, root.num_rows());

    // Process one range at a time: slice the root and all children for this
    // range, assemble a completereange output batch, and push it.
    for range in ranges {
        let root_slice = root.slice(range.start, range.end - range.start);
        let mut out_batch: [Option<RecordBatch>; N] = std::array::from_fn(|_| None);
        out_batch[root_idx] = Some(root_slice.clone());
        slice_children(&batch, &mut out_batch, &root_slice, root_type)?;
        output.push(out_batch);
    }

    Ok(())
}

/// Slice the children of `parent_type` from `source` that match the given
/// `parent_slice`, placing results into `out`. Recurses for children that
/// have their own child relations (e.g. SpanEvents -> SpanEventAttrs).
///
/// `source` contains the full sorted tables (borrowed, not consumed).
/// `out` is the single output batch being assembled for one range.
fn slice_children<const N: usize>(
    source_batch: &[Option<RecordBatch>; N],
    output_batch: &mut [Option<RecordBatch>; N],
    parent_slice: &RecordBatch,
    parent_type: ArrowPayloadType,
) -> Result<()> {
    let parent_relations = payload_relations(parent_type);

    for relation in parent_relations.relations {
        let key_col = relation.key_col;

        let key_ranges = get_contiguous_id_ranges(parent_slice, key_col)?;
        for &child_type in relation.child_types {
            let child_idx = POSITION_LOOKUP[child_type as usize];

            let Some(child_rb) = &source_batch[child_idx] else {
                continue;
            };

            let child_slice = take_matching_child_rows(child_rb, &key_ranges)?;

            // Recurse before placing into `out` so we can borrow child_slice
            // without conflicting with the mutable borrow of `out`.
            if let Some(ref cs) = child_slice {
                let child_relation_info = payload_relations(child_type);
                if !child_relation_info.relations.is_empty() {
                    slice_children(source_batch, output_batch, cs, child_type)?;
                }
            }

            output_batch[child_idx] = child_slice;
        }
    }

    Ok(())
}

/// Map a `metric_type` column value to the corresponding data points
/// `ArrowPayloadType`.
fn payload_from_metric_type(metric_type: u8) -> Result<ArrowPayloadType> {
    let mt = MetricType::try_from(metric_type).map_err(|e| Error::UnrecognizedMetricType {
        metric_type,
        error: e,
    })?;
    match mt {
        MetricType::Gauge | MetricType::Sum => Ok(ArrowPayloadType::NumberDataPoints),
        MetricType::Histogram => Ok(ArrowPayloadType::HistogramDataPoints),
        MetricType::ExponentialHistogram => Ok(ArrowPayloadType::ExpHistogramDataPoints),
        MetricType::Summary => Ok(ArrowPayloadType::SummaryDataPoints),
        MetricType::Empty => Err(Error::EmptyMetricType),
    }
}

/// Extract the set of ids in use within a column. Returned as a list of inclusive
/// ranges where each range is a disjoint subset of the ids found.
///
/// As a precondiction, OTAP child tables are sorted by `parent_id` then `id`.
/// This means the `id` column is only sorted *within* each parent group and may
/// restart across groups. For example, consider an arbitrary child table with
/// two parents.
///
/// ```text
/// Example child record batch:
///
///   +-----------+----+
///   | parent_id | id |
///   +-----------+----+
///   |         0 |  1 |
///   |         0 |  2 |
///   |         1 |  0 |  <-- id restarts here
///   |         1 |  3 |
///   +-----------+----+
/// ```
///
/// In this case we'll initially produce two id ranges - One for `[1, 2]`, one for
/// `[0, 0]` and one for `[3, 3]` which are overlapping. We need to reduce these
/// to a single range of `[0, 3]`.
///
/// # General Algorithm
///
/// 1. Start by creating windows for chunks of contiguous values.
/// 2. Verify that the chunks are contiguous and non-overlapping, if not, proceed
///    to the next step.
/// 3. Reduce and merge the ranges via [`reduce_ranges`]
///
/// Note: id columns are never dictionary-encoded; this dispatches on plain
/// UInt16/UInt32 only.
fn get_contiguous_id_ranges(rb: &RecordBatch, id_path: &str) -> Result<Vec<RangeInclusive<u32>>> {
    let Some(col) = access_column(id_path, rb.schema_ref(), rb.columns()) else {
        return Ok(vec![]);
    };

    if col.is_empty() {
        return Ok(vec![]);
    }

    match col.data_type() {
        DataType::UInt16 => Ok(get_contiguous_id_ranges_impl::<UInt16Type>(&col)),
        DataType::UInt32 => Ok(get_contiguous_id_ranges_impl::<UInt32Type>(&col)),
        _ => Err(Error::UnsupportedParentIdType {
            actual: col.data_type().clone(),
        }),
    }
}

/// Type-specialized implementation of [`get_contiguous_ranges`]. The caller
/// must have verified that the column's `DataType` matches `T`.
fn get_contiguous_id_ranges_impl<T>(col: &ArrayRef) -> Vec<RangeInclusive<u32>>
where
    T: ArrowPrimitiveType,
    T::Native: Ord + Copy + Into<u32> + std::ops::Add<Output = T::Native> + From<u8>,
{
    let values = col
        .as_any()
        .downcast_ref::<PrimitiveArray<T>>()
        .expect("Primitive array")
        .values();
    let one = T::Native::from(1u8);

    // Produce ranges naively from contiguous runs in buffer order.
    let mut ranges: Vec<RangeInclusive<T::Native>> = values
        .chunk_by(|a, b| *b == *a + one || *b == *a)
        .map(|chunk| chunk[0]..=chunk[chunk.len() - 1])
        .collect();

    // Check if they are already sorted and non-overlapping.
    let needs_fix = ranges
        .windows(2)
        .any(|w| *w[1].start() <= *w[0].end() + one);
    if needs_fix {
        reduce_ranges(&mut ranges, one);
    }

    ranges
        .into_iter()
        .map(|r| (*r.start()).into()..=(*r.end()).into())
        .collect()
}

/// Sort ranges by start then end and merge overlapping or adjacent entries
/// in place.
///
/// Uses a read/write cursor over the sorted vec. The `write` cursor tracks
/// the last merged range. For each `read` range, if it overlaps with or is
/// adjacent to the `write` range (i.e. `read.start <= write.end + 1`), we
/// extend `write.end`. Otherwise we advance `write` and copy `read` into
/// the new position. Finally, truncate to discard the leftover tail.
///
/// # Example
///
/// Given the naive chunks from `get_contiguous_ranges`:
///
/// ```text
///   input:  [1..=2, 0..=3]
///
///   sort:   [0..=3, 1..=2]
///
///   merge:  write = 0..=3
///           read  = 1..=2 -> 1 <= 3 + 1, so extend write
///                            2 < 3, so write stays 0..=3
///
///   result: [0..=3]
/// ```
fn reduce_ranges<N>(ranges: &mut Vec<RangeInclusive<N>>, one: N)
where
    N: Ord + Copy + std::ops::Add<Output = N>,
{
    ranges.sort_unstable_by(|a, b| a.start().cmp(b.start()).then(a.end().cmp(b.end())));

    let mut write_idx = 0;
    for read_idx in 1..ranges.len() {
        if *ranges[read_idx].start() <= *ranges[write_idx].end() + one {
            // Overlapping or adjacent -- extend the current range.
            if ranges[read_idx].end() > ranges[write_idx].end() {
                ranges[write_idx] = *ranges[write_idx].start()..=*ranges[read_idx].end();
            }
        } else {
            write_idx += 1;
            ranges[write_idx] = ranges[read_idx].clone();
        }
    }
    ranges.truncate(write_idx + 1);
}

/// Given a child table and a set of contiguous key ranges from the parent,
/// extract the matching rows. Uses `slice` for a single contiguous range
/// and `take_ranges` for multiple non-contiguous ranges.
fn take_matching_child_rows(
    child_rb: &RecordBatch,
    parent_id_ranges: &[RangeInclusive<u32>],
) -> Result<Option<RecordBatch>> {
    if parent_id_ranges.is_empty() {
        return Ok(None);
    }

    let parent_id_col =
        child_rb
            .column_by_name(PARENT_ID)
            .ok_or_else(|| Error::ColumnNotFound {
                name: PARENT_ID.to_string(),
            })?;

    let mut row_ranges: Vec<Range<usize>> = Vec::with_capacity(parent_id_ranges.len());
    for key_range in parent_id_ranges {
        // TODO: Siince the parent_id column and the key_ranges are both sorted,
        // We could optimize this a bit by reducing the parent_id range that we
        // search in each time by slicing off the range that we already
        // looked through for the previous id ranges.
        let r = find_rows_by_parent_id_range(parent_id_col, key_range)?;
        if !r.is_empty() {
            row_ranges.push(r);
        }
    }

    match row_ranges.len() {
        0 => Ok(None),
        1 => {
            let r = &row_ranges[0];
            Ok(Some(child_rb.slice(r.start, r.end - r.start)))
        }
        _ => take_record_batch_ranges(child_rb, &row_ranges)
            .map(Some)
            .map_err(|e| Error::Batching { source: e }),
    }
}

/// Binary-search the sorted `parent_id` column in `child_rb` for rows where
/// parent_id is in the range [key_min, key_max] (inclusive).
///
/// Returns `(start_row, end_row)` as a half-open range `[start_row, end_row)`.
/// The child table **must** be sorted by `parent_id` ascending.
///
/// Handles both plain (UInt16, UInt32) and dictionary-encoded parent_id columns.
/// For dictionary arrays the rows are still sorted by logical value, so binary
/// search is performed using the logical comparison via `row_partition_point`.
fn find_rows_by_parent_id_range(
    parent_id_col: &ArrayRef,
    key_range: &RangeInclusive<u32>,
) -> Result<Range<usize>> {
    id_column_dispatch! {
        parent_id_col,
        Native[T] => find_rows::<T>(parent_id_col, key_range),
        Dictionary[K, V] => find_rows_dict::<K, V>(parent_id_col, key_range),
        _ => Err(Error::InvalidIdColumnType {data_type: parent_id_col.data_type().clone()}),
    }
}

fn find_rows<T>(col: &ArrayRef, key_range: &RangeInclusive<u32>) -> Result<Range<usize>>
where
    T: ArrowPrimitiveType,
    T::Native: Into<u32>,
{
    // safety: We checked the type of the column before calling this function
    let arr = col
        .as_any()
        .downcast_ref::<PrimitiveArray<T>>()
        .expect("correct primitive type");
    let values = arr.values();
    let start = values.partition_point(|&v| v.into() < *key_range.start());
    let end = values.partition_point(|&v| v.into() <= *key_range.end());
    Ok(start..end)
}

/// Binary-search a dictionary-encoded `parent_id` column for the half-open
/// row range `[start, end)` where the logical parent_id is in
/// `[key_min, key_max]`.
///
/// Rows must be sorted by logical parent_id value (guaranteed by the sort
/// step). The physical dictionary keys are not necessarily sorted themselves,
/// so we binary-search on row indices using the logical comparison
/// `values[keys[i]]`.
fn find_rows_dict<K, V>(col: &ArrayRef, key_range: &RangeInclusive<u32>) -> Result<Range<usize>>
where
    K: ArrowDictionaryKeyType,
    V: ArrowPrimitiveType,
    V::Native: Into<u32>,
{
    let dict = col
        .as_any()
        .downcast_ref::<DictionaryArray<K>>()
        .expect("confirmed DictionaryArray");
    let vals = dict
        .values()
        .as_any()
        .downcast_ref::<PrimitiveArray<V>>()
        .expect("confirmed value type");
    let n = dict.len();

    // Dereference each row's dictionary key to its logical value.
    let logical_val = |i: usize| -> u32 {
        let key_idx = dict.key(i).expect("non-null parent_id");
        vals.value(key_idx).into()
    };

    let start = row_partition_point(n, |i| logical_val(i) < *key_range.start());
    let end = row_partition_point(n, |i| logical_val(i) <= *key_range.end());
    Ok(start..end)
}

/// Binary search over row indices `0..n`, finding the first row where `pred`
/// is false. Equivalent to `slice.partition_point` but without requiring a
/// concrete slice.
fn row_partition_point(n: usize, mut pred: impl FnMut(usize) -> bool) -> usize {
    let mut lo = 0;
    let mut hi = n;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if pred(mid) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use arrow::array::RecordBatch;

    use super::*;
    use crate::otap::transform::concatenate::{ConcatOptions, concatenate};
    use crate::otap::transform::testing::collect_row_ids;
    use crate::otap::transform::util::access_column;
    use crate::otap::transform::util::payload_to_idx;
    use crate::otap::{Logs, Metrics, OtapArrowRecords, Traces, num_items};
    use crate::proto::opentelemetry::arrow::v1::ArrowPayloadType;
    use crate::record_batch;
    use crate::testing::equiv::assert_equivalent;
    use crate::testing::round_trip::otap_to_otlp;
    use crate::{logs, metrics, traces};

    // ---- Logs tests ----
    // TODO test all the referential integrity violation variants

    #[test]
    #[rustfmt::skip]
    fn test_split_logs() {
        test_split_stores(&[logs!(
            (Logs,
                ("id", UInt16, vec![0u16, 1, 2, 3, 4, 5]),
                ("scope.id", UInt16, vec![0u16, 0, 0, 1, 1, 2]),
                ("resource.id", UInt16, vec![0u16, 0, 0, 1, 2, 3])),
            (LogAttrs,
                ("parent_id", UInt16, vec![0u16, 0, 1, 2, 3, 3])),
            (ScopeAttrs,
                ("parent_id", UInt16, vec![0u16, 0, 1, 2, 2, 2])),
            (ResourceAttrs,
                ("parent_id", UInt16, vec![0u16, 0, 1, 2, 3, 3]))
        )]);
    }

    #[test]
    #[rustfmt::skip]
    fn test_split_logs_singleton() {
        let batch = logs!(
            (Logs,
                ("id", UInt16, vec![0u16]),
                ("scope.id", UInt16, vec![0u16]),
                ("resource.id", UInt16, vec![0u16])),
            (LogAttrs,
                ("parent_id", UInt16, vec![0u16])),
            (ScopeAttrs,
                ("parent_id", UInt16, vec![0u16])),
            (ResourceAttrs,
                ("parent_id", UInt16, vec![0u16]))
        ).into_batches();

        let result = split::<{ Logs::COUNT }>(
            &mut [batch], NonZeroU32::new(1).unwrap(),
        ).unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(num_items(&result[0]), 1);
    }

    /// Regression for #3074: `upsert_attributes` appends new keys column-major (every parent's
    /// "a", then every parent's "b", ...). Splitting sorts attrs by `parent_id`; that sort must keep
    /// each parent's rows in input order, or OTLP encoding emits a different key order per record.
    #[test]
    fn test_split_preserves_attr_order_within_parent() {
        use arrow::array::AsArray;
        use arrow::datatypes::UInt16Type;
        use std::collections::BTreeMap;

        const LOGS: u16 = 100;
        const KEYS: [&str; 3] = ["a", "b", "c"];
        let ids: Vec<u16> = (0..LOGS).collect();
        let zeros = vec![0u16; LOGS as usize];
        let parent_ids: Vec<u16> = KEYS.iter().flat_map(|_| 0..LOGS).collect();
        let keys: Vec<&str> = KEYS
            .iter()
            .flat_map(|k| std::iter::repeat_n(*k, LOGS as usize))
            .collect();
        let batch = logs!(
            (
                Logs,
                ("id", UInt16, ids),
                ("scope.id", UInt16, zeros.clone()),
                ("resource.id", UInt16, zeros)
            ),
            (
                LogAttrs,
                ("parent_id", UInt16, parent_ids),
                ("key", Utf8, keys)
            )
        )
        .into_batches();

        let result =
            split::<{ Logs::COUNT }>(&mut [batch], NonZeroU32::new(1000).unwrap()).unwrap();
        assert_eq!(result.len(), 1);
        let attrs = result[0][payload_to_idx(ArrowPayloadType::LogAttrs)]
            .as_ref()
            .expect("log attrs");
        let pids = attrs
            .column_by_name("parent_id")
            .unwrap()
            .as_primitive::<UInt16Type>();
        let keys = attrs.column_by_name("key").unwrap().as_string::<i32>();
        let mut per_parent: BTreeMap<u16, Vec<&str>> = BTreeMap::new();
        for i in 0..attrs.num_rows() {
            per_parent
                .entry(pids.value(i))
                .or_default()
                .push(keys.value(i));
        }
        assert_eq!(per_parent.len(), LOGS as usize);
        for (pid, order) in per_parent {
            assert_eq!(order, KEYS, "attr order scrambled for parent {pid}");
        }
    }

    #[test]
    fn test_split_empty_batches() {
        let mut logs: Vec<[Option<RecordBatch>; Logs::COUNT]> = vec![];
        let result = split::<{ Logs::COUNT }>(&mut logs, NonZeroU32::new(2).unwrap()).unwrap();
        assert_eq!(result.len(), 0);

        let mut metrics: Vec<[Option<RecordBatch>; Metrics::COUNT]> = vec![];
        let result =
            split::<{ Metrics::COUNT }>(&mut metrics, NonZeroU32::new(2).unwrap()).unwrap();
        assert_eq!(result.len(), 0);

        let mut traces: Vec<[Option<RecordBatch>; Traces::COUNT]> = vec![];
        let result = split::<{ Traces::COUNT }>(&mut traces, NonZeroU32::new(2).unwrap()).unwrap();
        assert_eq!(result.len(), 0);
    }

    // ---- Traces tests ----

    #[test]
    #[rustfmt::skip]
    fn test_split_traces() {
        let span_ids        = vec![0u16, 1, 2, 3];
        let scope_ids       = vec![0u16, 0, 1, 1];
        let resource_ids    = vec![0u16, 0, 0, 1];
        let span_attr_pids  = vec![0, 1, 2, 3, 3];
        let event_ids       = vec![0u32, 1, 2, 3];
        let event_pids      = vec![0u16, 1, 2, 3];
        let event_attr_pids = vec![0u32, 1, 2, 3];
        let link_ids        = vec![0u32, 1];
        let link_pids       = vec![1u16, 3];
        let scope_pids      = vec![0u16, 0, 1];
        let resource_pids   = vec![0u16, 0, 1, 1];

        // Plain parent_ids
        test_split_stores(&[traces!(
            (Spans,
                ("id", UInt16, span_ids.clone()),
                ("scope.id", UInt16, scope_ids.clone()),
                ("resource.id", UInt16, resource_ids.clone())),
            (SpanAttrs,
                ("parent_id", UInt16, span_attr_pids.clone())),
            (SpanEvents,
                ("id", UInt32, event_ids.clone()),
                ("parent_id", UInt16, event_pids.clone())),
            (SpanEventAttrs,
                ("parent_id", UInt32, event_attr_pids.clone())),
            (SpanLinks,
                ("id", UInt32, link_ids.clone()),
                ("parent_id", UInt16, link_pids.clone())),
            (ScopeAttrs,
                ("parent_id", UInt16, scope_pids.clone())),
            (ResourceAttrs,
                ("parent_id", UInt16, resource_pids.clone()))
        )]);

        // Dict<UInt8, UInt32> parent_ids for u32 columns
        test_split_stores(&[traces!(
            (Spans,
                ("id", UInt16, span_ids.clone()),
                ("scope.id", UInt16, scope_ids.clone()),
                ("resource.id", UInt16, resource_ids.clone())),
            (SpanAttrs,
                ("parent_id", UInt16, span_attr_pids.clone())),
            (SpanEvents,
                ("id", UInt32, event_ids.clone()),
                ("parent_id", UInt16, event_pids.clone())),
            (SpanEventAttrs,
                ("parent_id", (UInt8, UInt32), (vec![3u8, 2, 1, 0], event_attr_pids.clone()))),
            (SpanLinks,
                ("id", UInt32, link_ids.clone()),
                ("parent_id", UInt16, link_pids.clone())),
            (ScopeAttrs,
                ("parent_id", UInt16, scope_pids.clone())),
            (ResourceAttrs,
                ("parent_id", UInt16, resource_pids.clone()))
        )]);

        // Dict<UInt16, UInt32> parent_ids for u32 columns
        test_split_stores(&[traces!(
            (Spans,
                ("id", UInt16, span_ids.clone()),
                ("scope.id", UInt16, scope_ids.clone()),
                ("resource.id", UInt16, resource_ids.clone())),
            (SpanAttrs,
                ("parent_id", UInt16, span_attr_pids.clone())),
            (SpanEvents,
                ("id", UInt32, event_ids.clone()),
                ("parent_id", UInt16, event_pids.clone())),
            (SpanEventAttrs,
                ("parent_id", (UInt16, UInt32), (vec![3u16, 2, 1, 0], event_attr_pids.clone()))),
            (SpanLinks,
                ("id", UInt32, link_ids.clone()),
                ("parent_id", UInt16, link_pids.clone())),
            (ScopeAttrs,
                ("parent_id", UInt16, scope_pids.clone())),
            (ResourceAttrs,
                ("parent_id", UInt16, resource_pids.clone()))
        )]);
    }

    #[test]
    #[rustfmt::skip]
    fn test_split_traces_singleton() {
        let batch = traces!(
            (Spans,
                ("id", UInt16, vec![0u16])),
            (SpanAttrs,
                ("parent_id", UInt16, vec![0u16])),
            (SpanEvents,
                ("id", UInt32, vec![0u32, 1]),
                ("parent_id", UInt16, vec![0u16, 0])),
            (SpanEventAttrs,
                ("parent_id", UInt32, vec![0u32, 1]))
        ).into_batches();

        let result = split::<{ Traces::COUNT }>(
            &mut [batch], NonZeroU32::new(1).unwrap(),
        ).unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(num_items(&result[0]), 1);
    }

    #[test]
    #[rustfmt::skip]
    fn test_split_overlapping_parent_ranges() {
        // Tests the scenario where some different child ids are associated to the same
        // parent.
        test_split_stores(&[traces!(
            (Spans,
                ("id", UInt16, vec![0u16, 1, 2, 3])),
            (SpanEvents,
                ("id", UInt32, vec![0u32, 1, 2, 3, 4, 5, 7, 6]),
                ("parent_id", UInt16, vec![1u16, 1, 0, 0, 0, 1, 1, 3])),
            (SpanEventAttrs,
                ("parent_id", UInt32, vec![0u32, 1, 0, 1, 1, 0, 3, 2]))
        )]);
    }

    // ---- Metrics tests ----

    #[test]
    #[rustfmt::skip]
    fn test_split_metrics_number_dp() {
        let metric_ids       = vec![0u16, 1, 2, 3];
        let scope_ids        = vec![0u16, 0, 1, 1];
        let resource_ids     = vec![0u16, 0, 0, 1];
        let metric_attr_pids = vec![0u16, 1, 2, 3];
        let scope_pids       = vec![0u16, 0, 1];
        let resource_pids    = vec![0u16, 0, 1, 1];
        let dp_ids           = vec![0u32, 1, 2, 3, 4, 5, 6, 7];
        let dp_pids          = vec![0u16, 0, 1, 1, 1, 2, 3, 3];
        let dp_attr_pids     = vec![0u32, 1, 2, 3, 4, 5, 6, 7];
        let ex_ids           = vec![0u32, 1, 2, 3];
        let ex_pids          = vec![0u32, 2, 4, 7];
        let ex_attr_pids     = vec![0u32, 1, 2, 3];

        let gauge_types = vec![MetricType::Gauge as u8; 4];

        // Plain parent_ids
        test_split_stores(&[metrics!(
            (UnivariateMetrics,
                ("id", UInt16, metric_ids.clone()),
                ("metric_type", UInt8, gauge_types.clone()),
                ("scope.id", UInt16, scope_ids.clone()),
                ("resource.id", UInt16, resource_ids.clone())),
            (MetricAttrs,
                ("parent_id", UInt16, metric_attr_pids.clone())),
            (ScopeAttrs,
                ("parent_id", UInt16, scope_pids.clone())),
            (ResourceAttrs,
                ("parent_id", UInt16, resource_pids.clone())),
            (NumberDataPoints,
                ("id", UInt32, dp_ids.clone()),
                ("parent_id", UInt16, dp_pids.clone())),
            (NumberDpAttrs,
                ("parent_id", UInt32, dp_attr_pids.clone())),
            (NumberDpExemplars,
                ("id", UInt32, ex_ids.clone()),
                ("parent_id", UInt32, ex_pids.clone())),
            (NumberDpExemplarAttrs,
                ("parent_id", UInt32, ex_attr_pids.clone()))
        )]);

        // Dict<UInt8, UInt32> parent_ids for u32 columns
        test_split_stores(&[metrics!(
            (UnivariateMetrics,
                ("id", UInt16, metric_ids.clone()),
                ("metric_type", UInt8, gauge_types.clone()),
                ("scope.id", UInt16, scope_ids.clone()),
                ("resource.id", UInt16, resource_ids.clone())),
            (MetricAttrs,
                ("parent_id", UInt16, metric_attr_pids.clone())),
            (ScopeAttrs,
                ("parent_id", UInt16, scope_pids.clone())),
            (ResourceAttrs,
                ("parent_id", UInt16, resource_pids.clone())),
            (NumberDataPoints,
                ("id", UInt32, dp_ids.clone()),
                ("parent_id", UInt16, dp_pids.clone())),
            (NumberDpAttrs,
                ("parent_id", (UInt8, UInt32), (vec![0u8, 1, 2, 3, 4, 5, 6, 7], dp_attr_pids.clone()))),
            (NumberDpExemplars,
                ("id", UInt32, ex_ids.clone()),
                ("parent_id", (UInt8, UInt32), (vec![0u8, 1, 2, 3], ex_pids.clone()))),
            (NumberDpExemplarAttrs,
                ("parent_id", (UInt8, UInt32), (vec![0u8, 1, 2, 3], ex_attr_pids.clone())))
        )]);

        // Dict<UInt16, UInt32> parent_ids for u32 columns
        test_split_stores(&[metrics!(
            (UnivariateMetrics,
                ("id", UInt16, metric_ids.clone()),
                ("metric_type", UInt8, gauge_types.clone()),
                ("scope.id", UInt16, scope_ids.clone()),
                ("resource.id", UInt16, resource_ids.clone())),
            (MetricAttrs,
                ("parent_id", UInt16, metric_attr_pids.clone())),
            (ScopeAttrs,
                ("parent_id", UInt16, scope_pids.clone())),
            (ResourceAttrs,
                ("parent_id", UInt16, resource_pids.clone())),
            (NumberDataPoints,
                ("id", UInt32, dp_ids.clone()),
                ("parent_id", UInt16, dp_pids.clone())),
            (NumberDpAttrs,
                ("parent_id", (UInt16, UInt32), (vec![0u16, 1, 2, 3, 4, 5, 6, 7], dp_attr_pids.clone()))),
            (NumberDpExemplars,
                ("id", UInt32, ex_ids.clone()),
                ("parent_id", (UInt16, UInt32), (vec![0u16, 1, 2, 3], ex_pids.clone()))),
            (NumberDpExemplarAttrs,
                ("parent_id", (UInt16, UInt32), (vec![0u16, 1, 2, 3], ex_attr_pids.clone())))
        )]);
    }

    #[test]
    #[rustfmt::skip]
    fn test_split_metrics_histogram_dp() {
        test_split_stores(&[metrics!(
            (UnivariateMetrics,
                ("id", UInt16, vec![0u16, 1, 2, 3]),
                ("metric_type", UInt8, vec![MetricType::Histogram as u8; 4]),
                ("scope.id", UInt16, vec![0u16, 0, 1, 1]),
                ("resource.id", UInt16, vec![0u16, 0, 0, 1])),
            (MetricAttrs,
                ("parent_id", UInt16, vec![0u16, 1, 2, 3])),
            (ScopeAttrs,
                ("parent_id", UInt16, vec![0u16, 0, 1])),
            (ResourceAttrs,
                ("parent_id", UInt16, vec![0u16, 0, 1, 1])),
            (HistogramDataPoints,
                ("id", UInt32, vec![0u32, 1, 2, 3, 4, 5, 6, 7]),
                ("parent_id", UInt16, vec![0u16, 0, 1, 1, 1, 2, 3, 3])),
            (HistogramDpAttrs,
                ("parent_id", UInt32, vec![0u32, 1, 2, 3, 4, 5, 6, 7])),
            (HistogramDpExemplars,
                ("id", UInt32, vec![0u32, 1, 2, 3]),
                ("parent_id", UInt32, vec![0u32, 2, 4, 7])),
            (HistogramDpExemplarAttrs,
                ("parent_id", UInt32, vec![0u32, 1, 2, 3]))
        )]);
    }

    #[test]
    #[rustfmt::skip]
    fn test_split_metrics_exp_histogram_dp() {
        test_split_stores(&[metrics!(
            (UnivariateMetrics,
                ("id", UInt16, vec![0u16, 1, 2, 3]),
                ("metric_type", UInt8, vec![MetricType::ExponentialHistogram as u8; 4]),
                ("scope.id", UInt16, vec![0u16, 0, 1, 1]),
                ("resource.id", UInt16, vec![0u16, 0, 0, 1])),
            (MetricAttrs,
                ("parent_id", UInt16, vec![0u16, 1, 2, 3])),
            (ScopeAttrs,
                ("parent_id", UInt16, vec![0u16, 0, 1])),
            (ResourceAttrs,
                ("parent_id", UInt16, vec![0u16, 0, 1, 1])),
            (ExpHistogramDataPoints,
                ("id", UInt32, vec![0u32, 1, 2, 3, 4, 5, 6, 7]),
                ("parent_id", UInt16, vec![0u16, 0, 1, 1, 1, 2, 3, 3])),
            (ExpHistogramDpAttrs,
                ("parent_id", UInt32, vec![0u32, 1, 2, 3, 4, 5, 6, 7])),
            (ExpHistogramDpExemplars,
                ("id", UInt32, vec![0u32, 1, 2, 3]),
                ("parent_id", UInt32, vec![0u32, 2, 4, 7])),
            (ExpHistogramDpExemplarAttrs,
                ("parent_id", UInt32, vec![0u32, 1, 2, 3]))
        )]);
    }

    #[test]
    #[rustfmt::skip]
    fn test_split_metrics_summary_dp() {
        test_split_stores(&[metrics!(
            (UnivariateMetrics,
                ("id", UInt16, vec![0u16, 1, 2, 3]),
                ("metric_type", UInt8, vec![MetricType::Summary as u8; 4]),
                ("scope.id", UInt16, vec![0u16, 0, 1, 1]),
                ("resource.id", UInt16, vec![0u16, 0, 0, 1])),
            (MetricAttrs,
                ("parent_id", UInt16, vec![0u16, 1, 2, 3])),
            (ScopeAttrs,
                ("parent_id", UInt16, vec![0u16, 0, 1])),
            (ResourceAttrs,
                ("parent_id", UInt16, vec![0u16, 0, 1, 1])),
            (SummaryDataPoints,
                ("id", UInt32, vec![0u32, 1, 2, 3, 4, 5, 6, 7]),
                ("parent_id", UInt16, vec![0u16, 0, 1, 1, 1, 2, 3, 3])),
            (SummaryDpAttrs,
                ("parent_id", UInt32, vec![0u32, 1, 2, 3, 4, 5, 6, 7]))
        )]);
    }

    #[test]
    #[rustfmt::skip]
    fn test_split_metrics_oversized_singleton() {
        // A single metric with 6 data points at max_items=5.
        // Reproduces the batching_tests::test_comprehensive_batch_metrics
        // "over_limit_5" case. The metric cannot be split further so it
        // must be emitted as a singleton batch that exceeds the limit.
        let batch = metrics!(
            (UnivariateMetrics,
                ("id", UInt16, vec![0u16]),
                ("metric_type", UInt8, vec![MetricType::Gauge as u8])),
            (NumberDataPoints,
                ("id", UInt32, vec![0u32, 1, 2, 3, 4, 5]),
                ("parent_id", UInt16, vec![0u16, 0, 0, 0, 0, 0]))
        ).into_batches();

        let result = split::<{ Metrics::COUNT }>(
            &mut [batch],
            NonZeroU32::new(5).unwrap(),
        )
        .unwrap();

        // The oversized metric is emitted as a single batch.
        assert_eq!(result.len(), 1);
        assert_eq!(num_items(&result[0]), 6);
    }

    #[test]
    #[rustfmt::skip]
    fn test_split_metrics_mixed_types() {
        // One metric of each type in the same batch:
        //   metric 0 -> Gauge        (2 dp)
        //   metric 1 -> Histogram    (2 dp)
        //   metric 2 -> ExpHistogram (2 dp)
        //   metric 3 -> Summary      (2 dp)
        test_split_stores(&[metrics!(
            (UnivariateMetrics,
                ("id", UInt16, vec![0u16, 1, 2, 3]),
                ("metric_type", UInt8, vec![
                    MetricType::Gauge as u8,
                    MetricType::Histogram as u8,
                    MetricType::ExponentialHistogram as u8,
                    MetricType::Summary as u8,
                ]),
                ("scope.id", UInt16, vec![0u16, 0, 1, 1]),
                ("resource.id", UInt16, vec![0u16, 0, 0, 1])),
            (MetricAttrs,
                ("parent_id", UInt16, vec![0u16, 1, 2, 3])),
            (ScopeAttrs,
                ("parent_id", UInt16, vec![0u16, 0, 1])),
            (ResourceAttrs,
                ("parent_id", UInt16, vec![0u16, 0, 1, 1])),
            (NumberDataPoints,
                ("id", UInt32, vec![0u32, 1]),
                ("parent_id", UInt16, vec![0u16, 0])),
            (HistogramDataPoints,
                ("id", UInt32, vec![0u32, 1]),
                ("parent_id", UInt16, vec![1u16, 1])),
            (ExpHistogramDataPoints,
                ("id", UInt32, vec![0u32, 1]),
                ("parent_id", UInt16, vec![2u16, 2])),
            (SummaryDataPoints,
                ("id", UInt32, vec![0u32, 1]),
                ("parent_id", UInt16, vec![3u16, 3]))
        )]);
    }

    #[test]
    #[rustfmt::skip]
    fn test_split_logs_multi_batch() {
        let batch1 = logs!(
            (Logs,
                ("id", UInt16, vec![0u16, 1, 2]),
                ("scope.id", UInt16, vec![0u16, 0, 1]),
                ("resource.id", UInt16, vec![0u16, 0, 1])),
            (LogAttrs,
                ("parent_id", UInt16, vec![0u16, 1, 2])),
            (ScopeAttrs,
                ("parent_id", UInt16, vec![0u16, 1])),
            (ResourceAttrs,
                ("parent_id", UInt16, vec![0u16, 1]))
        );
        let batch2 = logs!(
            (Logs,
                ("id", UInt16, vec![0u16, 1, 2, 3]),
                ("scope.id", UInt16, vec![0u16, 0, 1, 1]),
                ("resource.id", UInt16, vec![0u16, 0, 0, 1])),
            (LogAttrs,
                ("parent_id", UInt16, vec![0u16, 1, 2, 3])),
            (ScopeAttrs,
                ("parent_id", UInt16, vec![0u16, 1])),
            (ResourceAttrs,
                ("parent_id", UInt16, vec![0u16, 0, 1]))
        );
        test_split_stores(&[batch1, batch2]);
    }

    #[test]
    #[rustfmt::skip]
    fn test_split_traces_multi_batch() {
        let batch1 = traces!(
            (Spans,
                ("id", UInt16, vec![0u16, 1]),
                ("scope.id", UInt16, vec![0u16, 0]),
                ("resource.id", UInt16, vec![0u16, 0])),
            (SpanAttrs,
                ("parent_id", UInt16, vec![0u16, 1])),
            (SpanEvents,
                ("id", UInt32, vec![0u32, 1]),
                ("parent_id", UInt16, vec![0u16, 1])),
            (SpanEventAttrs,
                ("parent_id", UInt32, vec![0u32, 1]))
        );
        let batch2 = traces!(
            (Spans,
                ("id", UInt16, vec![0u16, 1, 2]),
                ("scope.id", UInt16, vec![0u16, 1, 1]),
                ("resource.id", UInt16, vec![0u16, 0, 1])),
            (SpanAttrs,
                ("parent_id", UInt16, vec![0u16, 1, 2])),
            (SpanEvents,
                ("id", UInt32, vec![0u32, 1, 2]),
                ("parent_id", UInt16, vec![0u16, 1, 2])),
            (SpanEventAttrs,
                ("parent_id", UInt32, vec![0u32, 1, 2])),
            (SpanLinks,
                ("id", UInt32, vec![0u32, 1]),
                ("parent_id", UInt16, vec![1u16, 2]))
        );
        test_split_stores(&[batch1, batch2]);
    }

    #[test]
    #[rustfmt::skip]
    fn test_split_metrics_multi_batch() {
        let batch1 = metrics!(
            (UnivariateMetrics,
                ("id", UInt16, vec![0u16, 1]),
                ("metric_type", UInt8, vec![MetricType::Gauge as u8; 2]),
                ("scope.id", UInt16, vec![0u16, 0]),
                ("resource.id", UInt16, vec![0u16, 0])),
            (MetricAttrs,
                ("parent_id", UInt16, vec![0u16, 1])),
            (ScopeAttrs,
                ("parent_id", UInt16, vec![0u16])),
            (ResourceAttrs,
                ("parent_id", UInt16, vec![0u16])),
            (NumberDataPoints,
                ("id", UInt32, vec![0u32, 1, 2, 3]),
                ("parent_id", UInt16, vec![0u16, 0, 1, 1]))
        );
        let batch2 = metrics!(
            (UnivariateMetrics,
                ("id", UInt16, vec![0u16, 1]),
                ("metric_type", UInt8, vec![MetricType::Gauge as u8; 2]),
                ("scope.id", UInt16, vec![0u16, 1]),
                ("resource.id", UInt16, vec![0u16, 1])),
            (MetricAttrs,
                ("parent_id", UInt16, vec![0u16, 1])),
            (ScopeAttrs,
                ("parent_id", UInt16, vec![0u16, 1])),
            (ResourceAttrs,
                ("parent_id", UInt16, vec![0u16, 1])),
            (NumberDataPoints,
                ("id", UInt32, vec![0u32, 1, 2]),
                ("parent_id", UInt16, vec![0u16, 0, 1]))
        );
        test_split_stores(&[batch1, batch2]);
    }

    fn test_split<const N: usize>(
        to_otap: &dyn Fn(&[Option<RecordBatch>; N]) -> OtapArrowRecords,
        batches: &[[Option<RecordBatch>; N]],
    ) {
        let root_type = root_type_for::<N>();
        let root_idx = POSITION_LOOKUP[root_type as usize];

        // Reindex + concatenate input into a single OTLP message for equivalence.
        let input_otlp = {
            let mut input_clone = batches.to_vec();
            let input_combined =
                concatenate::<N>(&mut input_clone, ConcatOptions::reindex()).unwrap();
            otap_to_otlp(&to_otap(&input_combined))
        };

        // Extract expected root IDs and total item count from the inputs.
        let mut expected_ids: HashSet<u32> = HashSet::new();
        for batch in batches {
            if let Some(rb) = &batch[root_idx] {
                expected_ids.extend(root_ids(rb));
            }
        }
        let expected_items: usize = batches.iter().map(|b| num_items(b)).sum();

        for i in get_split_sizes(expected_items) {
            let mut result =
                split::<N>(&mut batches.to_vec(), NonZeroU32::new(i as u32).unwrap()).unwrap();

            // Collect root ids across all output batches.
            let mut split_ids: HashSet<u32> = HashSet::new();
            for batch in &result {
                let rb = batch[root_idx].as_ref().expect("root batch present");
                split_ids.extend(root_ids(rb));
            }
            assert_eq!(split_ids, expected_ids);

            // Total item count must be preserved.
            let result_items: usize = result.iter().map(|b| num_items(b)).sum();
            assert_eq!(result_items, expected_items);

            // For metrics, verify data point row counts are preserved per type.
            if N == Metrics::COUNT {
                for dp_type in [
                    ArrowPayloadType::NumberDataPoints,
                    ArrowPayloadType::SummaryDataPoints,
                    ArrowPayloadType::HistogramDataPoints,
                    ArrowPayloadType::ExpHistogramDataPoints,
                ] {
                    let idx = POSITION_LOOKUP[dp_type as usize];
                    let input_rows: usize = batches
                        .iter()
                        .map(|b| b[idx].as_ref().map_or(0, |rb| rb.num_rows()))
                        .sum();
                    let output_rows: usize = result
                        .iter()
                        .map(|b| b[idx].as_ref().map_or(0, |rb| rb.num_rows()))
                        .sum();
                    assert_eq!(
                        input_rows, output_rows,
                        "data point row count mismatch for {:?}",
                        dp_type
                    );
                }
            }

            // Every output batch must respect the max_items limit, except
            // for oversized singleton metrics (a single metric whose data
            // points exceed the limit -- these have exactly 1 root row).
            for batch in &result {
                let item_count = num_items(batch);
                if item_count > i {
                    assert_eq!(
                        N,
                        Metrics::COUNT,
                        "non-metric batch exceeded max_items: {item_count} > {i}"
                    );
                    let root_rows = batch[root_idx].as_ref().unwrap().num_rows();
                    assert_eq!(
                        root_rows, 1,
                        "oversized metric batch must be a singleton, got {root_rows} metrics"
                    );
                }
            }

            // Referential integrity for every output batch.
            for batch in &result {
                assert_referential_integrity::<N>(batch, root_type);
            }

            // Reindex + concatenate output and assert OTLP equivalence.
            {
                let output_combined =
                    concatenate::<N>(&mut result, ConcatOptions::reindex()).unwrap();
                let output_otlp = otap_to_otlp(&to_otap(&output_combined));
                assert_equivalent(std::slice::from_ref(&input_otlp), &[output_otlp]);
            }
        }
    }

    /// Generic test helper for split: converts a slice of stores into raw batch
    /// arrays and delegates to [`test_split`].
    fn test_split_stores<S, const N: usize>(stores: &[S])
    where
        S: OtapBatchStore<BatchArray = [Option<RecordBatch>; N]> + Into<OtapArrowRecords> + Clone,
    {
        let batches: Vec<[Option<RecordBatch>; N]> =
            stores.iter().cloned().map(|s| s.into_batches()).collect();
        let to_otap = |b: &[Option<RecordBatch>; N]| -> OtapArrowRecords {
            let mut store = S::new();
            store.batches_mut().clone_from_slice(b);
            store.into()
        };
        test_split::<N>(&to_otap, &batches);
    }

    /// Derive the root `ArrowPayloadType` from the const generic batch size.
    fn root_type_for<const N: usize>() -> ArrowPayloadType {
        match N {
            Logs::COUNT => ArrowPayloadType::Logs,
            Metrics::COUNT => ArrowPayloadType::UnivariateMetrics,
            Traces::COUNT => ArrowPayloadType::Spans,
            _ => unreachable!("unsupported batch size {N}"),
        }
    }

    /// Compute a representative set of split sizes to exercise for a given
    /// root id list. Covers small counts exhaustively and samples boundary
    /// values for larger ones.
    fn get_split_sizes(total_items: usize) -> Vec<usize> {
        if total_items == 0 {
            return vec![1];
        }

        if total_items == 1 {
            return vec![1, 2];
        }

        if total_items < 10 {
            return (1..=total_items + 1).collect();
        }

        let sqrt = total_items.isqrt();
        let half = total_items / 2;
        let mut split_sizes: Vec<usize> = Vec::with_capacity(sqrt + 1 + 6);
        split_sizes.extend(1..=sqrt);
        split_sizes.push(half - 1);
        split_sizes.push(half);
        split_sizes.push(half + 1);
        split_sizes.push(total_items - 1);
        split_sizes.push(total_items);
        split_sizes.push(total_items + 1);
        split_sizes
    }

    /// Collect the per-row values from the "id" column of a RecordBatch.
    fn root_ids(rb: &RecordBatch) -> Vec<u32> {
        let col = access_column("id", rb.schema_ref(), rb.columns()).expect("missing id column");
        collect_row_ids(col.as_ref())
    }

    /// Assert that every child parent_id in the batch is present in the parent's
    /// key column.  Works for both flat (id) and nested (resource.id, scope.id).
    fn assert_referential_integrity<const N: usize>(
        batch: &[Option<RecordBatch>; N],
        parent_type: ArrowPayloadType,
    ) {
        use crate::otap::transform::util::payload_relations;

        let parent_idx = payload_to_idx(parent_type);
        let parent_rb = batch[parent_idx].as_ref().unwrap();

        for relation in payload_relations(parent_type).relations {
            let Some(parent_col) = access_column(
                relation.key_col,
                parent_rb.schema_ref(),
                parent_rb.columns(),
            ) else {
                continue;
            };

            let parent_id_set: HashSet<u32> =
                collect_row_ids(parent_col.as_ref()).into_iter().collect();

            for &child_type in relation.child_types {
                let child_idx = payload_to_idx(child_type);
                let Some(child_rb) = &batch[child_idx] else {
                    continue;
                };
                let Some(child_col) = child_rb.column_by_name("parent_id") else {
                    continue;
                };
                for pid in collect_row_ids(child_col.as_ref()) {
                    assert!(
                        parent_id_set.contains(&pid),
                        "Child {:?} has parent_id {} not present in parent {:?} key column '{}'",
                        child_type,
                        pid,
                        parent_type,
                        relation.key_col,
                    );
                }

                // Recurse for deeper relations (e.g. SpanEvents -> SpanEventAttrs)
                let child_relations = payload_relations(child_type);
                if !child_relations.relations.is_empty() {
                    assert_referential_integrity(batch, child_type);
                }
            }
        }
    }

    #[test]
    fn test_get_contiguous_id_ranges_with_restart() {
        let rb = record_batch!(
            ("parent_id", UInt16, vec![0u16, 0, 1, 1]),
            ("id", UInt16, vec![1u16, 2, 0, 3])
        )
        .unwrap();

        let ranges = get_contiguous_id_ranges(&rb, "id").unwrap();
        assert_eq!(ranges, vec![0..=3]);
    }
}
