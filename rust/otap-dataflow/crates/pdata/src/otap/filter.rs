// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use arrow::array::{
    Array, ArrayAccessor, ArrayRef, AsArray, BooleanArray, BooleanBuilder, DictionaryArray,
    Float64Array, Int64Array, PrimitiveArray, RecordBatch, StringArray, StringArrayType,
    StructArray, UInt16Array, UInt32Array, downcast_dictionary_array,
};
use arrow::compute::filter_record_batch;
use arrow::datatypes::{
    ArrowDictionaryKeyType, ArrowPrimitiveType, DataType, UInt8Type, UInt16Type, UInt32Type,
};
use regex::Regex;
use roaring::RoaringBitmap;

use crate::arrays::{MaybeDictArrayAccessor, get_required_array};
use crate::otap::OtapArrowRecords;
use crate::otap::error::{Error, Result};
use crate::otap::raw_batch_store::POSITION_LOOKUP;
use crate::otap::{Logs, Metrics, ParentPayloadType, Traces, parent_payload_type};
use crate::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use crate::schema::consts;
use arrow::buffer::{BooleanBuffer, NullBuffer};
use std::collections::HashMap;
use std::sync::Arc;
pub mod logs;
pub mod metrics;
pub mod traces;
// threshold numbers to determine which method to use for building id filter
// ToDo: determine optimimal numbers
const ID_COLUMN_LENGTH_MIN_THRESHOLD: usize = 2000;
const IDS_PERCENTAGE_MAX_THRESHOLD: f64 = 0.05;
const ID_SET_MAX_LENGTH_THRESHOLD: usize = 20;

/// Number of u64 words per page. Each page covers 65,536 IDs (one full u16 range).
const ID_BITMAP_PAGE_WORDS: usize = 1024;

/// Number of [`clear`](IdBitmap::clear) cycles a page can remain unused before being evicted
/// (deallocated). A threshold of 16 means a page that hasn't been touched in 16 consecutive
/// `clear()` calls will be freed, preventing unbounded memory growth from adversarial inputs
/// while avoiding thrashing for pages that are used intermittently.
const ID_BITMAP_PAGE_EVICTION_THRESHOLD: u64 = 16;

/// A single page of the [`IdBitmap`], covering 65,536 IDs (8 KiB of bitmap data).
///
/// Each page tracks the generation in which it was last written, enabling the bitmap to evict
/// pages that haven't been touched in several cycles.
struct IdBitmapPage {
    words: [u64; ID_BITMAP_PAGE_WORDS],
    last_used_generation: u64,
}

impl IdBitmapPage {
    /// Creates a new zeroed page stamped with the given generation.
    fn new(generation: u64) -> Self {
        Self {
            words: [0u64; ID_BITMAP_PAGE_WORDS],
            last_used_generation: generation,
        }
    }
}

/// A paged bitmap for fast membership testing of ID values.
///
/// The underlying bitmap data is heap allocated, and the intention of this type is that it
/// can be reused between batches by calling the `clear` method. This method is also called
/// automatically by the `populate` method, allowing the bitmap to be rewritten from some
/// input ID column.
///
/// The ID space is partitioned into pages of 65,536 IDs each (8 KiB per page). For the common
/// case of dense IDs starting near 0 (typical of OTAP batches), there few pages are allocated.
///
/// The motivation for the paged bitmap is to protect against adversarial situations where we
/// receive batches containing few, sparse IDs.
///
/// ## Page lifecycle
///
/// Each page tracks the generation (batch cycle) in which it was last written. On
/// [`clear`](IdBitmap::clear), the generation counter is incremented and pages are evaluated:
///
/// - Pages used within the last `ID_BITMAP_PAGE_EVICTION_THRESHOLD` generations are zeroed and retained.
/// - Pages that haven't been used in more than `ID_BITMAP_PAGE_EVICTION_THRESHOLD` generations are
///   deallocated, preventing unbounded memory growth from adversarial or unusual input patterns.
///
/// This means pages that are used regularly (even intermittently) stay allocated, while pages
/// from one-off anomalous batches are eventually freed.
pub struct IdBitmap {
    pages: Vec<Option<Box<IdBitmapPage>>>,
    generation: u64,
}

impl IdBitmap {
    /// Creates a new empty `IdBitmap`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pages: Vec::new(),
            generation: 0,
        }
    }

    /// Clears all bits in the bitmap, evicting stale pages.
    pub fn clear(&mut self) {
        self.generation += 1;
        for page_slot in &mut self.pages {
            if let Some(page) = page_slot {
                if self.generation - page.last_used_generation > ID_BITMAP_PAGE_EVICTION_THRESHOLD {
                    *page_slot = None;
                } else {
                    page.words.fill(0);
                }
            }
        }
        // Trim trailing None slots to avoid unbounded growth of the outer vec
        while self.pages.last().is_some_and(|p| p.is_none()) {
            let _ = self.pages.pop();
        }
    }

    /// Returns the page index and bit position within the page for the given ID.
    #[inline]
    const fn page_and_bit(id: u32) -> (usize, usize) {
        let page_idx = (id >> 16) as usize;
        let bit_idx = (id & 0xFFFF) as usize;
        (page_idx, bit_idx)
    }

    /// Ensures the page for the given page index exists, allocating it if necessary,
    /// and stamps it with the current generation.
    #[inline]
    fn ensure_page(&mut self, page_idx: usize) -> &mut IdBitmapPage {
        if page_idx >= self.pages.len() {
            self.pages.resize_with(page_idx + 1, || None);
        }
        let generation = self.generation;
        let page =
            self.pages[page_idx].get_or_insert_with(|| Box::new(IdBitmapPage::new(generation)));
        page.last_used_generation = generation;
        page
    }

    /// Inserts an ID into the bitmap.
    #[inline]
    pub fn insert(&mut self, id: u32) {
        let (page_idx, bit_idx) = Self::page_and_bit(id);
        let page = self.ensure_page(page_idx);
        page.words[bit_idx / 64] |= 1 << (bit_idx % 64);
    }

    /// Returns `true` if the bitmap contains the given ID.
    #[inline]
    #[must_use]
    pub fn contains(&self, id: u32) -> bool {
        let (page_idx, bit_idx) = Self::page_and_bit(id);
        match self.pages.get(page_idx) {
            Some(Some(page)) => page.words[bit_idx / 64] & (1 << (bit_idx % 64)) != 0,
            _ => false,
        }
    }

    /// Returns the number of IDs stored in the bitmap (popcount).
    #[must_use]
    pub fn len(&self) -> u64 {
        self.pages
            .iter()
            .filter_map(|p| p.as_ref())
            .flat_map(|p| p.words.iter())
            .map(|w| w.count_ones() as u64)
            .sum()
    }

    /// Returns `true` if the bitmap contains no IDs.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pages
            .iter()
            .filter_map(|p| p.as_ref())
            .all(|p| p.words.iter().all(|&w| w == 0))
    }

    /// Clears the bitmap and repopulates it from the given iterator.
    ///
    /// This reuses existing page allocations when possible. New pages are allocated as needed,
    /// and stale pages are evicted per the generation-based eviction policy.
    pub fn populate(&mut self, iter: impl Iterator<Item = u32>) {
        self.clear();
        for id in iter {
            self.insert(id);
        }
    }

    /// Try to populate this bitmap from an ID/parent ID column from an OTAP batch.
    ///
    /// This expects that the type of the ID column is one of the known types used for id column
    /// or parent_id columns in the OTAP spec, which includes arrays of type `u16`, `u32`, and
    /// `Dict<u8/u16, u32>`. If the passed `id_column` argument is not one of these types, this
    /// method will return an error.
    ///
    /// This method has the same behaviour as `[Self::populate]` with respect to clearing the
    /// bitmap / reusing existing allocations.
    pub fn try_populate_from_id_column(&mut self, id_column: &ArrayRef) -> Result<()> {
        match id_column.data_type() {
            DataType::UInt16 => {
                let id_column = id_column.as_primitive::<UInt16Type>();
                if id_column.nulls().is_some() {
                    self.populate(id_column.iter().flatten().map(|i| i as u32));
                } else {
                    self.populate(id_column.values().iter().map(|i| *i as u32));
                }
            }
            DataType::UInt32 => {
                let id_column = id_column.as_primitive::<UInt32Type>();
                if id_column.nulls().is_some() {
                    self.populate(id_column.iter().flatten());
                } else {
                    self.populate(id_column.values().iter().copied());
                }
            }
            DataType::Dictionary(k, _) => match k.as_ref() {
                DataType::UInt8 => {
                    let dict_arr = id_column.as_dictionary::<UInt8Type>();
                    if let Some(typed_dict) = dict_arr.downcast_dict::<UInt32Array>() {
                        self.populate(typed_dict.into_iter().flatten());
                    } else {
                        return Err(Error::UnsupportedDictionaryValueType {
                            expect_oneof: vec![DataType::UInt32],
                            actual: dict_arr.value_type(),
                        });
                    }
                }
                DataType::UInt16 => {
                    let dict_arr = id_column.as_dictionary::<UInt16Type>();
                    if let Some(typed_dict) = dict_arr.downcast_dict::<UInt32Array>() {
                        self.populate(typed_dict.into_iter().flatten());
                    } else {
                        return Err(Error::UnsupportedDictionaryValueType {
                            expect_oneof: vec![DataType::UInt32],
                            actual: dict_arr.value_type(),
                        });
                    }
                }
                other => {
                    return Err(Error::UnsupportedDictionaryKeyType {
                        expect_oneof: vec![DataType::UInt8, DataType::UInt16],
                        actual: other.clone(),
                    });
                }
            },
            other => {
                return Err(Error::InvalidIdColumnType {
                    data_type: other.clone(),
                });
            }
        }

        Ok(())
    }

    /// In-place union: `self |= other`.
    pub fn union_with(&mut self, other: &Self) {
        if other.pages.len() > self.pages.len() {
            self.pages.resize_with(other.pages.len(), || None);
        }
        for (i, other_page) in other.pages.iter().enumerate() {
            if let Some(op) = other_page {
                let sp = self.ensure_page(i);
                for (sw, ow) in sp.words.iter_mut().zip(op.words.iter()) {
                    *sw |= ow;
                }
            }
        }
    }

    /// In-place intersection: `self &= other`.
    pub fn intersect_with(&mut self, other: &Self) {
        for (i, self_page) in self.pages.iter_mut().enumerate() {
            if let Some(sp) = self_page {
                match other.pages.get(i) {
                    Some(Some(op)) => {
                        sp.last_used_generation = self.generation;
                        for (sw, ow) in sp.words.iter_mut().zip(op.words.iter()) {
                            *sw &= ow;
                        }
                    }
                    _ => {
                        // No corresponding page in other -- zero this page
                        sp.words.fill(0);
                    }
                }
            }
        }
    }

    /// In-place difference: `self &= !other`.
    pub fn difference_with(&mut self, other: &Self) {
        for (i, self_page) in self.pages.iter_mut().enumerate() {
            if let Some(sp) = self_page
                && let Some(Some(op)) = other.pages.get(i)
            {
                sp.last_used_generation = self.generation;
                for (sw, ow) in sp.words.iter_mut().zip(op.words.iter()) {
                    *sw &= !ow;
                }
            }
        }
    }

    /// Returns an iterator over IDs present in the bitmap.
    #[must_use]
    pub fn iter(&self) -> IdBitmapIter<'_> {
        IdBitmapIter::new(self)
    }
}

impl Default for IdBitmap {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for IdBitmap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let allocated_pages = self.pages.iter().filter(|p| p.is_some()).count();
        f.debug_struct("IdBitmap")
            .field("total_pages", &self.pages.len())
            .field("allocated_pages", &allocated_pages)
            .field("generation", &self.generation)
            .field("len", &self.len())
            .finish()
    }
}

impl PartialEq for IdBitmap {
    fn eq(&self, other: &Self) -> bool {
        // Compare the logical content only (not generation counters): for each page index,
        // both bitmaps must have the same bits set. Missing or None pages are treated as
        // all-zeros.
        let max_pages = self.pages.len().max(other.pages.len());
        for i in 0..max_pages {
            let self_words = self
                .pages
                .get(i)
                .and_then(|p| p.as_ref())
                .map(|p| &p.words[..]);
            let other_words = other
                .pages
                .get(i)
                .and_then(|p| p.as_ref())
                .map(|p| &p.words[..]);
            match (self_words, other_words) {
                (Some(sw), Some(ow)) => {
                    if sw != ow {
                        return false;
                    }
                }
                (Some(w), None) | (None, Some(w)) => {
                    if w.iter().any(|&v| v != 0) {
                        return false;
                    }
                }
                (None, None) => {}
            }
        }
        true
    }
}

/// An iterator over the IDs present in an [`IdBitmap`].
///
/// This performs work proportional to the number of set bits, not the total bitmap capacity.
pub struct IdBitmapIter<'a> {
    bitmap: &'a IdBitmap,
    /// Current page index into `bitmap.pages`.
    page_idx: usize,
    /// Index of the *next* word to examine in the current page. When `current_word` is non-zero,
    /// it was loaded from `words[word_idx - 1]`.
    word_idx: usize,
    /// Remaining bits from the word at `words[word_idx - 1]`. Set bits are consumed by clearing
    /// the lowest set bit on each `next()` call.
    current_word: u64,
}

impl<'a> IdBitmapIter<'a> {
    fn new(bitmap: &'a IdBitmap) -> Self {
        Self {
            bitmap,
            page_idx: 0,
            word_idx: 0,
            current_word: 0,
        }
    }
}

impl Iterator for IdBitmapIter<'_> {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        loop {
            // If the current word has bits remaining, extract the lowest set bit.
            // word_idx points one past the word we loaded, so the actual word index is
            // word_idx - 1.
            if self.current_word != 0 {
                let bit = self.current_word.trailing_zeros();
                self.current_word &= self.current_word - 1;
                let id = ((self.page_idx as u32) << 16) | (((self.word_idx as u32) - 1) * 64) | bit;
                return Some(id);
            }

            // Find the next non-zero word, advancing through words and pages as needed.
            loop {
                // Try the next word in the current page
                if let Some(Some(page)) = self.bitmap.pages.get(self.page_idx)
                    && self.word_idx < ID_BITMAP_PAGE_WORDS
                {
                    let word = page.words[self.word_idx];
                    self.word_idx += 1;
                    if word != 0 {
                        self.current_word = word;
                        break; // Break inner loop, outer loop will extract bits
                    }
                    continue; // Try next word in this page
                }

                // No more words in this page (or page was None) -- advance to the next page
                self.page_idx += 1;
                self.word_idx = 0;

                if self.page_idx > self.bitmap.pages.len() {
                    return None;
                }
            }
        }
    }
}

/// A pool of reusable [`IdBitmap`] instances to avoid repeated heap allocations.
///
/// When acquiring a bitmap, the pool returns a previously released bitmap (already cleared) or
/// creates a new one if the pool is empty. When releasing a bitmap, it is returned to the pool
/// for future reuse. The bitmaps retain their page allocations across reuse cycles.
pub struct IdBitmapPool {
    bitmaps: Vec<IdBitmap>,
}

impl IdBitmapPool {
    /// Creates a new empty pool.
    #[must_use]
    pub fn new() -> Self {
        Self {
            bitmaps: Vec::new(),
        }
    }

    /// Acquires an [`IdBitmap`] from the pool, or creates a new empty one if the pool is empty.
    ///
    /// The returned bitmap is cleared and ready for use.
    pub fn acquire(&mut self) -> IdBitmap {
        match self.bitmaps.pop() {
            Some(mut bm) => {
                bm.clear();
                bm
            }
            None => IdBitmap::new(),
        }
    }

    /// Returns an [`IdBitmap`] to the pool for future reuse.
    pub fn release(&mut self, bitmap: IdBitmap) {
        self.bitmaps.push(bitmap);
    }
}

impl Default for IdBitmapPool {
    fn default() -> Self {
        Self::new()
    }
}

/// A compiled string matcher: either an exact literal or a regular expression.
#[derive(Debug, Clone)]
pub enum Pattern {
    /// Match the value exactly.
    Exact(String),
    /// Match the value against a [`Regex`].
    Regex(Regex),
}

impl Pattern {
    /// Returns whether a single string value matches this pattern.
    #[must_use]
    pub fn is_match(&self, value: &str) -> bool {
        match self {
            Pattern::Exact(s) => value == s,
            Pattern::Regex(regex) => regex.is_match(value),
        }
    }

    /// Apply this pattern to a string column, returning a boolean array of the
    /// same length.
    ///
    /// Null inputs produce null outputs: callers that need a null-free selection
    /// (e.g. the filter processor) must resolve nulls themselves, typically via
    /// [`nulls_to_false`] after combining all patterns. This matches the behavior
    /// of arrow's `regexp_is_match_scalar` / `cmp::eq` scalar comparison.
    ///
    /// Supports `Utf8`, `LargeUtf8`, `Utf8View`, and dictionaries of those with any
    /// integer key type (each distinct value is evaluated once, then expanded
    /// through the keys). Any other column type returns
    /// [`Error::UnsupportedStringColumnType`].
    pub fn matches(&self, col: &ArrayRef) -> Result<BooleanArray> {
        match col.data_type() {
            DataType::Utf8 => Ok(self.match_string_array(col.as_string::<i32>())),
            DataType::LargeUtf8 => Ok(self.match_string_array(col.as_string::<i64>())),
            DataType::Utf8View => Ok(self.match_string_array(col.as_string_view())),
            DataType::Dictionary(_, _) => {
                // Evaluate once per distinct value, then expand through the keys.
                let values = col.as_any_dictionary().values();
                let evaluated_values = self.matches(values)?;
                downcast_dictionary_array! {
                    col => {
                        let unpacked = evaluated_values
                            .take_iter(col.keys().iter().map(|k| k.map(|v| v as usize)))
                            .collect::<BooleanArray>();
                        Ok(unpacked)
                    },
                    _ => Err(Error::UnsupportedStringColumnType {
                        data_type: col.data_type().clone(),
                    }),
                }
            }
            _ => Err(Error::UnsupportedStringColumnType {
                data_type: col.data_type().clone(),
            }),
        }
    }

    /// Evaluate this pattern against every element of a string array, preserving
    /// the input's null buffer.
    ///
    /// This mirrors the loop in arrow's `regexp_is_match_scalar` (and the scalar
    /// `cmp::eq` path for exact matches) except that the compiled [`Regex`] is
    /// supplied rather than built per call.
    fn match_string_array<'a, S>(&self, array: &'a S) -> BooleanArray
    where
        &'a S: StringArrayType<'a>,
    {
        let values = BooleanBuffer::collect_bool(array.len(), |i| self.is_match(array.value(i)));
        let nulls = array
            .nulls()
            .map(|n| n.inner().sliced())
            .and_then(|b| NullBuffer::from_unsliced_buffer(b, array.len()));
        BooleanArray::new(values, nulls)
    }
}

#[cfg(test)]
impl Pattern {
    /// Build a list of exact-match patterns from string literals.
    pub(crate) fn many_exact(values: &[&str]) -> Vec<Pattern> {
        values
            .iter()
            .map(|v| Pattern::Exact((*v).to_string()))
            .collect()
    }

    /// Compile a list of regex patterns from string literals.
    ///
    /// Panics if any pattern is not a valid regex.
    pub(crate) fn many_regex(patterns: &[&str]) -> Vec<Pattern> {
        patterns
            .iter()
            .map(|p| Pattern::Regex(Regex::new(p).unwrap()))
            .collect()
    }
}

/// A compiled matcher for an attribute value of any supported type.
#[derive(Debug, Clone)]
pub enum ValueMatcher {
    /// Match against a string column.
    String(Pattern),
    /// Match against an int column.
    Int(i64),
    /// Match against a double column.
    Double(f64),
    /// Match against a boolean column.
    Bool(bool),
}

/// A compiled matcher for a single attribute: a key plus a value matcher.
#[derive(Debug, Clone)]
pub struct AttrMatcher {
    /// Attribute key to match.
    pub key: String,
    /// Matcher for the attribute value.
    pub value: ValueMatcher,
}

/// Finds all nulls and converts them to false values.
///
/// Null values affect the filter computation: when we perform the `not`
/// operation nothing happens to the null values, so we collapse them to `false`
/// before combining filters.
#[must_use]
fn nulls_to_false(a: &BooleanArray) -> BooleanArray {
    // is_not_null doesn't error see https://docs.rs/arrow/latest/arrow/compute/fn.is_not_null.html
    let valid = arrow::compute::is_not_null(a).expect("is_not_null doesn't error"); // BooleanArray with no nulls
    // the result of boolean array will be a boolean array of equal length so we can guarantee that these two columns have the same length
    arrow::compute::and_kleene(a, &valid).expect("can combine two columns with equal length") // nulls become false; trues stay true
}

/// Combines an optional running keep-mask with another mask using boolean AND.
///
/// When `acc` is `None` the `next` mask is returned as-is, which lets callers
/// avoid allocating an all-true mask before the first criterion.
fn combine_masks(acc: Option<BooleanArray>, next: BooleanArray) -> Result<BooleanArray> {
    match acc {
        None => Ok(next),
        Some(acc) => {
            arrow::compute::and(&acc, &next).map_err(|e| Error::ColumnLengthMismatch { source: e })
        }
    }
}

enum IdSet {
    U16(RoaringBitmap),
    U32(RoaringBitmap),
}

/// build_uint16_id_filter() takes a id_set which contains ids of u16 we want to remove and the id_column that
/// the set of id's should map to. The function then iterates through the ids and builds a filter
/// that matches those ids
/// This will return an error if the column is not DataType::UInt16
pub fn build_uint16_id_filter(
    id_column: &Arc<dyn Array>,
    id_set: &RoaringBitmap,
) -> Result<BooleanArray> {
    if (id_column.len() >= ID_COLUMN_LENGTH_MIN_THRESHOLD)
        && ((id_set.len() as f64 / id_column.len() as f64) <= IDS_PERCENTAGE_MAX_THRESHOLD)
        && (id_set.len() as usize) <= ID_SET_MAX_LENGTH_THRESHOLD
    {
        // Start from all-false, not all-null: under Kleene logic `null OR false`
        // stays null, and exclude rules negate this filter, where `not(null)` is
        // still null and drops the row.
        let mut combined_id_filter = BooleanArray::from(BooleanBuffer::new_unset(id_column.len()));
        // build id filter using the id hashset
        for id in id_set {
            let id_scalar = UInt16Array::new_scalar(id as u16);
            // since we use a scalar here we don't have to worry a column length mismatch when we compare
            let id_filter =
                arrow::compute::kernels::cmp::eq(id_column, &id_scalar).map_err(|_| {
                    Error::ColumnDataTypeMismatch {
                        name: consts::ID.into(),
                        actual: id_column.data_type().clone(),
                        expect: DataType::UInt16,
                    }
                })?;
            combined_id_filter = arrow::compute::or_kleene(&combined_id_filter, &id_filter)
                .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
        }

        // A null id compares as null; treat it as unselected like the slow path.
        if combined_id_filter.null_count() > 0 {
            combined_id_filter = nulls_to_false(&combined_id_filter);
        }
        Ok(combined_id_filter)
    } else {
        // convert id to something we can iterate through
        // iterate through and check if id is in the id_set if so then we append true to boolean builder if not then false
        let uint16_id_array = id_column
            .as_any()
            .downcast_ref::<UInt16Array>()
            .ok_or_else(|| Error::ColumnDataTypeMismatch {
                name: consts::ID.into(),
                actual: id_column.data_type().clone(),
                expect: DataType::UInt16,
            })?;

        let mut id_filter = BooleanBuilder::new();

        // we'll build up the filter by appending to it in contiguous segments of selected IDs
        // as this is usually faster way to append to BooleanBuilder
        let mut segment_validity = false;
        let mut segment_len = 0usize;

        for uint16_id in uint16_id_array {
            let row_validity = match uint16_id {
                Some(uint16) => id_set.contains(uint16 as u32),
                None => false,
            };

            if segment_validity != row_validity {
                if segment_len > 0 {
                    id_filter.append_n(segment_len, segment_validity);
                }
                segment_validity = row_validity;
                segment_len = 0;
            }

            segment_len += 1;
        }

        // append the final segment
        if segment_len > 0 {
            id_filter.append_n(segment_len, segment_validity);
        }

        Ok(id_filter.finish())
    }
}

/// Builds a selection mask for the given UInt32 IDs. Exclude rules invert the
/// returned mask at the call site.
pub fn build_uint32_id_filter(
    id_column: &Arc<dyn Array>,
    id_set: &RoaringBitmap,
) -> Result<BooleanArray> {
    if (id_column.len() >= ID_COLUMN_LENGTH_MIN_THRESHOLD)
        && ((id_set.len() as f64 / id_column.len() as f64) <= IDS_PERCENTAGE_MAX_THRESHOLD)
    {
        // Above the small-set cap, avoid projecting dictionary keys once per ID.
        if id_set.len() > ID_SET_MAX_LENGTH_THRESHOLD as u64
            && let DataType::Dictionary(key, value) = id_column.data_type()
            && value.as_ref() == &DataType::UInt32
        {
            let filter = match key.as_ref() {
                DataType::UInt8 => id_column
                    .as_dictionary_opt::<UInt8Type>()
                    .and_then(|dict| build_uint32_dictionary_id_filter(dict, id_set)),
                DataType::UInt16 => id_column
                    .as_dictionary_opt::<UInt16Type>()
                    .and_then(|dict| build_uint32_dictionary_id_filter(dict, id_set)),
                _ => None,
            };
            if let Some(filter) = filter {
                return Ok(filter);
            }
        }

        // Start from all-false, not all-null: under Kleene logic `null OR false`
        // stays null, and exclude rules negate this filter, where `not(null)` is
        // still null and drops the row.
        let mut combined_id_filter = BooleanArray::from(BooleanBuffer::new_unset(id_column.len()));
        // build id filter using the id hashset
        for id in id_set {
            let id_scalar = UInt32Array::new_scalar(id);
            // since we use a scalar here we don't have to worry a column length mismatch when we compare
            let id_filter =
                arrow::compute::kernels::cmp::eq(id_column, &id_scalar).map_err(|_| {
                    Error::ColumnDataTypeMismatch {
                        name: consts::ID.into(),
                        actual: id_column.data_type().clone(),
                        expect: DataType::UInt32,
                    }
                })?;
            combined_id_filter = arrow::compute::or_kleene(&combined_id_filter, &id_filter)
                .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
        }

        // A null id compares as null; treat it as unselected like the slow path.
        if combined_id_filter.null_count() > 0 {
            combined_id_filter = nulls_to_false(&combined_id_filter);
        }
        Ok(combined_id_filter)
    } else {
        // convert id to something we can iterate through
        // iterate through and check if id is in the id_set if so then we append true to boolean builder if not then false
        match id_column.data_type() {
            DataType::UInt32 => {
                // convert id to something we can iterate through
                // iterate through and check if id is in the id_set if so then we append true to boolean builder if not then false
                let uint32_id_array = id_column
                    .as_any()
                    .downcast_ref::<UInt32Array>()
                    .ok_or_else(|| Error::ColumnDataTypeMismatch {
                        name: consts::ID.into(),
                        actual: id_column.data_type().clone(),
                        expect: DataType::UInt32,
                    })?;

                let mut id_filter = BooleanBuilder::with_capacity(uint32_id_array.len());
                for uint32_id in uint32_id_array {
                    match uint32_id {
                        Some(uint32) => {
                            id_filter.append_value(id_set.contains(uint32));
                        }
                        None => {
                            id_filter.append_value(false);
                        }
                    }
                }

                Ok(id_filter.finish())
            }
            DataType::Dictionary(key, val) => match (key.as_ref(), val.as_ref()) {
                (&DataType::UInt8, &DataType::UInt32) => {
                    let uint32_id_dict_array = id_column
                        .as_any()
                        .downcast_ref::<DictionaryArray<UInt8Type>>()
                        .ok_or_else(|| Error::ColumnDataTypeMismatch {
                            name: consts::ID.into(),
                            actual: id_column.data_type().clone(),
                            expect: DataType::Dictionary(
                                Box::new(DataType::UInt8),
                                Box::new(DataType::UInt32),
                            ),
                        })?;

                    let uint32_id_array = uint32_id_dict_array
                        .values()
                        .as_any()
                        .downcast_ref::<UInt32Array>()
                        .ok_or_else(|| Error::ColumnDataTypeMismatch {
                            name: consts::ID.into(),
                            actual: uint32_id_dict_array.data_type().clone(),
                            expect: DataType::UInt32,
                        })?;

                    let mut id_filter = BooleanBuilder::with_capacity(uint32_id_dict_array.len());
                    for key in uint32_id_dict_array.keys() {
                        id_filter.append_value(key.map(usize::from).is_some_and(|k| {
                            uint32_id_array.is_valid(k) && id_set.contains(uint32_id_array.value(k))
                        }));
                    }

                    Ok(id_filter.finish())
                }
                (&DataType::UInt16, &DataType::UInt32) => {
                    let uint32_id_dict_array = id_column
                        .as_any()
                        .downcast_ref::<DictionaryArray<UInt16Type>>()
                        .ok_or_else(|| Error::ColumnDataTypeMismatch {
                            name: consts::ID.into(),
                            actual: id_column.data_type().clone(),
                            expect: DataType::Dictionary(
                                Box::new(DataType::UInt16),
                                Box::new(DataType::UInt32),
                            ),
                        })?;

                    let uint32_id_array = uint32_id_dict_array
                        .values()
                        .as_any()
                        .downcast_ref::<UInt32Array>()
                        .ok_or_else(|| Error::ColumnDataTypeMismatch {
                            name: consts::ID.into(),
                            actual: uint32_id_dict_array.data_type().clone(),
                            expect: DataType::UInt32,
                        })?;

                    let mut id_filter = BooleanBuilder::with_capacity(uint32_id_dict_array.len());
                    for key in uint32_id_dict_array.keys() {
                        id_filter.append_value(key.map(usize::from).is_some_and(|k| {
                            uint32_id_array.is_valid(k) && id_set.contains(uint32_id_array.value(k))
                        }));
                    }

                    Ok(id_filter.finish())
                }
                _ => Err(Error::InvalidListArray {
                    expect_oneof: vec![
                        DataType::UInt32,
                        DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::UInt32)),
                        DataType::Dictionary(
                            Box::new(DataType::UInt16),
                            Box::new(DataType::UInt32),
                        ),
                    ],
                    actual: (id_column.data_type().clone()),
                }),
            },
            _ => Err(Error::InvalidListArray {
                expect_oneof: vec![
                    DataType::UInt32,
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::UInt32)),
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::UInt32)),
                ],
                actual: (id_column.data_type().clone()),
            }),
        }
    }
}

fn build_uint32_dictionary_id_filter<K: ArrowDictionaryKeyType>(
    dictionary: &DictionaryArray<K>,
    id_set: &RoaringBitmap,
) -> Option<BooleanArray> {
    let values = dictionary.values().as_primitive_opt::<UInt32Type>()?;
    // A row slice can retain a much larger dictionary. Bound the lookup by
    // the visible row count as well as the supported key space.
    if values.len() > dictionary.len().min(usize::from(u16::MAX) + 1) {
        return None;
    }

    let selected: Vec<bool> = values
        .iter()
        .map(|value| value.is_some_and(|id| id_set.contains(id)))
        .collect();
    let mask = BooleanBuffer::collect_bool(dictionary.len(), |row| {
        // Null keys may have out-of-bounds physical slots. Both kinds of
        // logical null must be false, not null, so the mask can be inverted.
        dictionary.key(row).is_some_and(|key| selected[key])
    });
    Some(BooleanArray::from(mask))
}

/// build_id_filter() takes a set of ids either u16 or u32 and maps it it's corresponding method
/// and then returns a boolean array that masks a column based on the set of ids provided
fn build_id_filter(id_column: &Arc<dyn Array>, id_set: IdSet) -> Result<BooleanArray> {
    match id_set {
        IdSet::U16(u16_ids) => build_uint16_id_filter(id_column, &u16_ids),
        IdSet::U32(u32_ids) => build_uint32_id_filter(id_column, &u32_ids),
    }
}

/// Builds a selection [`BooleanArray`] for a native (non-dictionary) [`PrimitiveArray`] by checking
/// each value against the [`IdBitmap`].
#[must_use]
pub fn build_native_selection_vec<T: ArrowPrimitiveType>(
    array: &PrimitiveArray<T>,
    id_bitmap: &IdBitmap,
) -> BooleanArray
where
    T::Native: Into<u32>,
{
    let mut builder = BooleanBuilder::with_capacity(array.len());
    let mut seg_val = false;
    let mut seg_len = 0usize;

    for val in array {
        let valid = match val {
            Some(v) => id_bitmap.contains(v.into()),
            None => false,
        };

        if valid != seg_val {
            if seg_len > 0 {
                builder.append_n(seg_len, seg_val);
            }
            seg_val = valid;
            seg_len = 0;
        }

        seg_len += 1;
    }

    if seg_len > 0 {
        builder.append_n(seg_len, seg_val);
    }

    builder.finish()
}

/// Builds a selection [`BooleanArray`] for a dictionary-encoded u32 ID column by checking each
/// resolved value against the [`IdBitmap`].
///
/// Note - only supports Dictionary ID types used for in OTAP (`Dictionary(UInt8, UInt32)`
/// and `Dictionary(UInt16, UInt32)`, which are used as parent_id in attributes record batches.
/// This returns an error if the passed id_column is not one of these types.
pub fn build_dict_u32_selection_vec(
    id_column: &ArrayRef,
    id_bitmap: &IdBitmap,
) -> Result<BooleanArray> {
    match id_column.data_type() {
        DataType::Dictionary(key, val) => match (key.as_ref(), val.as_ref()) {
            (&DataType::UInt8, &DataType::UInt32) => {
                let dict_array = id_column
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt8Type>>()
                    .ok_or_else(|| Error::ColumnDataTypeMismatch {
                        name: consts::ID.into(),
                        actual: id_column.data_type().clone(),
                        expect: DataType::Dictionary(
                            Box::new(DataType::UInt8),
                            Box::new(DataType::UInt32),
                        ),
                    })?;

                let values = dict_array
                    .values()
                    .as_any()
                    .downcast_ref::<UInt32Array>()
                    .ok_or_else(|| Error::ColumnDataTypeMismatch {
                        name: consts::ID.into(),
                        actual: dict_array.data_type().clone(),
                        expect: DataType::UInt32,
                    })?;

                let mut builder = BooleanBuilder::with_capacity(dict_array.len());
                for key in dict_array.keys() {
                    match key {
                        Some(k) => {
                            builder.append_value(id_bitmap.contains(values.value(k as usize)));
                        }
                        None => {
                            builder.append_value(false);
                        }
                    }
                }

                Ok(builder.finish())
            }
            (&DataType::UInt16, &DataType::UInt32) => {
                let dict_array = id_column
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt16Type>>()
                    .ok_or_else(|| Error::ColumnDataTypeMismatch {
                        name: consts::ID.into(),
                        actual: id_column.data_type().clone(),
                        expect: DataType::Dictionary(
                            Box::new(DataType::UInt16),
                            Box::new(DataType::UInt32),
                        ),
                    })?;

                let values = dict_array
                    .values()
                    .as_any()
                    .downcast_ref::<UInt32Array>()
                    .ok_or_else(|| Error::ColumnDataTypeMismatch {
                        name: consts::ID.into(),
                        actual: dict_array.data_type().clone(),
                        expect: DataType::UInt32,
                    })?;

                let mut builder = BooleanBuilder::with_capacity(dict_array.len());
                for key in dict_array.keys() {
                    match key {
                        Some(k) => {
                            builder.append_value(id_bitmap.contains(values.value(k as usize)));
                        }
                        None => {
                            builder.append_value(false);
                        }
                    }
                }

                Ok(builder.finish())
            }
            _ => Err(Error::InvalidListArray {
                expect_oneof: vec![
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::UInt32)),
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::UInt32)),
                ],
                actual: id_column.data_type().clone(),
            }),
        },
        _ => Err(Error::InvalidListArray {
            expect_oneof: vec![
                DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::UInt32)),
                DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::UInt32)),
            ],
            actual: id_column.data_type().clone(),
        }),
    }
}

/// get_ids() takes the id_column from a record batch and the corresponding filter
/// and applies it to extract all ids that match and then returns the set of ids.
/// This will return an error if the column is not DataType::UInt16, DataType::UInt32,
/// DataType::Dictionary(UInt8, UInt32), or DataType::Dictionary(UInt16, UInt32)
fn get_ids(id_column: &Arc<dyn Array>, filter: &BooleanArray) -> Result<IdSet> {
    // get ids being removed
    // error out herre
    let filtered_ids = arrow::compute::filter(id_column, filter)
        .map_err(|e| Error::ColumnLengthMismatch { source: e })?;

    match filtered_ids.data_type() {
        DataType::UInt16 => {
            let filtered_ids = filtered_ids
                .as_any()
                .downcast_ref::<UInt16Array>()
                .expect("Data type is uint16 so we can safely downcast");
            Ok(IdSet::U16(
                filtered_ids.iter().flatten().map(|i| i as u32).collect(),
            ))
        }
        DataType::UInt32 => {
            let filtered_ids = filtered_ids
                .as_any()
                .downcast_ref::<UInt32Array>()
                .expect("Data type is uint32 so we can safely downcast");
            Ok(IdSet::U32(filtered_ids.iter().flatten().collect()))
        }
        DataType::Dictionary(key, val) => match (key.as_ref(), val.as_ref()) {
            (&DataType::UInt8, &DataType::UInt32) => {
                let filtered_ids_dictionary = filtered_ids
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt8Type>>()
                    .expect(
                        "Data type is dictionary with key type uint8, so we can safely downcast",
                    );

                let filtered_ids_value = filtered_ids_dictionary
                    .values()
                    .as_any()
                    .downcast_ref::<UInt32Array>()
                    .expect("Data type of values is Uint32, so we can safely downcast");

                Ok(IdSet::U32(
                    filtered_ids_dictionary
                        .keys()
                        .into_iter()
                        .flatten()
                        .map(usize::from)
                        .filter(|&k| filtered_ids_value.is_valid(k))
                        .map(|k| filtered_ids_value.value(k))
                        .collect(),
                ))
            }
            (&DataType::UInt16, &DataType::UInt32) => {
                let filtered_ids_dictionary = filtered_ids
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt16Type>>()
                    .expect(
                        "Data type is dictionary with key type uint16, so we can safely downcast",
                    );

                let filtered_ids_value = filtered_ids_dictionary
                    .values()
                    .as_any()
                    .downcast_ref::<UInt32Array>()
                    .expect("Data type of values is Uint32, so we can safely downcast");

                Ok(IdSet::U32(
                    filtered_ids_dictionary
                        .keys()
                        .into_iter()
                        .flatten()
                        .map(usize::from)
                        .filter(|&k| filtered_ids_value.is_valid(k))
                        .map(|k| filtered_ids_value.value(k))
                        .collect(),
                ))
            }
            _ => Err(Error::InvalidListArray {
                expect_oneof: vec![
                    DataType::UInt16,
                    DataType::UInt32,
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::UInt32)),
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::UInt32)),
                ],
                actual: (filtered_ids.data_type().clone()),
            }),
        },
        _ => Err(Error::InvalidListArray {
            expect_oneof: vec![
                DataType::UInt16,
                DataType::UInt32,
                DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::UInt32)),
                DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::UInt32)),
            ],
            actual: (filtered_ids.data_type().clone()),
        }),
    }
}

/// How the criteria of one match rule combine into a single per-record match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatchMode {
    /// Include rules: a record matches only if it matches every configured criterion.
    All,
    /// Exclude rules: a record matches if it matches any configured criterion.
    Any,
}

impl MatchMode {
    /// The match of a rule with no configured criteria: include rules keep every
    /// record and exclude rules drop none.
    fn empty(self, num_records: usize) -> BooleanArray {
        match self {
            MatchMode::All => BooleanArray::from(BooleanBuffer::new_set(num_records)),
            MatchMode::Any => BooleanArray::from(BooleanBuffer::new_unset(num_records)),
        }
    }

    /// Fold one criterion's per-record match into the rule's running match.
    fn combine(self, matched: &BooleanArray, criterion: &BooleanArray) -> Result<BooleanArray> {
        debug_assert_eq!(matched.len(), criterion.len());
        let combined = match self {
            MatchMode::All => arrow::compute::and(matched, criterion),
            MatchMode::Any => arrow::compute::or(matched, criterion),
        };
        combined.map_err(|e| Error::ColumnLengthMismatch { source: e })
    }

    /// Fold one criterion into an optional running match. The first criterion
    /// becomes the running match as-is (combining it with
    /// [`empty`](Self::empty) would be the identity), so no seed mask is
    /// allocated.
    fn fold(self, matched: Option<BooleanArray>, criterion: BooleanArray) -> Result<BooleanArray> {
        match matched {
            None => Ok(criterion),
            Some(matched) => self.combine(&matched, &criterion),
        }
    }
}

/// Selects the parent records that have at least one attribute row matching
/// `attributes`.
///
/// Parents with no rows in the attribute batch never match, and if the batch is
/// absent no parent matches. `parent_id_column` is the parents' `id` column; it
/// is only required when the attribute batch is present.
fn parents_with_matching_attrs(
    payload: &OtapArrowRecords,
    attributes: &[AttrMatcher],
    attribute_payload_type: ArrowPayloadType,
    parent_id_column: Option<&ArrayRef>,
    num_parents: usize,
) -> Result<BooleanArray> {
    debug_assert!(!attributes.is_empty());
    let Some(attrs) = payload.get(attribute_payload_type) else {
        return Ok(BooleanArray::from(BooleanBuffer::new_unset(num_parents)));
    };
    let parent_id_column = parent_id_column.ok_or_else(|| Error::ColumnNotFound {
        name: consts::ID.into(),
    })?;
    let matching_parent_ids = attr_parent_ids_matching_any(attrs, attributes)?;
    build_id_filter(parent_id_column, matching_parent_ids)
}

/// Selects the records whose resource has attributes matching all of
/// `attributes`.
///
/// Records whose resource has no attributes never match, and if the resource
/// attributes batch is absent no record matches. `resource_id_column` is the
/// records' `resource.id` column; it is only required when the resource
/// attributes batch is present.
fn records_with_matching_resource(
    payload: &OtapArrowRecords,
    attributes: &[AttrMatcher],
    resource_id_column: Option<&ArrayRef>,
    num_records: usize,
) -> Result<BooleanArray> {
    debug_assert!(!attributes.is_empty());
    let Some(resource_attrs) = payload.get(ArrowPayloadType::ResourceAttrs) else {
        return Ok(BooleanArray::from(BooleanBuffer::new_unset(num_records)));
    };
    let resource_id_column = resource_id_column.ok_or_else(|| Error::ColumnNotFound {
        name: format!("{}.{}", consts::RESOURCE, consts::ID),
    })?;
    let matching_resource_ids = resource_ids_matching_all(resource_attrs, attributes)?;
    build_id_filter(resource_id_column, matching_resource_ids)
}

/// Result of evaluating a [`ValueMatcher`] against an attribute record batch.
enum ValueFilterOutcome {
    /// A boolean selection array for the value match.
    Filter(BooleanArray),
    /// The column needed to evaluate the value is absent, so this attribute
    /// cannot match any row.
    ColumnAbsent,
}

/// Evaluate a [`ValueMatcher`] against an attribute record batch, returning the
/// per-row value selection (or [`ValueFilterOutcome::ColumnAbsent`] when the
/// required typed column is missing). String matching goes through
/// [`Pattern::matches`], which preserves input nulls, so the returned array may
/// contain nulls; the caller is responsible for resolving them (typically by
/// treating null as a non-match).
fn value_matcher_filter(attrs: &RecordBatch, value: &ValueMatcher) -> Result<ValueFilterOutcome> {
    let filter = match value {
        ValueMatcher::String(pattern) => {
            let string_column = get_required_array(attrs, consts::ATTRIBUTE_STR)?;
            pattern.matches(string_column)?
        }
        ValueMatcher::Int(value) => match attrs.column_by_name(consts::ATTRIBUTE_INT) {
            Some(column) => {
                let value_scalar = Int64Array::new_scalar(*value);
                arrow::compute::kernels::cmp::eq(column, &value_scalar)
                    .map_err(|e| Error::ColumnLengthMismatch { source: e })?
            }
            None => return Ok(ValueFilterOutcome::ColumnAbsent),
        },
        ValueMatcher::Double(value) => match attrs.column_by_name(consts::ATTRIBUTE_DOUBLE) {
            Some(column) => {
                let value_scalar = Float64Array::new_scalar(*value);
                arrow::compute::kernels::cmp::eq(column, &value_scalar)
                    .map_err(|e| Error::ColumnLengthMismatch { source: e })?
            }
            None => return Ok(ValueFilterOutcome::ColumnAbsent),
        },
        ValueMatcher::Bool(value) => match attrs.column_by_name(consts::ATTRIBUTE_BOOL) {
            Some(column) => {
                let value_scalar = BooleanArray::new_scalar(*value);
                arrow::compute::kernels::cmp::eq(column, &value_scalar)
                    .map_err(|e| Error::ColumnLengthMismatch { source: e })?
            }
            None => return Ok(ValueFilterOutcome::ColumnAbsent),
        },
    };
    Ok(ValueFilterOutcome::Filter(filter))
}

/// Builds the per-row selection for an attribute record batch: a row is selected
/// when its key matches and its value matches for any of `attributes`.
fn attr_rows_matching_any(attrs: &RecordBatch, attributes: &[AttrMatcher]) -> Result<BooleanArray> {
    debug_assert!(!attributes.is_empty());
    let num_rows = attrs.num_rows();
    let mut attributes_filter = BooleanArray::from(BooleanBuffer::new_unset(num_rows));
    let key_column = get_required_array(attrs, consts::ATTRIBUTE_KEY)?;

    for attribute in attributes {
        // match on key
        let key_scalar = StringArray::new_scalar(attribute.key.clone());
        // since we use a scalar here we don't have to worry a column length mismatch when we compare
        let key_filter = arrow::compute::kernels::cmp::eq(&key_column, &key_scalar)
            .expect("can compare string key column to string scalar");
        // match on value
        let value_filter = match value_matcher_filter(attrs, &attribute.value)? {
            ValueFilterOutcome::Filter(filter) => filter,
            // The required typed column is absent for this attribute payload, so
            // skip it (other attributes may still match).
            ValueFilterOutcome::ColumnAbsent => continue,
        };
        // build filter that checks for both matching key and value filter
        let attribute_filter = arrow::compute::and_kleene(&key_filter, &value_filter)
            .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
        // combine with rest of filters
        attributes_filter = arrow::compute::or_kleene(&attributes_filter, &attribute_filter)
            .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
    }

    Ok(attributes_filter)
}

/// Returns the set of parent IDs that have at least one row in `attrs` matching
/// any of `attributes`.
fn attr_parent_ids_matching_any(attrs: &RecordBatch, attributes: &[AttrMatcher]) -> Result<IdSet> {
    let attributes_filter = attr_rows_matching_any(attrs, attributes)?;
    let parent_id_column = get_required_array(attrs, consts::PARENT_ID)?;
    get_ids(parent_id_column, &attributes_filter)
}

/// Returns the set of parent IDs whose resource has rows in `resource_attrs`
/// matching every one of `attributes`.
///
/// A resource matches only when each attribute matcher is satisfied by some row,
/// which is detected by counting how many matching rows share a parent ID.
fn resource_ids_matching_all(
    resource_attrs: &RecordBatch,
    attributes: &[AttrMatcher],
) -> Result<IdSet> {
    debug_assert!(!attributes.is_empty());
    let num_rows = resource_attrs.num_rows();
    let mut attributes_filter = BooleanArray::new_null(num_rows);
    let key_column = get_required_array(resource_attrs, consts::ATTRIBUTE_KEY)?;

    for attribute in attributes {
        // match on key
        let key_scalar = StringArray::new_scalar(attribute.key.clone());
        // since we use a scalar here we don't have to worry a column length mismatch when we compare
        let key_filter = arrow::compute::kernels::cmp::eq(&key_column, &key_scalar)
            .expect("can compare string key column to string scalar");
        // and match on value
        let value_filter = match value_matcher_filter(resource_attrs, &attribute.value)? {
            ValueFilterOutcome::Filter(filter) => filter,
            // The required typed column is absent, so no resource has this
            // attribute and nothing can match.
            ValueFilterOutcome::ColumnAbsent => {
                return Ok(IdSet::U16(RoaringBitmap::new()));
            }
        };
        // build filter that checks for both matching key and value filter
        let attribute_filter = arrow::compute::and_kleene(&key_filter, &value_filter)
            .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
        // combine with overrall filter
        attributes_filter = arrow::compute::or_kleene(&attributes_filter, &attribute_filter)
            .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
    }

    // we get the id column and apply filter to get the ids that matched a row
    let parent_id_column = get_required_array(resource_attrs, consts::PARENT_ID)?;
    let ids = arrow::compute::filter(&parent_id_column, &attributes_filter)
        .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
    // extract correct ids
    let ids = ids
        .as_any()
        .downcast_ref::<UInt16Array>()
        .expect("array can be downcast to UInt16Array");
    // since we require that all the resource attributes match we use the count of
    // the ids extracted to determine a full match: a full match means the id
    // appears at least as many times as the number of resource attributes to match.
    let mut ids_counted: HashMap<u16, usize> = HashMap::with_capacity(ids.len());
    for id in ids.iter().flatten() {
        *ids_counted.entry(id).or_default() += 1;
    }

    let required_ids_count = attributes.len();
    ids_counted.retain(|_key, value| *value >= required_ids_count);

    Ok(IdSet::U16(
        ids_counted.into_keys().map(|i| i as u32).collect(),
    ))
}

// ---------------------------------------------------------------------------
// OTAP batch filtering -- applies a BooleanArray selection to the root record
// batch and propagates the filter to all child batches using IdBitmap.
// ---------------------------------------------------------------------------

/// Resolves ID columns on parent batches and builds child selection vectors.
///
/// Generic over the ID column width (u16 or u32) used to relate parent and
/// child `RecordBatch`es in OTAP.
pub trait ChildBatchFilterIdHelper: ArrowPrimitiveType + Sized {
    /// Return the ID column on the parent batch that corresponds to the given
    /// child payload type.
    fn get_id_col_from_parent(
        parent_rb: &RecordBatch,
        child_payload_type: ArrowPayloadType,
    ) -> Result<Option<MaybeDictArrayAccessor<'_, PrimitiveArray<Self>>>>;

    /// Build a selection vector for a child batch's `parent_id` column based
    /// on which IDs are present in `id_bitmap`.
    fn build_selection_vec(parent_ids: &ArrayRef, id_bitmap: &IdBitmap) -> Result<BooleanArray>;
}

impl ChildBatchFilterIdHelper for UInt16Type {
    fn get_id_col_from_parent(
        parent_rb: &RecordBatch,
        child_payload_type: ArrowPayloadType,
    ) -> Result<Option<MaybeDictArrayAccessor<'_, PrimitiveArray<Self>>>> {
        match child_payload_type {
            ArrowPayloadType::ResourceAttrs => parent_rb
                .column_by_name(consts::RESOURCE)
                .and_then(|arr| arr.as_any().downcast_ref::<StructArray>())
                .and_then(|arr| arr.column_by_name(consts::ID)),
            ArrowPayloadType::ScopeAttrs => parent_rb
                .column_by_name(consts::SCOPE)
                .and_then(|arr| arr.as_any().downcast_ref::<StructArray>())
                .and_then(|arr| arr.column_by_name(consts::ID)),
            _ => parent_rb.column_by_name(consts::ID),
        }
        .map(|id_col| {
            id_col
                .as_any()
                .downcast_ref::<UInt16Array>()
                .ok_or_else(|| Error::Format {
                    error: format!(
                        "unexpected type for ID column: expected u16, found {}",
                        id_col.data_type()
                    ),
                })
                .map(MaybeDictArrayAccessor::Native)
        })
        .transpose()
    }

    fn build_selection_vec(parent_ids: &ArrayRef, id_bitmap: &IdBitmap) -> Result<BooleanArray> {
        let uint16_array = parent_ids
            .as_any()
            .downcast_ref::<UInt16Array>()
            .ok_or_else(|| Error::Format {
                error: format!(
                    "unexpected type for parent_id column: expected u16, found {}",
                    parent_ids.data_type()
                ),
            })?;
        Ok(build_native_selection_vec(uint16_array, id_bitmap))
    }
}

impl ChildBatchFilterIdHelper for UInt32Type {
    fn get_id_col_from_parent(
        parent_rb: &RecordBatch,
        _child_payload_type: ArrowPayloadType,
    ) -> Result<Option<MaybeDictArrayAccessor<'_, PrimitiveArray<Self>>>> {
        parent_rb
            .column_by_name(consts::ID)
            .map(MaybeDictArrayAccessor::<PrimitiveArray<Self>>::try_new)
            .transpose()
            .map_err(|e| Error::Format {
                error: format!("error resolving ID column: {e}"),
            })
    }

    fn build_selection_vec(parent_ids: &ArrayRef, id_bitmap: &IdBitmap) -> Result<BooleanArray> {
        match parent_ids.data_type() {
            DataType::UInt32 => {
                let uint32_array = parent_ids
                    .as_any()
                    .downcast_ref::<UInt32Array>()
                    .ok_or_else(|| Error::Format {
                        error: format!(
                            "unexpected type for parent_id column: expected u32, found {}",
                            parent_ids.data_type()
                        ),
                    })?;
                Ok(build_native_selection_vec(uint32_array, id_bitmap))
            }
            DataType::Dictionary(_, _) => build_dict_u32_selection_vec(parent_ids, id_bitmap)
                .map_err(|e| Error::Format {
                    error: format!("error building dict selection vec: {e}"),
                }),
            _ => Err(Error::Format {
                error: format!(
                    "unexpected type for parent_id column: expected u32 or dictionary-encoded u32, found {}",
                    parent_ids.data_type()
                ),
            }),
        }
    }
}

/// Filter child record batch rows whose `parent_id` references a parent that
/// was removed by filtering the parent batch.
///
/// Reads the filtered parent from `output` to determine surviving IDs, reads
/// the original child rows from `input`, and writes the filtered child into
/// `output`.
pub fn filter_child_batch<T: ChildBatchFilterIdHelper>(
    input: &OtapArrowRecords,
    output: &mut OtapArrowRecords,
    child_payload_type: ArrowPayloadType,
    id_bitmap: &mut IdBitmap,
) -> Result<()>
where
    <T as ArrowPrimitiveType>::Native: Into<u32>,
{
    // Read the *filtered* parent from output to get surviving IDs.
    let parent_rb = match parent_payload_type(child_payload_type) {
        None => {
            return Err(Error::Format {
                error: "filter_child_batch called with root payload type".into(),
            });
        }
        Some(ParentPayloadType::Root) => output.root_record_batch(),
        Some(ParentPayloadType::NonRoot(parent_pt)) => output.get(parent_pt),
    };

    let parent_rb = match parent_rb {
        Some(rb) => rb,
        None => {
            // Parent was fully filtered out -- no child rows can survive.
            return Ok(());
        }
    };

    // Read the *original* child from input.
    let child_rb = match input.get(child_payload_type) {
        Some(rb) => rb,
        None => return Ok(()),
    };

    let id_col = T::get_id_col_from_parent(parent_rb, child_payload_type)?.ok_or_else(|| {
        Error::ColumnNotFound {
            name: format!("id (for child {:?})", child_payload_type),
        }
    })?;

    id_bitmap.populate(id_col.iter().flatten().map(|i| i.into()));
    let child_parent_ids =
        child_rb
            .column_by_name(consts::PARENT_ID)
            .ok_or_else(|| Error::ColumnNotFound {
                name: consts::PARENT_ID.into(),
            })?;

    let child_selection_vec = T::build_selection_vec(child_parent_ids, id_bitmap)?;

    if child_selection_vec.true_count() > 0 {
        let new_child_rb = filter_record_batch(child_rb, &child_selection_vec)
            .map_err(|source| Error::ColumnLengthMismatch { source })?;
        output.set(child_payload_type, new_child_rb)?;
    }

    Ok(())
}

/// Derive selections for all payloads reachable from the selected root rows.
///
/// The result has one entry per payload slot of the input's signal, in batch
/// store order (see [`POSITION_LOOKUP`]). An entry is `Some` only for payloads
/// with surviving rows. Parent IDs are collected directly from selected rows
/// without materializing parent batches.
pub fn otap_batch_selections(
    selection: &BooleanArray,
    input: &OtapArrowRecords,
    pool: &mut IdBitmapPool,
) -> Result<Vec<Option<BooleanArray>>> {
    let mut selections = vec![None; input.allowed_payload_types().len()];
    let Some(root) = input.root_record_batch() else {
        return Ok(selections);
    };
    if selection.len() != root.num_rows() {
        return Err(Error::Format {
            error: "root selection length does not match the batch".into(),
        });
    }
    if selection.true_count() == 0 {
        return Ok(selections);
    }
    let root_type = input.root_payload_type();
    selections[POSITION_LOOKUP[root_type as usize]] = Some(selection.clone());
    let mut bitmap = pool.acquire();
    let result =
        collect_child_selections(input, root_type, selection, &mut bitmap, &mut selections);
    pool.release(bitmap);
    result?;
    Ok(selections)
}

fn collect_child_selections(
    input: &OtapArrowRecords,
    parent_type: ArrowPayloadType,
    parent_selection: &BooleanArray,
    bitmap: &mut IdBitmap,
    selections: &mut [Option<BooleanArray>],
) -> Result<()> {
    use crate::otap::transform::util::{IdColumnType, payload_relations};

    let Some(parent) = input.get(parent_type) else {
        return Ok(());
    };
    for relation in payload_relations(parent_type).relations {
        for &child_type in relation.child_types {
            let Some(child) = input.get(child_type) else {
                continue;
            };
            let child_selection = match relation.size {
                IdColumnType::U16 => selected_child_rows::<UInt16Type>(
                    parent,
                    child,
                    child_type,
                    parent_selection,
                    bitmap,
                )?,
                IdColumnType::U32 => selected_child_rows::<UInt32Type>(
                    parent,
                    child,
                    child_type,
                    parent_selection,
                    bitmap,
                )?,
            };
            if child_selection.true_count() > 0 {
                collect_child_selections(input, child_type, &child_selection, bitmap, selections)?;
                selections[POSITION_LOOKUP[child_type as usize]] = Some(child_selection);
            }
        }
    }
    Ok(())
}

fn selected_child_rows<T: ChildBatchFilterIdHelper>(
    parent: &RecordBatch,
    child: &RecordBatch,
    child_type: ArrowPayloadType,
    selection: &BooleanArray,
    bitmap: &mut IdBitmap,
) -> Result<BooleanArray>
where
    T::Native: Into<u32>,
{
    let ids =
        T::get_id_col_from_parent(parent, child_type)?.ok_or_else(|| Error::ColumnNotFound {
            name: format!("id (for child {:?})", child_type),
        })?;
    bitmap.populate(
        ids.iter()
            .enumerate()
            .filter(|(i, _)| selection.is_valid(*i) && selection.value(*i))
            .filter_map(|(_, id)| id.map(Into::into)),
    );
    let parent_ids =
        child
            .column_by_name(consts::PARENT_ID)
            .ok_or_else(|| Error::ColumnNotFound {
                name: consts::PARENT_ID.into(),
            })?;
    T::build_selection_vec(parent_ids, bitmap)
}

/// Apply a boolean selection vector to an OTAP batch, filtering both the root
/// record batch and all child batches.
///
/// The `selection_vec` must have the same length as the root record batch's row
/// count. Rows where the selection is `true` are kept; rows where it is `false`
/// are dropped.
///
/// The input batch is borrowed; a new batch is returned with the filtered
/// results. This allows the caller to retain the original data (e.g. for
/// nacking on error).
///
/// An [`IdBitmapPool`] is used to efficiently propagate the filter to child
/// batches via parent-child ID relationships.
pub fn filter_otap_batch(
    selection_vec: &BooleanArray,
    otap_batch: &OtapArrowRecords,
    pool: &mut IdBitmapPool,
) -> Result<OtapArrowRecords> {
    let root_batch = match otap_batch.root_record_batch() {
        Some(rb) => rb,
        None => return Ok(otap_batch.clone()),
    };

    // Fast path: nothing filtered -- cheap clone (Arc-backed record batches)
    if selection_vec.true_count() == root_batch.num_rows() {
        return Ok(otap_batch.clone());
    }

    // Fast path: everything filtered -- return empty storage
    if selection_vec.false_count() == root_batch.num_rows() {
        return Ok(match otap_batch.root_payload_type() {
            ArrowPayloadType::Logs => OtapArrowRecords::Logs(Logs::default()),
            ArrowPayloadType::Spans => OtapArrowRecords::Traces(Traces::default()),
            _ => OtapArrowRecords::Metrics(Metrics::default()),
        });
    }

    // Create new output storage of the same signal type.
    let mut output = match otap_batch.root_payload_type() {
        ArrowPayloadType::Logs => OtapArrowRecords::Logs(Logs::default()),
        ArrowPayloadType::Spans => OtapArrowRecords::Traces(Traces::default()),
        _ => OtapArrowRecords::Metrics(Metrics::default()),
    };

    // Filter the root batch into output.
    let new_root_batch = filter_record_batch(root_batch, selection_vec)
        .map_err(|source| Error::ColumnLengthMismatch { source })?;
    output
        .set(otap_batch.root_payload_type(), new_root_batch)
        .expect("valid otap batch");

    // Filter child batches using an IdBitmap from the pool.
    // Reads original children from `otap_batch`, filtered parents from `output`.
    let mut id_bitmap = pool.acquire();
    let result = (|| -> Result<OtapArrowRecords> {
        match otap_batch.root_payload_type() {
            ArrowPayloadType::Logs => {
                filter_child_batch::<UInt16Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::LogAttrs,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt16Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::ScopeAttrs,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt16Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::ResourceAttrs,
                    &mut id_bitmap,
                )?;
            }
            ArrowPayloadType::Spans => {
                filter_child_batch::<UInt16Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::SpanAttrs,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt16Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::ScopeAttrs,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt16Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::ResourceAttrs,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt16Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::SpanEvents,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt32Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::SpanEventAttrs,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt16Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::SpanLinks,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt32Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::SpanLinkAttrs,
                    &mut id_bitmap,
                )?;
            }
            ArrowPayloadType::UnivariateMetrics | ArrowPayloadType::MultivariateMetrics => {
                filter_child_batch::<UInt16Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::MetricAttrs,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt16Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::ScopeAttrs,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt16Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::ResourceAttrs,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt16Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::SummaryDataPoints,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt32Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::SummaryDpAttrs,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt16Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::NumberDataPoints,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt32Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::NumberDpAttrs,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt32Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::NumberDpExemplars,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt32Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::NumberDpExemplarAttrs,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt16Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::HistogramDataPoints,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt32Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::HistogramDpAttrs,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt32Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::HistogramDpExemplars,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt32Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::HistogramDpExemplarAttrs,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt16Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::ExpHistogramDataPoints,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt32Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::ExpHistogramDpAttrs,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt32Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::ExpHistogramDpExemplars,
                    &mut id_bitmap,
                )?;
                filter_child_batch::<UInt32Type>(
                    otap_batch,
                    &mut output,
                    ArrowPayloadType::ExpHistogramDpExemplarAttrs,
                    &mut id_bitmap,
                )?;
            }
            signal_type => {
                return Err(Error::Format {
                    error: format!(
                        "signal type {signal_type:?} not yet supported by filter_otap_batch"
                    ),
                });
            }
        };
        Ok(output)
    })();
    pool.release(id_bitmap);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{
        Array, BooleanArray, DictionaryArray, Int16Array, Int32Array, StringArray, StringViewArray,
        UInt8Array,
    };
    use arrow::datatypes::{Int16Type, UInt16Type};
    use roaring::RoaringBitmap;
    use std::sync::Arc;

    fn regex(p: &str) -> Pattern {
        Pattern::Regex(Regex::new(p).unwrap())
    }

    /// Scenario: An id column long enough (>= ID_COLUMN_LENGTH_MIN_THRESHOLD)
    /// is matched against a small id set, which takes the per-id scalar
    /// comparison fast path. Covers an empty set (an exclude rule that matches
    /// nothing) and a single id, for both the u16 and u32 builders.
    /// Guarantees: The selection has no nulls: matching rows are true, all other
    /// rows are false. A null would survive the `not` applied by exclude rules
    /// and drop every non-matching record.
    #[test]
    fn test_build_id_filter_fast_path_has_no_nulls() {
        let len = ID_COLUMN_LENGTH_MIN_THRESHOLD + 100;
        let u16_col: ArrayRef = Arc::new(UInt16Array::from_iter_values((0..len).map(|i| i as u16)));
        let u32_col: ArrayRef = Arc::new(UInt32Array::from_iter_values((0..len).map(|i| i as u32)));

        for ids in [RoaringBitmap::new(), RoaringBitmap::from_iter([7u32])] {
            for out in [
                build_uint16_id_filter(&u16_col, &ids).unwrap(),
                build_uint32_id_filter(&u32_col, &ids).unwrap(),
            ] {
                assert_eq!(out.len(), len);
                assert_eq!(out.null_count(), 0, "ids={ids:?}");
                assert_eq!(out.true_count() as u64, ids.len(), "ids={ids:?}");
            }
        }
    }

    /// Scenario: An id column long enough to take the per-id scalar comparison
    /// fast path contains a null id, and is matched against an empty set and a
    /// single-id set, for both the u16 and u32 builders.
    /// Guarantees: The null id compares as null but is normalized to false, so the
    /// selection has no nulls; only the matching id's row is true.
    #[test]
    fn test_build_id_filter_fast_path_null_id_is_false() {
        let len = ID_COLUMN_LENGTH_MIN_THRESHOLD + 100;
        const NULL_ROW: usize = 3;
        const MATCH_ID: u32 = 7;
        let u16_col: ArrayRef = Arc::new(UInt16Array::from_iter(
            (0..len).map(|i| (i != NULL_ROW).then_some(i as u16)),
        ));
        let u32_col: ArrayRef = Arc::new(UInt32Array::from_iter(
            (0..len).map(|i| (i != NULL_ROW).then_some(i as u32)),
        ));
        assert_eq!(u16_col.null_count(), 1);
        assert_eq!(u32_col.null_count(), 1);

        for ids in [RoaringBitmap::new(), RoaringBitmap::from_iter([MATCH_ID])] {
            for out in [
                build_uint16_id_filter(&u16_col, &ids).unwrap(),
                build_uint32_id_filter(&u32_col, &ids).unwrap(),
            ] {
                assert_eq!(out.len(), len);
                assert_eq!(out.null_count(), 0, "ids={ids:?}");
                assert!(!out.value(NULL_ROW), "ids={ids:?}");
                assert_eq!(out.true_count() as u64, ids.len(), "ids={ids:?}");
                if !ids.is_empty() {
                    assert!(out.value(MATCH_ID as usize), "ids={ids:?}");
                }
            }
        }
    }

    /// Scenario: Selections on either side of the cutoff operate on sliced UInt8
    /// and UInt16 dictionaries with duplicates, a null slot storing a selected
    /// ID, and out-of-range null keys. ID collection sees these same rows.
    /// Guarantees: Both mask paths select the same valid IDs, inversion keeps
    /// nulls and misses, and ID collection ignores nulls even on selected rows.
    #[test]
    fn test_build_uint32_id_filter_sliced_dictionaries() {
        let len = 8_000;
        let values = UInt32Array::new(
            vec![999, 2, 2, 17, 900, 999].into(),
            Some(NullBuffer::from(vec![true, true, true, false, true, true])),
        );
        let values: ArrayRef = Arc::new(values.slice(1, 4));
        let slots: Vec<u8> = [3, 0, 1, 2, u8::MAX]
            .into_iter()
            .cycle()
            .take(len + 1)
            .collect();
        let valid = NullBuffer::from(
            slots
                .iter()
                .map(|&slot| slot != u8::MAX)
                .collect::<Vec<_>>(),
        );
        let wide_slots: Vec<u16> = slots.iter().copied().map(u16::from).collect();
        let narrow = DictionaryArray::<UInt8Type>::new(
            UInt8Array::new(slots.into(), Some(valid.clone())),
            values.clone(),
        );
        let wide = DictionaryArray::<UInt16Type>::new(
            UInt16Array::new(wide_slots.into(), Some(valid)),
            values,
        );
        let columns: [ArrayRef; 2] = [Arc::new(narrow.slice(1, len)), Arc::new(wide.slice(1, len))];
        let disjoint: RoaringBitmap = (1_000..1_399).collect();
        let expected = BooleanArray::from((0..len).map(|i| i % 5 < 2).collect::<Vec<_>>());

        for column in columns {
            for count in [399, 401] {
                let ids = (0..count).collect();
                let mask = build_uint32_id_filter(&column, &ids).unwrap();
                assert_eq!(mask, expected, "{count} selected IDs");
                assert_eq!(mask.null_count(), 0);
                let inverted = arrow::compute::not(&mask).unwrap();
                assert_eq!(inverted.null_count(), 0);
                assert_eq!(inverted.true_count(), len - expected.true_count());
            }

            let mask = build_uint32_id_filter(&column, &disjoint).unwrap();
            assert_eq!(mask.null_count(), 0);
            assert_eq!(mask.true_count(), 0);

            let collect_mask = BooleanArray::from((0..len).map(|i| i % 5 != 4).collect::<Vec<_>>());
            let IdSet::U32(collected) = get_ids(&column, &collect_mask).unwrap() else {
                panic!("UInt32 dictionary must yield UInt32 IDs");
            };
            assert_eq!(collected, RoaringBitmap::from_iter([2]));
        }
    }

    /// Scenario: A many-ID selection sees dictionaries outside the lookup's
    /// budget or supported key/value types, including an empty selection.
    /// Guarantees: Arrow's comparison still handles oversized dictionaries and
    /// other compatible key types, rejects wrong value types, and is not invoked
    /// for an empty selection.
    #[test]
    fn test_build_uint32_id_filter_dictionary_comparison_fallback() {
        let len = ID_COLUMN_LENGTH_MIN_THRESHOLD;
        let ids: RoaringBitmap = (0..64).collect();
        let oversized =
            UInt32Array::new(vec![2; len + 1].into(), Some(NullBuffer::new_null(len + 1)));
        let column: ArrayRef = Arc::new(DictionaryArray::<UInt16Type>::new(
            UInt16Array::from_value(0, len),
            Arc::new(oversized),
        ));
        let mask = build_uint32_id_filter(&column, &ids).unwrap();
        assert_eq!(mask.null_count(), 0);
        assert_eq!(mask.true_count(), 0);

        let signed_keys: ArrayRef = Arc::new(DictionaryArray::<Int16Type>::new(
            Int16Array::from_value(0, len),
            Arc::new(UInt32Array::from(vec![7])),
        ));
        assert_eq!(
            build_uint32_id_filter(&signed_keys, &ids)
                .unwrap()
                .true_count(),
            len
        );

        let wrong_values: ArrayRef = Arc::new(DictionaryArray::<UInt8Type>::new(
            UInt8Array::from_value(0, len),
            Arc::new(Int32Array::from(vec![7])),
        ));
        assert!(matches!(
            build_uint32_id_filter(&wrong_values, &ids),
            Err(Error::ColumnDataTypeMismatch {
                expect: DataType::UInt32,
                ..
            })
        ));
        let mask = build_uint32_id_filter(&wrong_values, &RoaringBitmap::new()).unwrap();
        assert_eq!(mask.null_count(), 0);
        assert_eq!(mask.true_count(), 0);
    }

    /// Scenario: a regex Pattern matched against a Utf8 array containing a null.
    /// Guarantees: non-null values report their match result and null inputs stay
    /// null (the caller is responsible for resolving nulls).
    #[test]
    fn test_pattern_matches_utf8_with_nulls() {
        let arr: ArrayRef = Arc::new(StringArray::from(vec![
            Some("an ERROR here"),
            None,
            Some("all good"),
        ]));
        let out = regex("(?i)error").matches(&arr).unwrap();
        assert_eq!(out, BooleanArray::from(vec![Some(true), None, Some(false)]));
    }

    /// Scenario: a regex Pattern matched against a Utf8View array.
    /// Guarantees: Utf8View haystacks are supported and produce per-element results.
    #[test]
    fn test_pattern_matches_utf8_view() {
        let arr: ArrayRef = Arc::new(StringViewArray::from(vec!["a@b.c", "nope"]));
        let out = regex("[a-z]+@[a-z.]+").matches(&arr).unwrap();
        assert_eq!(out, BooleanArray::from(vec![true, false]));
    }

    /// Scenario: an exact Pattern matched against a Utf8View array.
    /// Guarantees: exact matching supports Utf8View haystacks.
    #[test]
    fn test_pattern_matches_exact_utf8_view() {
        let arr: ArrayRef = Arc::new(StringViewArray::from(vec!["keep", "drop"]));
        let out = Pattern::Exact("keep".to_string()).matches(&arr).unwrap();
        assert_eq!(out, BooleanArray::from(vec![true, false]));
    }

    /// Scenario: a regex Pattern matched against a dictionary array with a null and
    /// a repeated key.
    /// Guarantees: the pattern is evaluated per distinct value and expanded through
    /// the keys, with nulls preserved.
    #[test]
    fn test_pattern_matches_dictionary() {
        let arr: ArrayRef = Arc::new(
            vec![Some("x"), Some("panic!"), None, Some("x")]
                .into_iter()
                .collect::<DictionaryArray<UInt16Type>>(),
        );
        let out = regex("panic").matches(&arr).unwrap();
        assert_eq!(
            out,
            BooleanArray::from(vec![Some(false), Some(true), None, Some(false)])
        );
    }

    /// Scenario: a regex Pattern matched against a sliced Utf8 array with nulls.
    /// Guarantees: the null buffer is read relative to the slice offset, so the
    /// result aligns with the sliced values.
    #[test]
    fn test_pattern_matches_sliced() {
        let full: ArrayRef = Arc::new(StringArray::from(vec![
            Some("skip"),
            Some("match me"),
            None,
            Some("no"),
        ]));
        let sliced = full.slice(1, 3);
        let out = regex("match").matches(&sliced).unwrap();
        assert_eq!(out, BooleanArray::from(vec![Some(true), None, Some(false)]));
    }

    /// Scenario: a Pattern matched against a non-string column.
    /// Guarantees: unsupported haystack types are rejected rather than panicking.
    #[test]
    fn test_pattern_matches_unsupported_type() {
        let arr: ArrayRef = Arc::new(UInt16Array::from(vec![1, 2, 3]));
        let err = regex("x").matches(&arr).unwrap_err();
        assert!(matches!(err, Error::UnsupportedStringColumnType { .. }));
    }

    /// Scenario: an Exact pattern and a Regex pattern matched against a Utf8 column
    /// with a null row.
    /// Guarantees: both exact and regex matching preserve the input null buffer,
    /// leaving null rows null for the caller to resolve.
    #[test]
    fn test_pattern_matches_preserves_nulls() {
        let arr: ArrayRef = Arc::new(StringArray::from(vec![Some("error"), None, Some("warn")]));

        let exact = Pattern::Exact("error".to_string()).matches(&arr).unwrap();
        assert_eq!(
            exact,
            BooleanArray::from(vec![Some(true), None, Some(false)])
        );

        let regex = regex("^w").matches(&arr).unwrap();
        assert_eq!(
            regex,
            BooleanArray::from(vec![Some(false), None, Some(true)])
        );
    }

    #[test]
    fn test_build_uint16_id_filter_basic() {
        // Test with basic filtering
        let id_column: Arc<dyn Array> = Arc::new(UInt16Array::from(vec![1, 2, 3, 4, 5]));
        let mut id_set = RoaringBitmap::new();
        _ = id_set.insert(2);
        _ = id_set.insert(4);

        let result = build_uint16_id_filter(&id_column, &id_set).unwrap();
        let expected = BooleanArray::from(vec![false, true, false, true, false]);

        assert_eq!(result, expected);
    }

    #[test]
    fn test_build_uint16_id_filter_with_nulls() {
        // Test with null values in the column
        let id_column: Arc<dyn Array> = Arc::new(UInt16Array::from(vec![
            Some(1),
            None,
            Some(3),
            None,
            Some(5),
        ]));
        let mut id_set = RoaringBitmap::new();
        _ = id_set.insert(1);
        _ = id_set.insert(3);
        _ = id_set.insert(5);

        let result = build_uint16_id_filter(&id_column, &id_set).unwrap();
        let expected = BooleanArray::from(vec![true, false, true, false, true]);

        assert_eq!(result, expected);
    }

    #[test]
    fn test_build_uint16_id_filter_all_nulls() {
        // Test with all null values
        let id_column: Arc<dyn Array> = Arc::new(UInt16Array::from(vec![None, None, None]));
        let mut id_set = RoaringBitmap::new();
        _ = id_set.insert(1);
        _ = id_set.insert(2);
        _ = id_set.insert(3);

        let result = build_uint16_id_filter(&id_column, &id_set).unwrap();
        let expected = BooleanArray::from(vec![false, false, false]);

        assert_eq!(result, expected);
    }

    #[test]
    fn test_build_uint16_id_filter_contiguous_runs() {
        // Test with contiguous runs of the same value
        let id_column: Arc<dyn Array> =
            Arc::new(UInt16Array::from(vec![1, 1, 1, 2, 2, 3, 3, 3, 3, 4]));
        let mut id_set = RoaringBitmap::new();
        _ = id_set.insert(1);
        _ = id_set.insert(3);

        let result = build_uint16_id_filter(&id_column, &id_set).unwrap();
        let expected = BooleanArray::from(vec![
            true, true, true, false, false, true, true, true, true, false,
        ]);

        assert_eq!(result, expected);
    }

    #[test]
    fn test_build_uint16_id_filter_contiguous_with_nulls() {
        // Test with contiguous runs including nulls
        let id_column: Arc<dyn Array> = Arc::new(UInt16Array::from(vec![
            Some(5),
            Some(5),
            None,
            None,
            Some(5),
            Some(10),
            Some(10),
        ]));
        let mut id_set = RoaringBitmap::new();
        _ = id_set.insert(5);

        let result = build_uint16_id_filter(&id_column, &id_set).unwrap();
        let expected = BooleanArray::from(vec![true, true, false, false, true, false, false]);

        assert_eq!(result, expected);
    }

    #[test]
    fn test_build_uint16_id_filter_empty_set() {
        // Test with empty id_set (should filter out everything)
        let id_column: Arc<dyn Array> = Arc::new(UInt16Array::from(vec![1, 2, 3, 4]));
        let id_set = RoaringBitmap::new();

        let result = build_uint16_id_filter(&id_column, &id_set).unwrap();
        let expected = BooleanArray::from(vec![false, false, false, false]);

        assert_eq!(result, expected);
    }

    #[test]
    fn test_build_uint16_id_filter_no_matches() {
        // Test where no IDs in column match the set
        let id_column: Arc<dyn Array> = Arc::new(UInt16Array::from(vec![1, 2, 3]));
        let mut id_set = RoaringBitmap::new();
        _ = id_set.insert(10);
        _ = id_set.insert(20);
        _ = id_set.insert(30);

        let result = build_uint16_id_filter(&id_column, &id_set).unwrap();
        let expected = BooleanArray::from(vec![false, false, false]);

        assert_eq!(result, expected);
    }

    #[test]
    fn test_build_uint16_id_filter_all_match() {
        // Test where all IDs match
        let id_column: Arc<dyn Array> = Arc::new(UInt16Array::from(vec![7, 8, 9]));
        let mut id_set = RoaringBitmap::new();
        _ = id_set.insert(7);
        _ = id_set.insert(8);
        _ = id_set.insert(9);

        let result = build_uint16_id_filter(&id_column, &id_set).unwrap();
        let expected = BooleanArray::from(vec![true, true, true]);

        assert_eq!(result, expected);
    }

    // --- IdBitmap tests ---

    #[test]
    fn test_id_bitmap_empty() {
        let bitmap = IdBitmap::new();
        assert!(bitmap.is_empty());
        assert_eq!(bitmap.len(), 0);
        assert!(!bitmap.contains(0));
        assert!(!bitmap.contains(100));
    }

    #[test]
    fn test_id_bitmap_insert_and_contains() {
        let mut bitmap = IdBitmap::new();
        bitmap.insert(0);
        bitmap.insert(5);
        bitmap.insert(63);
        bitmap.insert(64);
        bitmap.insert(1000);

        assert!(bitmap.contains(0));
        assert!(bitmap.contains(5));
        assert!(bitmap.contains(63));
        assert!(bitmap.contains(64));
        assert!(bitmap.contains(1000));

        assert!(!bitmap.contains(1));
        assert!(!bitmap.contains(62));
        assert!(!bitmap.contains(65));
        assert!(!bitmap.contains(999));

        assert_eq!(bitmap.len(), 5);
        assert!(!bitmap.is_empty());
    }

    #[test]
    fn test_id_bitmap_clear_and_reuse() {
        let mut bitmap = IdBitmap::new();
        bitmap.insert(10);
        bitmap.insert(20);
        assert_eq!(bitmap.len(), 2);

        bitmap.clear();
        assert!(bitmap.is_empty());
        assert!(!bitmap.contains(10));
        assert!(!bitmap.contains(20));

        // reuse after clear - allocation should still be there
        bitmap.insert(30);
        assert!(bitmap.contains(30));
        assert!(!bitmap.contains(10));
        assert_eq!(bitmap.len(), 1);
    }

    #[test]
    fn test_id_bitmap_populate() {
        let mut bitmap = IdBitmap::new();
        bitmap.populate([1u32, 3, 5, 7].into_iter());

        assert!(bitmap.contains(1));
        assert!(!bitmap.contains(2));
        assert!(bitmap.contains(3));
        assert!(!bitmap.contains(4));
        assert!(bitmap.contains(5));
        assert!(bitmap.contains(7));
        assert_eq!(bitmap.len(), 4);

        // repopulate with different values
        bitmap.populate([2u32, 4].into_iter());
        assert!(!bitmap.contains(1));
        assert!(bitmap.contains(2));
        assert!(!bitmap.contains(3));
        assert!(bitmap.contains(4));
        assert!(!bitmap.contains(5));
        assert_eq!(bitmap.len(), 2);
    }

    #[test]
    fn test_id_bitmap_contains_out_of_range() {
        let mut bitmap = IdBitmap::new();
        bitmap.insert(5);
        // ID well beyond the allocated range should return false, not panic
        assert!(!bitmap.contains(1_000_000));
    }

    #[test]
    fn test_id_bitmap_word_boundary() {
        // Test IDs right at word boundaries (multiples of 64)
        let mut bitmap = IdBitmap::new();
        for i in (0..256).step_by(64) {
            bitmap.insert(i);
        }
        for i in (0..256).step_by(64) {
            assert!(bitmap.contains(i), "expected {} to be present", i);
        }
        for i in (1..256).step_by(64) {
            assert!(!bitmap.contains(i), "expected {} to be absent", i);
        }
    }

    // --- build_native_selection_vec tests ---

    #[test]
    fn test_build_native_selection_vec_u16_basic() {
        let array = UInt16Array::from(vec![1, 2, 3, 4, 5]);
        let mut bitmap = IdBitmap::new();
        bitmap.populate([2u32, 4].into_iter());

        let result = build_native_selection_vec(&array, &bitmap);
        let expected = BooleanArray::from(vec![false, true, false, true, false]);
        assert_eq!(result, expected);
    }

    #[test]
    fn test_build_native_selection_vec_u16_with_nulls() {
        let array = UInt16Array::from(vec![Some(1), None, Some(3), None, Some(5)]);
        let mut bitmap = IdBitmap::new();
        bitmap.populate([1u32, 3, 5].into_iter());

        let result = build_native_selection_vec(&array, &bitmap);
        let expected = BooleanArray::from(vec![true, false, true, false, true]);
        assert_eq!(result, expected);
    }

    #[test]
    fn test_build_native_selection_vec_u32_basic() {
        let array = UInt32Array::from(vec![10, 20, 30, 40, 50]);
        let mut bitmap = IdBitmap::new();
        bitmap.populate([20u32, 30, 50].into_iter());

        let result = build_native_selection_vec(&array, &bitmap);
        let expected = BooleanArray::from(vec![false, true, true, false, true]);
        assert_eq!(result, expected);
    }

    #[test]
    fn test_build_native_selection_vec_empty_bitmap() {
        let array = UInt16Array::from(vec![1, 2, 3]);
        let bitmap = IdBitmap::new();

        let result = build_native_selection_vec(&array, &bitmap);
        let expected = BooleanArray::from(vec![false, false, false]);
        assert_eq!(result, expected);
    }

    #[test]
    fn test_build_native_selection_vec_all_match() {
        let array = UInt16Array::from(vec![7, 8, 9]);
        let mut bitmap = IdBitmap::new();
        bitmap.populate([7u32, 8, 9].into_iter());

        let result = build_native_selection_vec(&array, &bitmap);
        let expected = BooleanArray::from(vec![true, true, true]);
        assert_eq!(result, expected);
    }

    #[test]
    fn test_build_native_selection_vec_no_match() {
        let array = UInt16Array::from(vec![1, 2, 3]);
        let mut bitmap = IdBitmap::new();
        bitmap.populate([10u32, 20, 30].into_iter());

        let result = build_native_selection_vec(&array, &bitmap);
        let expected = BooleanArray::from(vec![false, false, false]);
        assert_eq!(result, expected);
    }

    #[test]
    fn test_build_native_selection_vec_contiguous_runs() {
        // Tests the segment batching optimization with contiguous selected/unselected runs
        let array = UInt16Array::from(vec![1, 1, 1, 2, 2, 2, 1, 1]);
        let mut bitmap = IdBitmap::new();
        bitmap.insert(1);

        let result = build_native_selection_vec(&array, &bitmap);
        let expected = BooleanArray::from(vec![true, true, true, false, false, false, true, true]);
        assert_eq!(result, expected);
    }

    // --- IdBitmap set operations tests ---

    fn bitmap_from(ids: &[u32]) -> IdBitmap {
        let mut bm = IdBitmap::new();
        for &id in ids {
            bm.insert(id);
        }
        bm
    }

    #[test]
    fn test_id_bitmap_union_with() {
        let mut a = bitmap_from(&[1, 2, 3]);
        let b = bitmap_from(&[3, 4, 5]);
        a.union_with(&b);

        for id in [1, 2, 3, 4, 5] {
            assert!(a.contains(id), "expected {} to be present", id);
        }
        assert!(!a.contains(0));
        assert!(!a.contains(6));
    }

    #[test]
    fn test_id_bitmap_union_with_extends() {
        // other is longer than self -- self should grow
        let mut a = bitmap_from(&[1]);
        let b = bitmap_from(&[1000]);
        a.union_with(&b);

        assert!(a.contains(1));
        assert!(a.contains(1000));
    }

    #[test]
    fn test_id_bitmap_intersect_with() {
        let mut a = bitmap_from(&[1, 2, 3, 4]);
        let b = bitmap_from(&[2, 4, 6]);
        a.intersect_with(&b);

        assert!(!a.contains(1));
        assert!(a.contains(2));
        assert!(!a.contains(3));
        assert!(a.contains(4));
        assert!(!a.contains(6));
    }

    #[test]
    fn test_id_bitmap_intersect_with_shorter_other() {
        // Words beyond other's length should be zeroed
        let mut a = bitmap_from(&[1, 1000]);
        let b = bitmap_from(&[1]);
        a.intersect_with(&b);

        assert!(a.contains(1));
        assert!(!a.contains(1000));
    }

    #[test]
    fn test_id_bitmap_difference_with() {
        let mut a = bitmap_from(&[1, 2, 3, 4]);
        let b = bitmap_from(&[2, 3, 5]);
        a.difference_with(&b);

        assert!(a.contains(1));
        assert!(!a.contains(2));
        assert!(!a.contains(3));
        assert!(a.contains(4));
        assert!(!a.contains(5));
    }

    #[test]
    fn test_id_bitmap_difference_with_shorter_other() {
        // Words beyond other's length should be unchanged
        let mut a = bitmap_from(&[1, 1000]);
        let b = bitmap_from(&[1]);
        a.difference_with(&b);

        assert!(!a.contains(1));
        assert!(a.contains(1000));
    }

    // --- IdBitmapPool tests ---

    #[test]
    fn test_id_bitmap_pool_acquire_release() {
        let mut pool = IdBitmapPool::new();

        // first acquire should create a new bitmap
        let mut bm = pool.acquire();
        assert!(bm.is_empty());

        // populate it
        bm.insert(42);
        assert!(bm.contains(42));

        // release it back
        pool.release(bm);

        // acquire again should return the same allocation, but cleared
        let bm2 = pool.acquire();
        assert!(bm2.is_empty());
        assert!(!bm2.contains(42));
        // the page allocation should still be present from the previous use
        assert!(!bm2.pages.is_empty());
        assert!(bm2.pages[0].is_some());
    }

    #[test]
    fn test_id_bitmap_pool_multiple() {
        let mut pool = IdBitmapPool::new();

        let bm1 = pool.acquire();
        let bm2 = pool.acquire();
        pool.release(bm1);
        pool.release(bm2);

        // should get two back
        let _ = pool.acquire();
        let _ = pool.acquire();
        // third should create a new one
        let bm3 = pool.acquire();
        assert!(bm3.is_empty());
    }

    // --- Paged bitmap tests ---

    #[test]
    fn test_id_bitmap_sparse_pages() {
        // Adversarial case: IDs in distant pages. Should only allocate 2 pages (16 KiB),
        // not the full 512 MiB a flat bitmap would require.
        let mut bitmap = IdBitmap::new();
        bitmap.insert(0);
        bitmap.insert(1);
        bitmap.insert(u32::MAX - 10);

        assert!(bitmap.contains(0));
        assert!(bitmap.contains(1));
        assert!(bitmap.contains(u32::MAX - 10));
        assert!(!bitmap.contains(2));
        assert!(!bitmap.contains(u32::MAX));
        assert_eq!(bitmap.len(), 3);

        // Only 2 pages should be allocated (page 0 and page 65535)
        let allocated_pages = bitmap.pages.iter().filter(|p| p.is_some()).count();
        assert_eq!(allocated_pages, 2);
    }

    #[test]
    fn test_id_bitmap_paged_clear_preserves_pages() {
        let mut bitmap = IdBitmap::new();
        bitmap.insert(0);
        bitmap.insert(100_000); // page 1

        assert_eq!(bitmap.pages.iter().filter(|p| p.is_some()).count(), 2);

        bitmap.clear();
        assert!(bitmap.is_empty());
        // Pages should still be allocated
        assert_eq!(bitmap.pages.iter().filter(|p| p.is_some()).count(), 2);

        // Reuse should work
        bitmap.insert(0);
        assert!(bitmap.contains(0));
        assert!(!bitmap.contains(100_000));
    }

    #[test]
    fn test_id_bitmap_paged_set_operations_different_pages() {
        // union across different pages
        let mut a = bitmap_from(&[0, 1]);
        let b = bitmap_from(&[100_000, 100_001]); // page 1
        a.union_with(&b);

        assert!(a.contains(0));
        assert!(a.contains(1));
        assert!(a.contains(100_000));
        assert!(a.contains(100_001));

        // intersect: only page 0 has IDs in both
        let mut c = bitmap_from(&[0, 1, 100_000]);
        let d = bitmap_from(&[0, 1]);
        c.intersect_with(&d);

        assert!(c.contains(0));
        assert!(c.contains(1));
        assert!(!c.contains(100_000)); // zeroed because d has no page 1

        // difference across pages
        let mut e = bitmap_from(&[0, 1, 100_000]);
        let f = bitmap_from(&[1, 100_000]);
        e.difference_with(&f);

        assert!(e.contains(0));
        assert!(!e.contains(1));
        assert!(!e.contains(100_000));
    }

    #[test]
    fn test_id_bitmap_paged_equality() {
        // Two bitmaps with same logical content but different page structures should be equal
        let a = bitmap_from(&[1, 2, 3]);
        let b = bitmap_from(&[1, 2, 3]);
        assert_eq!(a, b);

        // Empty bitmap with allocated pages should equal a fresh empty bitmap
        let mut c = IdBitmap::new();
        c.insert(42);
        c.clear();
        let d = IdBitmap::new();
        assert_eq!(c, d);
    }

    #[test]
    fn test_id_bitmap_page_eviction_after_threshold() {
        let mut bitmap = IdBitmap::new();

        // Use page 0 and page 1
        bitmap.insert(0);
        bitmap.insert(100_000); // page 1
        assert_eq!(bitmap.pages.iter().filter(|p| p.is_some()).count(), 2);

        // Clear repeatedly, only using page 0 each time. Page 1 should survive for
        // PAGE_EVICTION_THRESHOLD cycles, then be evicted.
        for i in 0..ID_BITMAP_PAGE_EVICTION_THRESHOLD {
            bitmap.clear();
            bitmap.insert(0); // keep page 0 alive
            assert!(
                bitmap.pages.get(1).is_some_and(|p| p.is_some()),
                "page 1 should still be allocated at cycle {i}"
            );
        }

        // One more clear should evict page 1 (it's now threshold+1 cycles old)
        bitmap.clear();
        bitmap.insert(0);
        // Page 1 should be evicted (either None or the slot is gone)
        let page_1_exists = bitmap.pages.get(1).is_some_and(|p| p.is_some());
        assert!(
            !page_1_exists,
            "page 1 should have been evicted after {} idle cycles",
            ID_BITMAP_PAGE_EVICTION_THRESHOLD + 1
        );

        // Page 0 should still be present
        assert!(bitmap.contains(0));
    }

    #[test]
    fn test_id_bitmap_page_eviction_does_not_evict_recently_used() {
        let mut bitmap = IdBitmap::new();

        // Alternate between page 0 and page 1 every other cycle
        for _ in 0..50 {
            bitmap.clear();
            bitmap.insert(0); // page 0

            bitmap.clear();
            bitmap.insert(100_000); // page 1
        }

        // Both pages should still be allocated because neither goes more than
        // 1 cycle unused, well within the eviction threshold
        assert!(bitmap.pages[0].is_some());
        assert!(bitmap.pages[1].is_some());
    }

    #[test]
    fn test_id_bitmap_trailing_none_trimmed() {
        let mut bitmap = IdBitmap::new();

        // Allocate a page at a high index
        bitmap.insert(200_000); // page 3
        assert!(bitmap.pages.len() >= 4);

        // Clear enough times to evict the page
        for _ in 0..=ID_BITMAP_PAGE_EVICTION_THRESHOLD + 1 {
            bitmap.clear();
        }

        // The pages vec should have been trimmed -- no trailing None slots
        assert!(
            bitmap.pages.is_empty() || bitmap.pages.last().unwrap().is_some(),
            "trailing None slots should be trimmed"
        );
    }

    // --- IdBitmapIter tests ---

    #[test]
    fn test_id_bitmap_iter_empty() {
        let bitmap = IdBitmap::new();
        assert_eq!(bitmap.iter().count(), 0);
    }

    #[test]
    fn test_id_bitmap_iter_single_id() {
        let mut bitmap = IdBitmap::new();
        bitmap.insert(42);
        let ids: Vec<u32> = bitmap.iter().collect();
        assert_eq!(ids, vec![42]);
    }

    #[test]
    fn test_id_bitmap_iter_multiple_ids() {
        let bitmap = bitmap_from(&[5, 1, 100, 3, 64]);
        let mut ids: Vec<u32> = bitmap.iter().collect();
        ids.sort();
        assert_eq!(ids, vec![1, 3, 5, 64, 100]);
    }

    #[test]
    fn test_id_bitmap_iter_word_boundaries() {
        // Test IDs at word boundaries (multiples of 64)
        let bitmap = bitmap_from(&[0, 63, 64, 127, 128]);
        let ids: Vec<u32> = bitmap.iter().collect();
        assert_eq!(ids, vec![0, 63, 64, 127, 128]);
    }

    #[test]
    fn test_id_bitmap_iter_multiple_pages() {
        let bitmap = bitmap_from(&[0, 1, 100_000, 100_001]);
        let ids: Vec<u32> = bitmap.iter().collect();
        // Page 0 IDs come first, then page 1 IDs
        assert_eq!(ids, vec![0, 1, 100_000, 100_001]);
    }

    #[test]
    fn test_id_bitmap_iter_sparse_pages() {
        // IDs in distant pages
        let bitmap = bitmap_from(&[0, u32::MAX - 10]);
        let ids: Vec<u32> = bitmap.iter().collect();
        assert_eq!(ids, vec![0, u32::MAX - 10]);
    }

    #[test]
    fn test_id_bitmap_iter_count_matches_len() {
        let bitmap = bitmap_from(&[1, 2, 3, 100, 200, 300, 1000]);
        assert_eq!(bitmap.iter().count() as u64, bitmap.len());
    }

    #[test]
    fn test_id_bitmap_iter_cleared_bitmap() {
        let mut bitmap = bitmap_from(&[1, 2, 3]);
        bitmap.clear();
        assert_eq!(bitmap.iter().count(), 0);
    }
}
