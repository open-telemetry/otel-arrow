// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! various types & helper functions for decoding serialized protobuf data

use std::cell::Cell;
use std::marker::PhantomData;
use std::num::NonZeroUsize;
use std::rc::Rc;

use crate::error::Error;
use crate::proto::consts::wire_types;

/// Validates the wire framing of one protobuf message without decoding nested messages.
pub(super) fn validate_message_wire_format(buf: &[u8]) -> Result<(), Error> {
    let mut pos = 0;
    while pos < buf.len() {
        let (tag, next) = read_varint(buf, pos).ok_or(Error::InvalidProtobufWireFormat)?;
        if tag > u64::from(u32::MAX) {
            return Err(Error::InvalidProtobufWireFormat);
        }
        let field_num = tag >> 3;
        let wire_type = tag & 7;
        if field_num == 0 {
            return Err(Error::InvalidProtobufWireFormat);
        }
        pos = match wire_type {
            wire_types::VARINT => {
                let (_, next) = read_varint(buf, next).ok_or(Error::InvalidProtobufWireFormat)?;
                next
            }
            wire_types::LEN => {
                let (len, next) = read_varint(buf, next).ok_or(Error::InvalidProtobufWireFormat)?;
                let end = next
                    .checked_add(
                        usize::try_from(len).map_err(|_| Error::InvalidProtobufWireFormat)?,
                    )
                    .ok_or(Error::InvalidProtobufWireFormat)?;
                if end > buf.len() {
                    return Err(Error::InvalidProtobufWireFormat);
                }
                end
            }
            wire_types::FIXED64 => checked_fixed_end(next, 8, buf.len())?,
            wire_types::FIXED32 => checked_fixed_end(next, 4, buf.len())?,
            _ => return Err(Error::InvalidProtobufWireFormat),
        };
    }
    Ok(())
}

fn checked_fixed_end(start: usize, width: usize, buffer_len: usize) -> Result<usize, Error> {
    let end = start
        .checked_add(width)
        .ok_or(Error::InvalidProtobufWireFormat)?;
    if end > buffer_len {
        return Err(Error::InvalidProtobufWireFormat);
    }
    Ok(end)
}

/// Clones the parser, sharing the underlying buffer and interior-mutability state.
/// The cloned instance will share offsets and position with the original.
impl<T: FieldRanges> Clone for ProtoBytesParser<'_, T> {
    fn clone(&self) -> Self {
        Self {
            buf: self.buf,
            state: self.state.clone(),
        }
    }
}
/// `FieldRanges` defines the interface used by a protobuf parser to record and retrieve
/// field offsets within a serialized message buffer.
///
/// This trait is typically implemented for specific protobuf message types and used by a
/// parser like `ProtoBytesParser`, which scans the buffer once and calls `set_field_offset`
/// as fields are encountered. Later, accessors (e.g., view structs) call `get_field_offset`
/// or `get_repeated_field_offset` to retrieve the byte ranges corresponding to particular
/// fields.
///
/// Implementations of this trait are expected to use interior mutability (e.g., `Cell`)
/// so that parsing can occur even when the parser is accessed via a shared reference.
/// This makes it possible to lazily parse fields on-demand, without requiring full
/// up-front decoding.
///
/// For best performance, implementations should try to be light weight and avoid heap allocations
/// if possible.
pub trait FieldRanges {
    /// Creates a new, empty instance of this `FieldOffsets` implementation.
    fn new() -> Self;

    /// Returns the offset of the given scalar field number, if known.
    fn get_field_range(&self, field_num: u64) -> Option<(usize, usize)>;

    /// Records the offset of a field that was encountered during parsing.
    ///
    /// Called by the parser as it scans the buffer. The implementation may
    /// choose to store only the first offset for repeated fields, or all offsets.
    fn set_field_range(&self, field_num: u64, wire_type: u64, start: usize, end: usize);
}

/// helper convert an Option of `NonZeroRange` into an `Option<(usize, usize)>` to adapt internal
/// range to expected return type in `FieldOffset`
#[inline]
#[must_use]
pub fn from_option_nonzero_range_to_primitive(
    range: Option<(NonZeroUsize, NonZeroUsize)>,
) -> Option<(usize, usize)> {
    range.map(|(start, end)| (start.get(), end.get()))
}

/// helper to convert the arguments of in the `FieldOffset` function into the internal type used
/// by many of it's impls.
#[inline]
#[must_use]
pub fn to_nonzero_range(start: usize, end: usize) -> Option<(NonZeroUsize, NonZeroUsize)> {
    Some((NonZeroUsize::new(start)?, NonZeroUsize::new(end)?))
}

/// `ProtoBytesParser` is a generic struct that encapsulates the logic for iterating through
/// a buffer containing a serialized protobuf message, identifying the offsets of its fields.
/// The intention is that we'll only need to pass over the buffer once, regardless of in which
/// order the fields are accessed.
///
/// Typically, an instance of this type is embedded within a higher-level type that implements
/// one of the pdata view traits. The buffer is parsed lazily as fields are accessed via the
/// view's methods.
///
/// This type collaborates with an implementation of the `FieldRanges` trait -- often specific
/// to the message being parsed -- by recording the offsets of fields as they are encountered,
/// and using these offsets to return byte slices for requested fields.
///
/// # Notes
/// - Multiple `ProtoBytesParser` instances may reference the same buffer. For example, a buffer
///   containing a `LogRecord` message may be shared by both a `LogsView` and an iterator over
///   the `LogRecord`'s attributes.
/// - Parsing may need to occur even when the container of this parser is accessed via a
///   shared or immutable reference. For example, view methods like `LogDataView::severity_text()`
///   might take `&self`, but parsing requires updating offsets.
///
/// To support these patterns, this type uses interior mutability for shared position and
/// field offset state. As such this type is clearly not `Send`.
///
pub struct ProtoBytesParser<'a, T: FieldRanges> {
    /// buffer containing the serialized proto message being parsed
    buf: &'a [u8],

    /// Shared parsing position and field ranges.
    state: Rc<ParserState<T>>,
}

struct ParserState<T> {
    pos: Cell<usize>,
    field_ranges: T,
}

impl<'a, T> ProtoBytesParser<'a, T>
where
    T: FieldRanges,
{
    /// Create a new instance of `ProtoBytesParser`
    #[must_use]
    pub fn new(buf: &'a [u8]) -> Self {
        Self {
            buf,
            state: Rc::new(ParserState {
                pos: Cell::new(0),
                field_ranges: T::new(),
            }),
        }
    }

    /// Returns the buffer containing the serialized proto message being parsed.
    #[must_use]
    pub fn buf(&self) -> &'a [u8] {
        self.buf
    }

    /// Advances the parser to the specified scalar field and returns its value as a byte slice,
    /// if found. Parsing proceeds from the current position in the buffer.
    #[inline]
    #[must_use]
    pub fn advance_to_find_field(&self, field_num: u64) -> Option<&'a [u8]> {
        // Check if the field offset is already cached before entering the parsing loop
        if let Some((start, end)) = self.state.field_ranges.get_field_range(field_num) {
            return Some(&self.buf[start..end]);
        }

        // Field offset is not yet known, so we need to parse the buffer
        // This loop advances parsing by one field each iteration until either the field is found
        // or the end of the buffer is reached.
        loop {
            let pos = self.state.pos.get();
            if pos >= self.buf.len() {
                // end of buffer reached, field not found
                break;
            }

            // parse tag & advance
            let (tag, next_pos) = read_varint(self.buf, pos)?;
            let field = tag >> 3;
            let wire_type = tag & 7;

            let (start, end) = field_value_range(self.buf, wire_type, next_pos)?;
            self.state.pos.set(end);

            // save the offset of the field we've encountered
            self.state
                .field_ranges
                .set_field_range(field, wire_type, start, end);

            // Check if this is the field we're looking for
            if field == field_num {
                return Some(&self.buf[start..end]);
            }
        }

        None
    }

    /// Advances the parser to find one of the fields specified in the `field_nums` argument.
    /// If found, it returns the byte slice containing the value for this field and the
    /// field number as a tuple.
    ///
    /// Protobuf oneof semantics are "last one wins": when more than one member of the oneof
    /// appears on the wire, the last occurrence in wire order is the effective value. To honor
    /// this we scan the whole message so the cached range for the oneof reflects the final
    /// occurrence (the `FieldRanges` implementations for oneof fields overwrite on each
    /// occurrence), then return whichever member the cache actually holds.
    #[must_use]
    pub fn advance_to_find_oneof(&self, field_nums: &[u64]) -> Option<(&'a [u8], u64)> {
        // Drive parsing to the end of the buffer so every occurrence of the oneof has been
        // observed. This guarantees the cached range is the wire-order last occurrence rather
        // than the first one encountered or the first candidate in `field_nums`. Stop at the
        // first malformed field so a valid prefix is still returned.
        while self.state.pos.get() < self.buf.len() {
            let pos = self.state.pos.get();

            let Some((tag, next_pos)) = read_varint(self.buf, pos) else {
                break;
            };
            let field = tag >> 3;
            let wire_type = tag & 7;

            let Some((start, end)) = field_value_range(self.buf, wire_type, next_pos) else {
                break;
            };
            self.state.pos.set(end);

            self.state
                .field_ranges
                .set_field_range(field, wire_type, start, end);
        }

        // Among the candidate members, the cache holds at most one (they share storage in the
        // `FieldRanges` implementation), and it is the last occurrence seen during the scan.
        for field_num in field_nums {
            if let Some((start, end)) = self.state.field_ranges.get_field_range(*field_num) {
                return Some((&self.buf[start..end], *field_num));
            }
        }

        None
    }
}

/// A position within a merged parse: a linear walk over the sub-fields of every occurrence of a
/// single outer field within a buffer.
///
/// This is a plain value (no interior mutability) so it can be either shared behind a `Cell`
/// (for the scalar "parse once, resume later" path) or held locally by a repeated-field iterator
/// (so a fresh iterator always restarts from the beginning, independent of other accessors).
#[derive(Clone, Copy, Default)]
struct MergedCursor {
    /// Absolute position in the buffer of the next sub-field byte to parse.
    pos: usize,

    /// Absolute end of the occurrence body currently being parsed. `0` means "not yet positioned
    /// inside an occurrence"; when `pos` reaches it the walk hops to the next occurrence.
    occurrence_end: usize,

    /// Absolute position from which to resume scanning the buffer for the next occurrence of the
    /// outer field, so occurrences are found without rescanning from the start.
    outer_scan_pos: usize,
}

impl MergedCursor {
    /// Parse the next sub-field of the merged occurrence stream, recording its range in
    /// `field_ranges`. Returns `(field_num, wire_type, start, end)`, or `None` at the end of
    /// every occurrence. The cursor is advanced in place.
    fn advance_one<T: FieldRanges>(
        &mut self,
        buf: &[u8],
        outer_field: u64,
        field_ranges: &T,
        record_ranges: bool,
    ) -> Option<(u64, u64, usize, usize)> {
        loop {
            if self.occurrence_end == 0 || self.pos >= self.occurrence_end {
                // Current occurrence exhausted (or not yet positioned). Find the next occurrence
                // of the outer field, scanning from where the outer scan left off.
                match self.next_occurrence(buf, outer_field) {
                    Some((body_start, body_end)) => {
                        self.pos = body_start;
                        self.occurrence_end = body_end;
                        continue;
                    }
                    None => return None,
                }
            }

            let (tag, next_pos) = read_varint(buf, self.pos)?;
            let field = tag >> 3;
            let wire_type = tag & 7;
            let (start, end) = field_value_range(buf, wire_type, next_pos)?;

            if end > self.occurrence_end {
                // Malformed: a sub-field runs past the occurrence body. Treat the occurrence as
                // exhausted so we move on rather than reading foreign bytes.
                self.pos = self.occurrence_end;
                continue;
            }

            self.pos = end;
            if record_ranges {
                field_ranges.set_field_range(field, wire_type, start, end);
            }

            return Some((field, wire_type, start, end));
        }
    }

    /// Find the body range `(start, end)` of the next occurrence of `outer_field` at or after
    /// `self.outer_scan_pos`, advancing `self.outer_scan_pos` past it. Returns `None` when no
    /// further occurrence exists.
    fn next_occurrence(&mut self, buf: &[u8], outer_field: u64) -> Option<(usize, usize)> {
        let mut pos = self.outer_scan_pos;
        while pos < buf.len() {
            let (tag, next_pos) = read_varint(buf, pos)?;
            let field = tag >> 3;
            let wire_type = tag & 7;
            let (start, end) = field_value_range(buf, wire_type, next_pos)?;
            pos = end;

            if field == outer_field && wire_type == wire_types::LEN {
                self.outer_scan_pos = end;
                return Some((start, end));
            }
        }

        self.outer_scan_pos = buf.len();
        None
    }

    /// Returns true if `self` has advanced strictly further through the stream than `other`,
    /// so a shared cursor should be moved forward to it (never backward).
    fn is_ahead_of(&self, other: &MergedCursor) -> bool {
        self.outer_scan_pos > other.outer_scan_pos
            || (self.outer_scan_pos == other.outer_scan_pos && self.pos > other.pos)
    }
}

/// Shared scalar-parse state for a [`MergedFieldParser`].
struct MergedParserState<T> {
    /// Cursor for the shared scalar walk. Singular scalars are read by driving this to the end
    /// of the stream, so the cache settles on the last occurrence that set each one.
    scalar_cursor: Cell<MergedCursor>,

    /// Set once the shared scalar walk has reached the end of every occurrence. Only then can a
    /// singular scalar's cached range be trusted as the merged (last-set) value, because an
    /// earlier occurrence may be overwritten by a later one.
    sealed: Cell<bool>,

    /// Field ranges hold absolute offsets into the buffer.
    field_ranges: T,
}

/// `MergedFieldParser` parses the sub-fields of every occurrence of a single length-delimited
/// outer field (a metric "data" oneof variant) within a Metric buffer, presenting them as one
/// logical stream of fields that share a single [`FieldRanges`] cache.
///
/// Protobuf merge semantics require that repeated occurrences of the winning oneof variant are
/// merged: their repeated `data_points` are concatenated and their singular scalar sub-fields
/// take the value from the last occurrence that sets one. To honor this while preserving the
/// "parse once, in any access order" property of [`ProtoBytesParser`], all accessors of a
/// variant view share one `MergedFieldParser`:
///
/// - Reading a singular scalar drives a shared cursor forward -- across occurrence boundaries if
///   needed -- recording every sub-field it passes (so sibling scalars are discovered along the
///   way), overwriting the scalar's cached range on each occurrence, and stopping only at the end
///   of the stream. At that point the parse is "sealed" and the cached range is the merged
///   last-set value, so a later read of any scalar already discovered is O(1).
/// - Iterating the repeated `data_points` field via [`MergedRepeatedFieldIter`] uses its own
///   local cursor (so each call restarts from the first data point) while pushing the shared
///   scalar cursor forward as it goes. A partial data-point walk therefore lets a subsequent
///   scalar read resume from the furthest point already reached rather than rescanning it.
///
/// The parser performs no heap allocation; all shared state lives behind `Cell`s.
pub struct MergedFieldParser<'a, T: FieldRanges> {
    /// The whole Metric buffer (not a single occurrence body).
    buf: &'a [u8],

    /// Field number of the winning "data" oneof variant whose occurrences are merged.
    outer_field: u64,

    /// Buffer offset of the first tag in the wire-order final run of `outer_field`.
    merge_scan_start: usize,

    /// Shared scalar cursor, seal flag and field ranges.
    state: Rc<MergedParserState<T>>,
}

impl<'a, T> MergedFieldParser<'a, T>
where
    T: FieldRanges,
{
    /// Create a new merged parser over the occurrences of `outer_field` within `buf`.
    ///
    /// `merge_scan_start` is the absolute buffer offset of the first occurrence in the final
    /// contiguous run of `outer_field`; earlier occurrences discarded by a oneof variant switch
    /// are skipped.
    #[must_use]
    pub fn new(buf: &'a [u8], outer_field: u64, merge_scan_start: usize) -> Self {
        let scalar_cursor = MergedCursor {
            outer_scan_pos: merge_scan_start,
            ..Default::default()
        };
        Self {
            buf,
            outer_field,
            merge_scan_start,
            state: Rc::new(MergedParserState {
                scalar_cursor: Cell::new(scalar_cursor),
                sealed: Cell::new(false),
                field_ranges: T::new(),
            }),
        }
    }

    /// Advance the shared scalar cursor by one sub-field, recording its range. Returns whether a
    /// field was parsed (`false` at end of stream).
    fn advance_scalar_cursor(&self) -> bool {
        let mut cursor = self.state.scalar_cursor.get();
        let advanced = cursor
            .advance_one(self.buf, self.outer_field, &self.state.field_ranges, true)
            .is_some();
        self.state.scalar_cursor.set(cursor);
        advanced
    }

    /// Advance to a singular scalar sub-field and return its value as a byte slice, applying
    /// merge semantics across occurrences.
    ///
    /// If the parse is already sealed, the cached range (the last-set value) is returned
    /// immediately. Otherwise the shared cursor is driven to the end of the merged stream --
    /// recording every sibling field it passes and overwriting the scalar on each occurrence --
    /// so that on return the cache holds the wire-order last value. If a prior data-point walk
    /// already advanced the shared cursor, this resumes from there rather than restarting.
    #[must_use]
    pub fn advance_to_find_field(&self, field_num: u64) -> Option<&'a [u8]> {
        while !self.state.sealed.get() {
            if !self.advance_scalar_cursor() {
                self.state.sealed.set(true);
                break;
            }
        }

        let (start, end) = self.state.field_ranges.get_field_range(field_num)?;
        Some(&self.buf[start..end])
    }

    /// Returns an iterator over the body slices of the repeated `field_num` field across all
    /// occurrences of the outer field. The iterator keeps its own cursor so each call restarts
    /// from the first data point, while sharing this parser's field-range cache and pushing its
    /// shared scalar cursor forward as it advances.
    #[must_use]
    pub fn repeated_field_iter(&self, field_num: u64) -> MergedRepeatedFieldIter<'a, T> {
        MergedRepeatedFieldIter {
            buf: self.buf,
            outer_field: self.outer_field,
            state: self.state.clone(),
            field_num,
            cursor: MergedCursor {
                outer_scan_pos: self.merge_scan_start,
                ..Default::default()
            },
        }
    }
}

/// Iterator over the body slices of a repeated sub-field, concatenated across every occurrence of
/// the outer field.
///
/// It walks with its own local [`MergedCursor`] (so constructing a fresh iterator always restarts
/// from the first data point, independent of other accessors), but records the fields it passes
/// in the shared [`FieldRanges`] cache and pushes the parser's shared scalar cursor forward. A
/// partial walk therefore lets a later scalar read resume from the furthest point reached.
pub struct MergedRepeatedFieldIter<'a, T: FieldRanges> {
    buf: &'a [u8],
    outer_field: u64,
    state: Rc<MergedParserState<T>>,
    field_num: u64,
    cursor: MergedCursor,
}

impl<'a, T> Iterator for MergedRepeatedFieldIter<'a, T>
where
    T: FieldRanges,
{
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let record_ranges = !self.state.sealed.get()
                || self.cursor.is_ahead_of(&self.state.scalar_cursor.get());
            let parsed = self.cursor.advance_one(
                self.buf,
                self.outer_field,
                &self.state.field_ranges,
                record_ranges,
            );

            // Push the shared scalar cursor forward so a later scalar read can resume from here.
            if self.cursor.is_ahead_of(&self.state.scalar_cursor.get()) {
                self.state.scalar_cursor.set(self.cursor);
            }

            let (field, wire_type, start, end) = parsed?;
            if field == self.field_num && wire_type == wire_types::LEN {
                return Some(&self.buf[start..end]);
            }
        }
    }
}

/// return the range of the positions in the byte slice containing values. The range is determined
/// from the wire type. Returns `None` for truncated/invalid fields (out-of-range
/// LEN payloads or fixed-width fields with too few bytes remaining) and for
/// unknown wire types, so callers can treat malformed input as an absent field
/// rather than producing an out-of-bounds range.
#[inline]
pub(crate) fn field_value_range(buf: &[u8], wire_type: u64, pos: usize) -> Option<(usize, usize)> {
    let range = match wire_type {
        wire_types::VARINT => {
            // /// TODO this could maybe be read_variant bytes for faster perf
            let (_, p) = read_varint(buf, pos)?;
            (pos, p)
        }

        wire_types::LEN => {
            let (slice, end) = read_len_delim(buf, pos)?;
            (end - slice.len(), end)
        }
        wire_types::FIXED64 => {
            let (_, end) = read_fixed64(buf, pos)?;
            (pos, end)
        }
        wire_types::FIXED32 => {
            let (_, end) = read_fixed32(buf, pos)?;
            (pos, end)
        }
        _ => return None,
    };

    Some(range)
}

/// Returns the buffer offset of the first tag in the wire-order final run of `winning_field`.
///
/// When a metric's "data" oneof switches variant and later returns to the original member, only
/// occurrences in the final contiguous run of the winning field are merged; earlier occurrences
/// are discarded per protobuf oneof semantics.
pub(crate) fn metric_data_oneof_merge_start(
    buf: &[u8],
    winning_field: u64,
    data_fields: &[u64],
) -> usize {
    let mut occurrences: Vec<(u64, usize)> = Vec::new();
    let mut pos = 0;
    while pos < buf.len() {
        let tag_start = pos;
        let Some((tag, next_pos)) = read_varint(buf, pos) else {
            break;
        };
        let field = tag >> 3;
        let wire_type = tag & 7;
        let Some((_, end)) = field_value_range(buf, wire_type, next_pos) else {
            break;
        };
        pos = end;
        if wire_type == wire_types::LEN && data_fields.contains(&field) {
            occurrences.push((field, tag_start));
        }
    }

    let Some((_, mut final_run_start)) = occurrences.last().copied() else {
        return 0;
    };

    for &(field, tag_start) in occurrences.iter().rev() {
        if field == winning_field {
            final_run_start = tag_start;
        } else {
            break;
        }
    }

    final_run_start
}

/// `RepeatedFieldProtoBytesParser` is an iterator over byte slices for some field (represented by
/// `field_num` member). It parses the protobuf serialized message as it produces slices of the
/// underlying buffer, and keeps track of the ranges for other field types it encounters.
///
/// Typically an instance of this type is embedded within an adapter iterator that yields view
/// implementations for a repeated field.
pub struct RepeatedFieldProtoBytesParser<'a, T: FieldRanges> {
    /// buffer containing the serialized proto message being parsed
    buf: &'a [u8],

    /// Shared parsing position and field ranges.
    state: Rc<ParserState<T>>,

    field_num: u64,
    expected_wire_type: u64,

    /// pointer to the next range (containing the serialized message) that the iterator will yield
    /// when `next` invoked
    next_range: Option<(usize, usize)>,

    values_exhausted: bool,
}

impl<'a, T> RepeatedFieldProtoBytesParser<'a, T>
where
    T: FieldRanges,
{
    /// Create a new instance of `RepeatedFieldProtoBytesParser` with the same buffer and parser
    /// state as the passed `ProtoByteParser` that will implement iterator for the given field
    #[must_use]
    pub fn from_byte_parser(
        other: &ProtoBytesParser<'a, T>,
        field_num: u64,
        expected_wire_type: u64,
    ) -> Self {
        Self {
            buf: other.buf,
            state: other.state.clone(),
            field_num,
            expected_wire_type,
            next_range: None,
            values_exhausted: false,
        }
    }
}

impl<'a, T> Iterator for RepeatedFieldProtoBytesParser<'a, T>
where
    T: FieldRanges,
{
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        if self.values_exhausted {
            return None;
        }

        // initialize first range
        while self.next_range.is_none() {
            // try to get the field offset if it is known
            let range = self.state.field_ranges.get_field_range(self.field_num);

            match range {
                Some(range) => self.next_range = Some(range),
                None => {
                    // advance
                    let pos = self.state.pos.get();
                    if pos >= self.buf.len() {
                        // end of buffer, field not found
                        return None;
                    }

                    let (tag, next_pos) = read_varint(self.buf, pos)?;
                    let field = tag >> 3;
                    let wire_type = tag & 7;

                    let (start, end) = field_value_range(self.buf, wire_type, next_pos)?;

                    // save the offset of the field we've encountered
                    self.state
                        .field_ranges
                        .set_field_range(field, wire_type, start, end);

                    self.state.pos.set(end)
                }
            }
        }

        let mut range = self
            .next_range
            .expect("iter position should be initialized");

        // this is the return value
        let slice = &self.buf[range.0..range.1];

        // advance until until either we've found the next repeated value, or the end is reached
        loop {
            // if we're at end of buffer, stop iterating
            if range.0 >= self.buf.len() || range.1 >= self.buf.len() {
                self.values_exhausted = true;
                break;
            }

            let (tag, next_pos) = read_varint(self.buf, range.1)?;
            let field = tag >> 3;
            let wire_type = tag & 7;
            range = field_value_range(self.buf, wire_type, next_pos)?;

            if field == self.field_num && wire_type == self.expected_wire_type {
                break;
            }

            // save the offset of the field we've encountered
            self.state
                .field_ranges
                .set_field_range(field, wire_type, range.0, range.1);
        }

        // update pointers for continued parsing
        self.state.pos.set(range.1);
        self.next_range = Some(range);

        Some(slice)
    }
}

/// This is a helper trait for adapting iterators of primitive fields using the packed encoding
/// so that they can be used generically in [`RepeatedPrimitiveIter`]
trait PackedIter<'a> {
    type DecodedValue;

    fn new(buffer: &'a [u8]) -> Self;

    fn decode_value(slice: &[u8]) -> Option<Self::DecodedValue>;
}

/// Iterator for producing elements whose type is a repeated primitive where that primitive
/// can be encoded as a fixed64. e.g. `repeated double` or `repeated fixed64` and the field
/// is encoded using packed encoding.
///
/// Note this is for internal use only. The proto documentation states that decoders should
/// have the flexibility to accept both packed and expanded encodings. Unless we're sure that
/// the field is packed encoded, it's safer to use [`RepeatedFixed64Iter`] which automatically
/// handles both encodings.
pub struct PackedFixed64Iter<'a, V: FromFixed64> {
    buffer: &'a [u8],
    pos: usize,
    _pd: PhantomData<V>,
}

impl<'a, V> PackedIter<'a> for PackedFixed64Iter<'a, V>
where
    V: FromFixed64,
{
    type DecodedValue = V;

    fn new(buffer: &'a [u8]) -> Self {
        Self {
            buffer,
            pos: 0,
            _pd: PhantomData,
        }
    }

    fn decode_value(slice: &[u8]) -> Option<Self::DecodedValue> {
        let slice: [u8; 8] = slice.try_into().ok()?;
        Some(V::from_fixed64_slice(slice))
    }
}

impl<'a, V> Iterator for PackedFixed64Iter<'a, V>
where
    V: FromFixed64,
{
    type Item = V;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos + 8 > self.buffer.len() {
            // we've reached end of buffer
            return None;
        }

        let slice: [u8; 8] = self.buffer[self.pos..self.pos + 8]
            .try_into()
            .expect("can convert slice of fixed size");
        self.pos += 8;
        Some(V::from_fixed64_slice(slice))
    }
}

/// Helper trait for converting an iterator of slices of ranges from a proto buffer into a value
/// that can be produced from a byte slice with a wire type of FIXED64 (e.g. double)
pub trait FromFixed64 {
    /// create new value from a slice that was proto serialized with wire type FIXED64
    fn from_fixed64_slice(slice: [u8; 8]) -> Self;
}

impl FromFixed64 for f64 {
    fn from_fixed64_slice(slice: [u8; 8]) -> Self {
        f64::from_le_bytes(slice)
    }
}

impl FromFixed64 for u64 {
    fn from_fixed64_slice(slice: [u8; 8]) -> Self {
        u64::from_le_bytes(slice)
    }
}

/// Iterator for producing elements whose type is a repeated primitive where that primitive
/// can be encoded as a varint. e.g. `repeated uint64`. and the field is encoded using packed
/// encoding.
///
/// Note this is for internal use only. The proto documentation states that decoders should
/// have the flexibility to accept both packed and expanded encodings. Unless we're sure that
/// the field is packed encoded, it's safer to use [`RepeatedFixed64Iter`] which automatically
/// handles both encodings.
pub struct PackedVarintIter<'a> {
    buffer: &'a [u8],
    pos: usize,
}

impl<'a> PackedIter<'a> for PackedVarintIter<'a> {
    type DecodedValue = u64;

    fn new(buffer: &'a [u8]) -> Self {
        Self { buffer, pos: 0 }
    }

    fn decode_value(slice: &[u8]) -> Option<Self::DecodedValue> {
        let (val, _) = read_varint(slice, 0)?;
        Some(val)
    }
}

// Note this only produces u64 currently as that just happens to be the only type of value in the
// OTLP data model that ends up getting encoded like that. if we ever need this to be generic over
// the return type, we could easily do that (like we do for [`PackedFixed64Iter`])
impl<'a> Iterator for PackedVarintIter<'a> {
    type Item = u64;

    fn next(&mut self) -> Option<Self::Item> {
        let (val, next_pos) = read_varint(self.buffer, self.pos)?;
        self.pos = next_pos;

        Some(val)
    }
}

/// Trait for [`FieldRanges`] that also contain repeated primitive fields which may be encoded
/// using either packed or expanded encoding.
///
/// The expectation here is that the implementation of the trait will also discover the type
/// of encoding that is used when `FieldRanges::set_field_range` is set because the wire type
/// is also passed to this call.
pub trait RepeatedFieldEncodings: FieldRanges {
    /// returns `true` if the field is using packed encoding or `false` if the field is using
    /// expanded encoding.
    fn is_packed(&self, field_num: u64) -> bool;
}

/// Generic iterator for repeated primitive fields that are possibly using the packed encoding
///
/// This iterator will determine the encoding, and produce the decoded field values (of type `V`)
/// from the proto buffer which contains the repeated values.
pub struct RepeatedPrimitiveIter<'a, T: RepeatedFieldEncodings, V, P> {
    buf: &'a [u8],
    field_num: u64,
    state: Rc<ParserState<T>>,

    // expected wire type for the repeated field .. e.g. if the field is type `repeated double`
    // this would be wire_types::FIXED64
    repeated_wire_type: u64,

    // this will be used to iterate over either:
    // - the repeated values (in case that the encoding is expanded)
    // - the segments containing the packed fields (in case that the encoding is packed)
    field_iter: Option<RepeatedFieldProtoBytesParser<'a, T>>,

    // this will be initialized lazily if the encoding is packed. one instance of the packed
    // encoder (type P) wil be created for each segment of the buffer containing packed values
    packed_iter: Option<P>,

    // flag for whether the field is packed or expanded. this will be initialized lazily
    // as well once the encoding is determined
    packed: bool,

    _pd: PhantomData<V>,
}

impl<'a, T, V, P> RepeatedPrimitiveIter<'a, T, V, P>
where
    T: RepeatedFieldEncodings,
{
    fn from_byte_parser_inner(
        other: &ProtoBytesParser<'a, T>,
        field_num: u64,
        repeated_wire_type: u64,
    ) -> Self {
        Self {
            buf: other.buf,
            field_num,
            state: other.state.clone(),
            repeated_wire_type,
            _pd: PhantomData,

            // following fields will be initialized lazily once encoding determined
            packed: Default::default(),
            field_iter: None,
            packed_iter: None,
        }
    }
}

impl<'a, T, V, P> Iterator for RepeatedPrimitiveIter<'a, T, V, P>
where
    P: PackedIter<'a, DecodedValue = V> + Iterator<Item = V>,
    T: RepeatedFieldEncodings,
{
    type Item = V;

    fn next(&mut self) -> Option<Self::Item> {
        // initialize the inner iterator
        while self.field_iter.is_none() {
            let range = self.state.field_ranges.get_field_range(self.field_num);
            match range {
                Some(range) => {
                    self.packed = self.state.field_ranges.is_packed(self.field_num);
                    self.field_iter = Some(RepeatedFieldProtoBytesParser {
                        buf: self.buf,
                        state: self.state.clone(),
                        field_num: self.field_num,
                        next_range: Some(range),
                        values_exhausted: false,
                        expected_wire_type: if self.packed {
                            wire_types::LEN
                        } else {
                            self.repeated_wire_type
                        },
                    });
                }
                None => {
                    // advance
                    let pos = self.state.pos.get();
                    if pos >= self.buf.len() {
                        // end of buffer, field not found
                        return None;
                    }

                    let (tag, next_pos) = read_varint(self.buf, pos)?;
                    let field = tag >> 3;
                    let wire_type = tag & 7;

                    let (start, end) = field_value_range(self.buf, wire_type, next_pos)?;

                    // save the offset of the field we've encountered
                    self.state
                        .field_ranges
                        .set_field_range(field, wire_type, start, end);

                    self.state.pos.set(end)
                }
            }
        }

        // safety: this will have been initialized already
        let field_iter = self.field_iter.as_mut().expect("field iter initialized");

        if self.packed {
            if self.packed_iter.is_none() {
                let next_packed_slice = field_iter.next()?;
                self.packed_iter = Some(P::new(next_packed_slice));
            }

            let packed_iter = self.packed_iter.as_mut().expect("packed iter initialized");
            match packed_iter.next() {
                Some(val) => Some(val),
                None => {
                    // try to initialize a new packed iter for the next range
                    let next_packed_slice = field_iter.next()?;
                    let mut next_packed_iter = P::new(next_packed_slice);
                    let result = next_packed_iter.next()?;
                    self.packed_iter = Some(next_packed_iter);
                    Some(result)
                }
            }
        } else {
            field_iter.next().and_then(P::decode_value)
        }
    }
}

/// This iterator can be used for repeated primitives whose types are are encoded as `fixed64`.
/// For example it can be used for field types such as `repeated double` or `repeated fixed64`
pub type RepeatedFixed64Iter<'a, T, V> = RepeatedPrimitiveIter<'a, T, V, PackedFixed64Iter<'a, V>>;

impl<'a, T, V> RepeatedFixed64Iter<'a, T, V>
where
    T: RepeatedFieldEncodings,
    V: FromFixed64,
{
    /// Initialize a new instance using the [`ProtoBytesParser`] which was parsing the prot buffer
    /// that contains this repeated field
    #[must_use]
    pub fn from_byte_parser(other: &ProtoBytesParser<'a, T>, field_num: u64) -> Self {
        Self::from_byte_parser_inner(other, field_num, wire_types::FIXED64)
    }
}

/// This iterator can be used for repeated primitives whose types are are encoded as `varint`.
/// For example it can be used for field types such as `repeated uint64`
pub type RepeatedVarintIter<'a, T> = RepeatedPrimitiveIter<'a, T, u64, PackedVarintIter<'a>>;

impl<'a, T> RepeatedVarintIter<'a, T>
where
    T: RepeatedFieldEncodings,
{
    /// Initialize a new instance using the [`ProtoBytesParser`] which was parsing the prot buffer
    /// that contains this repeated field
    #[must_use]
    pub fn from_byte_parser(other: &ProtoBytesParser<'a, T>, field_num: u64) -> Self {
        Self::from_byte_parser_inner(other, field_num, wire_types::VARINT)
    }
}

/// Decode variant at position in buffer
#[inline]
#[must_use]
pub fn read_varint(buf: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let mut out = 0u64;
    let mut shift = 0u32;

    while pos < buf.len() && shift < 64 {
        let byte = buf[pos];
        pos += 1;

        out |= ((byte & 0x7F) as u64) << shift;

        if byte < 0x80 {
            return Some((out, pos));
        }

        shift += 7;
    }

    None
}

/// Decode 32 bit zigzag encoding
#[inline]
#[must_use]
pub const fn decode_sint32(val: u32) -> i32 {
    ((val >> 1) as i32) ^ -((val & 1) as i32)
}

/// Decode length from byte slice and return a new slice of the buffer and the decoded length.
#[inline]
#[must_use]
pub fn read_len_delim(buf: &[u8], pos: usize) -> Option<(&[u8], usize)> {
    let (len, mut p) = read_varint(buf, pos)?;
    let end = p.checked_add(len as usize)?;
    if end > buf.len() {
        return None;
    }
    let slice = &buf[p..end];
    p = end;
    Some((slice, p))
}

/// Reads 4 bytes from the buffer at the given position, assuming a `fixed32` protobuf field.
///
/// Returns `None` if fewer than 4 bytes remain starting at `pos`.
/// On success, returns a tuple of the 4-byte slice and the updated position (`pos + 4`).
#[inline]
#[must_use]
pub fn read_fixed32(buf: &[u8], pos: usize) -> Option<(&[u8], usize)> {
    let len = 4;
    let end = pos.checked_add(len)?;
    if end > buf.len() {
        return None;
    }
    let slice = &buf[pos..end];
    Some((slice, end))
}

/// Reads 8 bytes from the buffer at the given position, assuming a `fixed64` protobuf field.
///
/// Returns `None` if fewer than 4 bytes remain starting at `pos`.
/// On success, returns a tuple of the 4-byte slice and the updated position (`pos + 8`).
#[inline]
#[must_use]
pub fn read_fixed64(buf: &[u8], pos: usize) -> Option<(&[u8], usize)> {
    let len = 8;
    let end = pos.checked_add(len)?;
    if end > buf.len() {
        return None;
    }
    let slice = &buf[pos..end];
    Some((slice, end))
}

/// Fields like dropped_attributes_count, dropped_events_count and dropped_links count all have
/// this common logic where they're encoded as varints and interpreted to be zero if the field
/// is missing. This helper encapsulates that logic
#[inline]
#[must_use]
pub fn read_dropped_count(buf: Option<&[u8]>) -> u32 {
    match buf {
        Some(slice) => match read_varint(slice, 0) {
            Some((val, _)) => val as u32,
            None => 0,
        },
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::num::NonZeroUsize;

    use super::*;

    /// Tracks the wire-order last occurrence among a synthetic two-member oneof.
    struct SyntheticOneofFieldRanges {
        left: Cell<Option<(NonZeroUsize, NonZeroUsize)>>,
        right: Cell<Option<(NonZeroUsize, NonZeroUsize)>>,
        winner: Cell<Option<u64>>,
    }

    impl FieldRanges for SyntheticOneofFieldRanges {
        fn new() -> Self {
            Self {
                left: Cell::new(None),
                right: Cell::new(None),
                winner: Cell::new(None),
            }
        }

        fn get_field_range(&self, field_num: u64) -> Option<(usize, usize)> {
            let winner = self.winner.get()?;
            if winner != field_num {
                return None;
            }
            let range = match field_num {
                5 => self.left.get(),
                10 => self.right.get(),
                _ => return None,
            }?;
            from_option_nonzero_range_to_primitive(Some(range))
        }

        fn set_field_range(&self, field_num: u64, wire_type: u64, start: usize, end: usize) {
            if wire_type != wire_types::LEN {
                return;
            }
            let range = match to_nonzero_range(start, end) {
                Some(range) => range,
                None => return,
            };
            match field_num {
                5 => {
                    self.left.set(Some(range));
                    self.winner.set(Some(5));
                }
                10 => {
                    self.right.set(Some(range));
                    self.winner.set(Some(10));
                }
                _ => {}
            }
        }
    }

    /// Scenario: A protobuf message encodes two members of a oneof in wire order.
    /// Guarantees: `advance_to_find_oneof` returns the last occurrence on the wire, not the first
    /// match in the caller's candidate list.
    #[test]
    fn advance_to_find_oneof_reports_wire_order_last_variant() {
        use crate::otlp::ProtoBuffer;
        use crate::otlp::common::BoundedBuf;

        let mut proto = ProtoBuffer::default();
        proto
            .encode_len_delimited(5, |p| p.extend_from_slice(&[0x01]))
            .unwrap();
        proto
            .encode_len_delimited(10, |p| p.extend_from_slice(&[0x02]))
            .unwrap();

        let parser = ProtoBytesParser::<SyntheticOneofFieldRanges>::new(proto.as_ref());

        let (body, field) = parser
            .advance_to_find_oneof(&[10, 5])
            .expect("oneof member present");
        assert_eq!(field, 10);
        assert_eq!(body, &[0x02]);

        let parser = ProtoBytesParser::<SyntheticOneofFieldRanges>::new(proto.as_ref());
        let (body, field) = parser
            .advance_to_find_oneof(&[5, 10])
            .expect("oneof member present");
        assert_eq!(field, 10);
        assert_eq!(body, &[0x02]);
    }

    /// Scenario: A protobuf message starts with a varint key equal to `u32::MAX + 1`.
    /// Guarantees: Top-level wire validation rejects keys outside protobuf's 32-bit key range.
    #[test]
    fn rejects_key_larger_than_u32_max() {
        let oversized_key = [0x80, 0x80, 0x80, 0x80, 0x10, 0x00];

        assert!(matches!(
            validate_message_wire_format(&oversized_key),
            Err(Error::InvalidProtobufWireFormat)
        ));
    }

    /// Scenario: ZigZag decoding receives the encoded endpoints of the sint32 range.
    /// Guarantees: Values using the high bit decode without signed truncation.
    #[test]
    fn decodes_full_sint32_range() {
        assert_eq!(decode_sint32(0), 0);
        assert_eq!(decode_sint32(1), -1);
        assert_eq!(decode_sint32(u32::MAX - 1), i32::MAX);
        assert_eq!(decode_sint32(u32::MAX), i32::MIN);
    }
}
