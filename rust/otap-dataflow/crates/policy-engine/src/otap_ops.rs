// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Columnar OTAP (`OtapArrowRecords`) inspection and zero-copy CBOR path navigation.

// CBOR map-mutation helpers (`cbor_item_depth`, `is_valid_single_cbor_item`,
// `parse_cbor_map_entries`, `decode_cbor_value`) are exercised by unit tests until nested CBOR
// log transforms wire them up.
#![allow(dead_code)]

use std::borrow::Cow;
use std::cell::OnceCell;

#[cfg(test)]
use arrow_array::types::{UInt8Type, UInt16Type};
use arrow_array::{Array, BooleanArray, RecordBatch, StructArray, UInt16Array, UInt32Array};
#[cfg(test)]
use arrow_array::{
    ArrayRef, BinaryArray, DictionaryArray, FixedSizeBinaryArray, Int32Array, Int64Array,
    StringArray,
};
use otel_arrow_dfe_pdata::arrays::{MaybeDictArrayAccessor, NullableArrayAccessor};
pub(crate) use otel_arrow_dfe_pdata::cbor::CborReadError;
use otel_arrow_dfe_pdata::cbor::{
    self, CBOR_BREAK, CBOR_MAJOR_ARRAY, CBOR_MAJOR_BYTES, CBOR_MAJOR_MAP, CBOR_MAJOR_NINT,
    CBOR_MAJOR_SIMPLE, CBOR_MAJOR_TAG, CBOR_MAJOR_TEXT, CBOR_MAJOR_UINT, CBOR_NULL, CborArg,
    CborCursor, CborSimple,
};
use otel_arrow_dfe_pdata::otap::OtapArrowRecords;
use otel_arrow_dfe_pdata::otap::filter::{IdBitmapPool, filter_otap_batch};
use otel_arrow_dfe_pdata::otlp::attributes::AttributeValueType;
use otel_arrow_dfe_pdata::otlp::common::AnyValueArrays;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::schema::consts;

use crate::bitset::DenseBitset;
#[cfg(test)]
use crate::model::{LogFieldSelector, LogRecordField, ScopeField};
use crate::model::{PolicyError, ScalarValue, eq_i64_f64};

/// Decoded scalar or container value extracted from an OTAP column or CBOR `ATTRIBUTE_SER` payload.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ExtractedValue<'a> {
    /// UTF-8 string value.
    Str(Cow<'a, str>),
    /// 64-bit signed integer value.
    Int(i64),
    /// 64-bit float value.
    Double(f64),
    /// Boolean value.
    Bool(bool),
    /// Raw byte slice.
    Bytes(Cow<'a, [u8]>),
    /// Array of values (from CBOR `AttributeValueType::Slice`).
    Array(Vec<ExtractedValue<'a>>),
    /// Map of key-value pairs (from CBOR `AttributeValueType::Map`).
    Map(Vec<(Cow<'a, str>, ExtractedValue<'a>)>),
}

impl<'a> ExtractedValue<'a> {
    /// Converts borrowed data into `'static`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn into_owned(self) -> ExtractedValue<'static> {
        match self {
            Self::Str(s) => ExtractedValue::Str(Cow::Owned(s.into_owned())),
            Self::Int(i) => ExtractedValue::Int(i),
            Self::Double(d) => ExtractedValue::Double(d),
            Self::Bool(b) => ExtractedValue::Bool(b),
            Self::Bytes(b) => ExtractedValue::Bytes(Cow::Owned(b.into_owned())),
            Self::Array(v) => ExtractedValue::Array(v.into_iter().map(Self::into_owned).collect()),
            Self::Map(m) => ExtractedValue::Map(
                m.into_iter()
                    .map(|(k, v)| (Cow::Owned(k.into_owned()), v.into_owned()))
                    .collect(),
            ),
        }
    }

    /// Checks exact equality against a policy `ScalarValue` (`policy.md` "Typed Values").
    #[must_use]
    pub(crate) fn equals_scalar(&self, target: &ScalarValue) -> bool {
        match (self, target) {
            (Self::Str(a), ScalarValue::String(b)) => a.as_ref() == b.as_str(),
            (Self::Int(a), ScalarValue::Int(b)) => *a == *b,
            (Self::Double(a), ScalarValue::Double(b)) => !a.is_nan() && !b.is_nan() && *a == *b,
            (Self::Int(a), ScalarValue::Double(b)) => eq_i64_f64(*a, *b),
            (Self::Double(a), ScalarValue::Int(b)) => eq_i64_f64(*b, *a),
            (Self::Bool(a), ScalarValue::Bool(b)) => *a == *b,
            (Self::Bytes(a), ScalarValue::Bytes(b)) => a.as_ref() == b.as_slice(),
            _ => false,
        }
    }

    /// Checks `contains` against a policy `ScalarValue` (`policy.md` "contains").
    #[must_use]
    pub(crate) fn contains_scalar(&self, target: &ScalarValue) -> bool {
        match (self, target) {
            (Self::Str(a), ScalarValue::String(b)) => a.contains(b.as_str()),
            (Self::Bytes(a), ScalarValue::Bytes(b)) => {
                if b.is_empty() {
                    true
                } else {
                    memchr::memmem::find(a.as_ref(), b.as_slice()).is_some()
                }
            }
            (Self::Array(elems), scalar) => elems.iter().any(|e| e.equals_scalar(scalar)),
            _ => false,
        }
    }
}

/// Formats a 16-byte `trace_id` or 8-byte `span_id` into lowercase hex, returning `None` if all zeros.
#[cfg(test)]
#[inline]
#[must_use]
pub(crate) fn format_non_zero_hex(bytes: &[u8]) -> Option<String> {
    if bytes.iter().all(|&b| b == 0) {
        return None;
    }
    Some(hex::encode(bytes))
}

/// Maximum nesting depth permitted while streaming or decoding CBOR payloads.
pub(crate) const MAX_CBOR_DEPTH: usize = 64;

#[derive(Clone, Copy)]
enum CborDecodeMode {
    /// Decode scalars, arrays, and maps in full.
    Full,
    /// Decode scalars only; skip array and map interiors without allocating.
    EvalScalarsOnly,
}

/// Result of resolving a path inside a well-formed CBOR `ATTRIBUTE_SER` payload.
///
/// Distinguishes a present CBOR `null` (`0xf6`, OTLP empty `AnyValue`) from an absent key so
/// nested `Predicate::Exists` matches empty attributes per `policy.md` ("exists").
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CborPathResult<'a> {
    /// Path does not exist, intermediate is a valid non-map item, or leaf is a valid unsupported
    /// CBOR item (tag, `undefined` `0xf7`, unassigned simple value, or integer outside `i64`).
    Absent,
    /// Key exists and holds CBOR `null` (`0xf6`, OTLP empty `AnyValue`).
    PresentEmpty,
    /// Key exists and decoded to a typed value.
    Present(ExtractedValue<'a>),
}

fn decode_cbor_map_entry<'a>(
    cursor: &mut CborCursor<'a>,
    child_depth: usize,
    out: &mut Vec<(Cow<'a, str>, ExtractedValue<'a>)>,
) -> Result<(), CborReadError> {
    if child_depth >= cursor.max_depth() {
        return Err(CborReadError);
    }
    let kib = cursor.peek_byte().ok_or(CborReadError)?;
    if (kib >> 5) == CBOR_MAJOR_TEXT {
        let (_, kai) = cursor.read_head()?;
        let key = cursor.read_text(kai)?;
        if let Some(val) = decode_cbor_item(cursor, child_depth, CborDecodeMode::Full)? {
            out.push((key, val));
        }
    } else {
        cursor.skip_item_at(child_depth)?;
        cursor.skip_item_at(child_depth)?;
    }
    Ok(())
}

fn decode_cbor_item<'a>(
    cursor: &mut CborCursor<'a>,
    depth: usize,
    mode: CborDecodeMode,
) -> Result<Option<ExtractedValue<'a>>, CborReadError> {
    if depth >= cursor.max_depth() {
        return Err(CborReadError);
    }
    let (major, ai) = cursor.read_head()?;
    match major {
        CBOR_MAJOR_UINT => Ok(cursor.read_uint_i64(ai)?.map(ExtractedValue::Int)),
        CBOR_MAJOR_NINT => Ok(cursor.read_nint_i64(ai)?.map(ExtractedValue::Int)),
        CBOR_MAJOR_BYTES => Ok(Some(ExtractedValue::Bytes(cursor.read_bytes(ai)?))),
        CBOR_MAJOR_TEXT => Ok(Some(ExtractedValue::Str(cursor.read_text(ai)?))),
        CBOR_MAJOR_ARRAY => {
            if matches!(mode, CborDecodeMode::EvalScalarsOnly) {
                let _ = cursor.skip_array_body(ai, depth)?;
                return Ok(Some(ExtractedValue::Array(Vec::new())));
            }
            match cursor.read_arg(ai)? {
                CborArg::Val(count) => {
                    let count = usize::try_from(count).map_err(|_| CborReadError)?;
                    if count > cursor.remaining_len() {
                        return Err(CborReadError);
                    }
                    let mut out = Vec::with_capacity(count);
                    for _ in 0..count {
                        if let Some(ev) = decode_cbor_item(cursor, depth + 1, CborDecodeMode::Full)?
                        {
                            out.push(ev);
                        }
                    }
                    Ok(Some(ExtractedValue::Array(out)))
                }
                CborArg::Indefinite => {
                    let mut out = Vec::new();
                    loop {
                        match cursor.peek_byte() {
                            Some(CBOR_BREAK) => {
                                let _ = cursor.read_byte()?;
                                return Ok(Some(ExtractedValue::Array(out)));
                            }
                            Some(_) => {
                                if let Some(ev) =
                                    decode_cbor_item(cursor, depth + 1, CborDecodeMode::Full)?
                                {
                                    out.push(ev);
                                }
                            }
                            None => return Err(CborReadError),
                        }
                    }
                }
            }
        }
        CBOR_MAJOR_MAP => {
            if !matches!(mode, CborDecodeMode::Full) {
                let _ = cursor.skip_map_body(ai, depth)?;
                return Ok(Some(ExtractedValue::Map(Vec::new())));
            }
            match cursor.read_arg(ai)? {
                CborArg::Val(pairs) => {
                    let pairs = usize::try_from(pairs).map_err(|_| CborReadError)?;
                    if pairs > cursor.remaining_len() / 2 {
                        return Err(CborReadError);
                    }
                    let mut out = Vec::with_capacity(pairs);
                    for _ in 0..pairs {
                        decode_cbor_map_entry(cursor, depth + 1, &mut out)?;
                    }
                    Ok(Some(ExtractedValue::Map(out)))
                }
                CborArg::Indefinite => {
                    let mut out = Vec::new();
                    loop {
                        match cursor.peek_byte() {
                            Some(CBOR_BREAK) => {
                                let _ = cursor.read_byte()?;
                                return Ok(Some(ExtractedValue::Map(out)));
                            }
                            Some(_) => decode_cbor_map_entry(cursor, depth + 1, &mut out)?,
                            None => return Err(CborReadError),
                        }
                    }
                }
            }
        }
        CBOR_MAJOR_TAG => match cursor.read_arg(ai)? {
            CborArg::Val(_) => {
                cursor.skip_item_at(depth + 1)?;
                Ok(None)
            }
            CborArg::Indefinite => Err(CborReadError),
        },
        CBOR_MAJOR_SIMPLE => match cursor.read_simple_or_float(ai)? {
            CborSimple::False => Ok(Some(ExtractedValue::Bool(false))),
            CborSimple::True => Ok(Some(ExtractedValue::Bool(true))),
            CborSimple::Float(v) => Ok(Some(ExtractedValue::Double(v))),
            CborSimple::Null | CborSimple::Other => Ok(None),
        },
        _ => Err(CborReadError),
    }
}

fn visit_cbor_array_body<'a>(
    cursor: &mut CborCursor<'a>,
    ai: u8,
    depth: usize,
    on_elem: &mut dyn FnMut(&ExtractedValue<'a>),
) -> Result<(), CborReadError> {
    match cursor.read_arg(ai)? {
        CborArg::Val(count) => {
            let count = usize::try_from(count).map_err(|_| CborReadError)?;
            if count > cursor.remaining_len() {
                return Err(CborReadError);
            }
            for _ in 0..count {
                if let Some(ev) =
                    decode_cbor_item(cursor, depth + 1, CborDecodeMode::EvalScalarsOnly)?
                    && !matches!(ev, ExtractedValue::Array(_) | ExtractedValue::Map(_))
                {
                    on_elem(&ev);
                }
            }
            Ok(())
        }
        CborArg::Indefinite => loop {
            match cursor.peek_byte() {
                Some(CBOR_BREAK) => {
                    let _ = cursor.read_byte()?;
                    return Ok(());
                }
                Some(_) => {
                    if let Some(ev) =
                        decode_cbor_item(cursor, depth + 1, CborDecodeMode::EvalScalarsOnly)?
                        && !matches!(ev, ExtractedValue::Array(_) | ExtractedValue::Map(_))
                    {
                        on_elem(&ev);
                    }
                }
                None => return Err(CborReadError),
            }
        },
    }
}

fn extract_cbor_path_from_cursor<'a>(
    cursor: &mut CborCursor<'a>,
    segments: &[String],
    depth: usize,
    mode: CborDecodeMode,
    on_array_elem: Option<&mut dyn FnMut(&ExtractedValue<'a>)>,
    validate_rest: bool,
) -> Result<(CborPathResult<'a>, bool), CborReadError> {
    let Some((seg, rest)) = segments.split_first() else {
        let res = if cursor.peek_byte() == Some(CBOR_NULL) {
            if depth >= cursor.max_depth() {
                return Err(CborReadError);
            }
            let _ = cursor.read_byte()?;
            CborPathResult::PresentEmpty
        } else if let Some(visitor) = on_array_elem
            && cursor
                .peek_byte()
                .is_some_and(|ib| (ib >> 5) == CBOR_MAJOR_ARRAY)
        {
            if depth >= cursor.max_depth() {
                return Err(CborReadError);
            }
            let (_, ai) = cursor.read_head()?;
            visit_cbor_array_body(cursor, ai, depth, visitor)?;
            CborPathResult::Present(ExtractedValue::Array(Vec::new()))
        } else {
            match decode_cbor_item(cursor, depth, mode)? {
                Some(v) => CborPathResult::Present(v),
                None => CborPathResult::Absent,
            }
        };
        return Ok((res, true));
    };
    if depth >= cursor.max_depth() {
        return Err(CborReadError);
    }
    let ib = cursor.peek_byte().ok_or(CborReadError)?;
    if (ib >> 5) != CBOR_MAJOR_MAP {
        cursor.skip_item_at(depth)?;
        return Ok((CborPathResult::Absent, true));
    }
    let (_, ai) = cursor.read_head()?;
    match cursor.read_arg(ai)? {
        CborArg::Val(pairs) => {
            let pairs = usize::try_from(pairs).map_err(|_| CborReadError)?;
            if pairs > cursor.remaining_len() / 2 {
                return Err(CborReadError);
            }
            for i in 0..pairs {
                if cursor.match_text_key(seg, depth + 1)? {
                    let (res, child_consumed) = extract_cbor_path_from_cursor(
                        cursor,
                        rest,
                        depth + 1,
                        mode,
                        on_array_elem,
                        validate_rest,
                    )?;
                    let consumed = if validate_rest {
                        for _ in (i + 1)..pairs {
                            cursor.skip_item_at(depth + 1)?;
                            cursor.skip_item_at(depth + 1)?;
                        }
                        true
                    } else {
                        child_consumed && i + 1 == pairs
                    };
                    return Ok((res, consumed));
                }
                cursor.skip_item_at(depth + 1)?;
            }
            Ok((CborPathResult::Absent, true))
        }
        CborArg::Indefinite => loop {
            match cursor.peek_byte() {
                Some(CBOR_BREAK) => {
                    let _ = cursor.read_byte()?;
                    return Ok((CborPathResult::Absent, true));
                }
                Some(_) => {
                    if cursor.match_text_key(seg, depth + 1)? {
                        let (res, _) = extract_cbor_path_from_cursor(
                            cursor,
                            rest,
                            depth + 1,
                            mode,
                            on_array_elem,
                            validate_rest,
                        )?;
                        let consumed = if validate_rest {
                            loop {
                                match cursor.peek_byte() {
                                    Some(CBOR_BREAK) => {
                                        let _ = cursor.read_byte()?;
                                        break;
                                    }
                                    Some(_) => {
                                        cursor.skip_item_at(depth + 1)?;
                                        cursor.skip_item_at(depth + 1)?;
                                    }
                                    None => return Err(CborReadError),
                                }
                            }
                            true
                        } else {
                            false
                        };
                        return Ok((res, consumed));
                    }
                    cursor.skip_item_at(depth + 1)?;
                }
                None => return Err(CborReadError),
            }
        },
    }
}

/// Decodes a CBOR byte slice (`ATTRIBUTE_SER`) into a zero-copy `ExtractedValue<'_>`.
///
/// Rejects trailing bytes after the top-level CBOR item.
#[must_use]
pub(crate) fn decode_cbor_value(bytes: &[u8]) -> Option<ExtractedValue<'_>> {
    extract_cbor_path(bytes, &[])
}

/// Streams a CBOR byte slice (`ATTRIBUTE_SER`) along `segments` without allocating skipped
/// sibling keys, values, or subtrees, returning the decoded leaf value.
///
/// When the full top-level CBOR item is consumed (e.g., when `segments` is empty), trailing bytes
/// are rejected.
#[must_use]
pub(crate) fn extract_cbor_path<'a>(
    bytes: &'a [u8],
    segments: &[String],
) -> Option<ExtractedValue<'a>> {
    let mut cursor = CborCursor::with_max_depth(bytes, MAX_CBOR_DEPTH);
    let (result, consumed) =
        extract_cbor_path_from_cursor(&mut cursor, segments, 0, CborDecodeMode::Full, None, false)
            .ok()?;
    if consumed && !cursor.is_at_end() {
        return None;
    }
    match result {
        CborPathResult::Present(v) => Some(v),
        CborPathResult::Absent | CborPathResult::PresentEmpty => None,
    }
}

/// Streams a CBOR byte slice along `segments` for predicate evaluation, skipping and validating
/// map/array interiors and remaining enclosing-map siblings without allocating, distinguishing
/// CBOR `null` (`0xf6`) from an absent key, and returning `Err(CborReadError)` on malformed,
/// truncated, over-deep, or trailing-byte payloads.
pub(crate) fn extract_cbor_path_status<'a>(
    bytes: &'a [u8],
    segments: &[String],
) -> Result<CborPathResult<'a>, CborReadError> {
    let mut cursor = CborCursor::with_max_depth(bytes, MAX_CBOR_DEPTH);
    let (result, _) = extract_cbor_path_from_cursor(
        &mut cursor,
        segments,
        0,
        CborDecodeMode::EvalScalarsOnly,
        None,
        true,
    )?;
    if !cursor.is_at_end() {
        return Err(CborReadError);
    }
    Ok(result)
}

/// Streams a CBOR byte slice along `segments` in a single pass, visiting each top-level scalar
/// element of a leaf CBOR array via `on_array_elem` without allocating a `Vec<ExtractedValue>`.
///
/// Nested arrays/maps, `null`, `undefined` (`0xf7`), unassigned simple values, tags, and
/// out-of-range integers inside the array are validated and skipped without calling
/// `on_array_elem`. Non-array leaves are returned directly (matching
/// [`extract_cbor_path_status`]) without invoking `on_array_elem`. All remaining elements in the
/// array, remaining enclosing-map siblings, and top-level trailing bytes are validated before
/// returning `Ok(CborPathResult::Present(ExtractedValue::Array(Vec::new())))`; callers must
/// discard any predicate matches recorded during `on_array_elem` if `Err(CborReadError)` is
/// returned.
pub(crate) fn visit_cbor_path_status<'a>(
    bytes: &'a [u8],
    segments: &[String],
    mut on_array_elem: impl FnMut(&ExtractedValue<'a>),
) -> Result<CborPathResult<'a>, CborReadError> {
    let mut cursor = CborCursor::with_max_depth(bytes, MAX_CBOR_DEPTH);
    let (result, _) = extract_cbor_path_from_cursor(
        &mut cursor,
        segments,
        0,
        CborDecodeMode::EvalScalarsOnly,
        Some(&mut on_array_elem),
        true,
    )?;
    if !cursor.is_at_end() {
        return Err(CborReadError);
    }
    Ok(result)
}

/// Measures the nesting depth (`1..=MAX_CBOR_DEPTH`) of a single well-formed RFC 8949 CBOR item
/// with no trailing bytes (`1` for scalars and empty containers; `1 + max_child_depth` for
/// non-empty containers/tags). Returns `None` if malformed, trailing bytes exist, or depth
/// exceeds [`MAX_CBOR_DEPTH`].
#[must_use]
pub(crate) fn cbor_item_depth(bytes: &[u8]) -> Option<usize> {
    cbor::item_depth(bytes, MAX_CBOR_DEPTH)
}

/// Returns `true` if `bytes` contains exactly one well-formed RFC 8949 CBOR item within
/// [`MAX_CBOR_DEPTH`] with no trailing bytes.
#[must_use]
pub(crate) fn is_valid_single_cbor_item(bytes: &[u8]) -> bool {
    cbor_item_depth(bytes).is_some()
}

fn read_raw_cbor_map_entry<'a>(
    cursor: &mut CborCursor<'a>,
    bytes: &'a [u8],
) -> Option<(Option<Cow<'a, str>>, &'a [u8], &'a [u8])> {
    let k_start = cursor.position();
    let kib = cursor.peek_byte()?;
    let key_text = if (kib >> 5) == CBOR_MAJOR_TEXT {
        let (_, kai) = cursor.read_head().ok()?;
        Some(cursor.read_text(kai).ok()?)
    } else {
        cursor.skip_item_at(1).ok()?;
        None
    };
    let k_end = cursor.position();
    let v_start = cursor.position();
    cursor.skip_item_at(1).ok()?;
    let v_end = cursor.position();
    Some((
        key_text,
        bytes.get(k_start..k_end)?,
        bytes.get(v_start..v_end)?,
    ))
}

/// Splits a top-level RFC 8949 CBOR map into `(optional_text_key, raw_key_slice, raw_val_slice)`
/// entries, validating both definite-length and indefinite-length maps and rejecting trailing bytes.
#[must_use]
pub(crate) fn parse_cbor_map_entries<'a>(
    bytes: &'a [u8],
) -> Option<Vec<(Option<Cow<'a, str>>, &'a [u8], &'a [u8])>> {
    let mut cursor = CborCursor::with_max_depth(bytes, MAX_CBOR_DEPTH);
    let (major, ai) = cursor.read_head().ok()?;
    if major != CBOR_MAJOR_MAP {
        return None;
    }
    let entries = match cursor.read_arg(ai).ok()? {
        CborArg::Val(pairs) => {
            let pairs = usize::try_from(pairs).ok()?;
            if pairs > cursor.remaining_len() / 2 {
                return None;
            }
            let mut out = Vec::with_capacity(pairs);
            for _ in 0..pairs {
                out.push(read_raw_cbor_map_entry(&mut cursor, bytes)?);
            }
            out
        }
        CborArg::Indefinite => {
            let mut out = Vec::new();
            loop {
                match cursor.peek_byte()? {
                    CBOR_BREAK => {
                        let _ = cursor.read_byte().ok()?;
                        break;
                    }
                    _ => out.push(read_raw_cbor_map_entry(&mut cursor, bytes)?),
                }
            }
            out
        }
    };
    if !cursor.is_at_end() {
        return None;
    }
    Some(entries)
}

/// Navigates a nested `AttributePath` (`segments`) inside a decoded `ExtractedValue::Map`.
#[cfg(test)]
#[must_use]
pub(crate) fn navigate_extracted_path<'a>(
    mut current: ExtractedValue<'a>,
    segments: &[String],
) -> Option<ExtractedValue<'a>> {
    for seg in segments {
        match current {
            ExtractedValue::Map(entries) => {
                let found = entries.into_iter().find(|(k, _)| k.as_ref() == seg)?.1;
                current = found;
            }
            _ => return None,
        }
    }
    Some(current)
}

/// Lazily indexed parent-to-row mapping for a `Logs` `OtapArrowRecords` batch.
///
/// `LogAttrs` uses a lazily populated `log.id -> row_idx` vector, while `ResourceAttrs` and
/// `ScopeAttrs` are evaluated in resource/scope ID space and checked directly against the
/// `resource.id` / `scope.id` columns without allocating per-ID row bitmaps.
///
/// Callers inspecting ID columns (`log_id_to_row`, `resource_id_column`, `scope_id_column`)
/// must first call `OtapArrowRecords::decode_transport_optimized_ids()` so delta-encoded IDs
/// are materialized as plain IDs before lookup.
pub(crate) struct LogsBatchView<'a> {
    /// Borrowed `OtapArrowRecords`.
    pub(crate) records: &'a OtapArrowRecords,
    /// Root `Logs` `RecordBatch`.
    pub(crate) root: &'a RecordBatch,
    /// Number of log rows in `root`.
    pub(crate) num_rows: usize,
    log_id_to_row: OnceCell<Vec<u32>>,
}

impl<'a> LogsBatchView<'a> {
    /// Constructs a `LogsBatchView` from an `OtapArrowRecords` batch without scanning ID columns
    /// until an active policy inspects `LogAttrs`.
    pub(crate) fn try_new(records: &'a OtapArrowRecords) -> Result<Option<Self>, PolicyError> {
        let Some(root) = records.get(ArrowPayloadType::Logs) else {
            return Ok(None);
        };
        let num_rows = root.num_rows();
        if num_rows == 0 {
            return Ok(None);
        }
        if num_rows >= u32::MAX as usize {
            return Err(PolicyError::Evaluation(format!(
                "log batch row count {num_rows} exceeds maximum supported index"
            )));
        }

        Ok(Some(Self {
            records,
            root,
            num_rows,
            log_id_to_row: OnceCell::new(),
        }))
    }

    /// Lazily maps `log.id` (`u16`) -> row index (`0..num_rows`), or `u32::MAX` if unmapped.
    ///
    /// Assumes `logs.id` values have been decoded from transport-optimized delta encoding and are
    /// unique per row (if duplicates exist, the last row index wins).
    #[must_use]
    pub(crate) fn log_id_to_row(&self) -> &[u32] {
        self.log_id_to_row.get_or_init(|| {
            let mut map = Vec::new();
            if let Some(id_col) = self.root.column_by_name(consts::ID)
                && let Some(id_arr) = id_col.as_any().downcast_ref::<UInt16Array>()
            {
                let mut max_id: Option<usize> = None;
                for row in 0..self.num_rows {
                    if id_arr.is_valid(row) {
                        let id = id_arr.value(row) as usize;
                        max_id = Some(max_id.map_or(id, |m| m.max(id)));
                    }
                }
                if let Some(max_id) = max_id {
                    map.resize(max_id + 1, u32::MAX);
                    for row in 0..self.num_rows {
                        if id_arr.is_valid(row) {
                            map[id_arr.value(row) as usize] = row as u32;
                        }
                    }
                }
            }
            map
        })
    }

    /// Borrows the `(resource StructArray, resource.id UInt16Array)` columns if present.
    ///
    /// Callers must check `struct_arr.is_valid(row)` alongside `id_arr.is_valid(row)` because a
    /// null parent struct masks the child `id` slot.
    #[must_use]
    pub(crate) fn resource_id_column(&self) -> Option<(&'a StructArray, &'a UInt16Array)> {
        let res_col = self.root.column_by_name(consts::RESOURCE)?;
        let res_struct = res_col.as_any().downcast_ref::<StructArray>()?;
        let res_id_col = res_struct.column_by_name(consts::ID)?;
        let res_id_arr = res_id_col.as_any().downcast_ref::<UInt16Array>()?;
        Some((res_struct, res_id_arr))
    }

    /// Borrows the `(scope StructArray, scope.id UInt16Array)` columns if present.
    ///
    /// Callers must check `struct_arr.is_valid(row)` alongside `id_arr.is_valid(row)` because a
    /// null parent struct masks the child `id` slot.
    #[must_use]
    pub(crate) fn scope_id_column(&self) -> Option<(&'a StructArray, &'a UInt16Array)> {
        let scope_col = self.root.column_by_name(consts::SCOPE)?;
        let scope_struct = scope_col.as_any().downcast_ref::<StructArray>()?;
        let scope_id_col = scope_struct.column_by_name(consts::ID)?;
        let scope_id_arr = scope_id_col.as_any().downcast_ref::<UInt16Array>()?;
        Some((scope_struct, scope_id_arr))
    }

    #[cfg(test)]
    pub(crate) fn is_log_index_built(&self) -> bool {
        self.log_id_to_row.get().is_some()
    }
}

#[cfg(test)]
impl<'a> LogsBatchView<'a> {
    /// Extracts the value of `field` at a specific log row `row` (`0..num_rows`), if present.
    #[must_use]
    pub(crate) fn extract_field_at_row(
        &self,
        field: &LogFieldSelector,
        row: usize,
    ) -> Option<ExtractedValue<'a>> {
        match field {
            LogFieldSelector::RecordField(rf) => self.extract_record_field_at_row(*rf, row),
            LogFieldSelector::ScopeField(sf) => self.extract_scope_field_at_row(*sf, row),
            LogFieldSelector::BodyField(path) => {
                if path.path.is_empty() {
                    return None;
                }
                let val = self.extract_record_field_at_row(LogRecordField::Body, row)?;
                navigate_extracted_path(val, &path.path)
            }
            LogFieldSelector::LogAttribute(path) => {
                let log_id = self.row_to_log_id(row)?;
                let attrs = self.records.get(ArrowPayloadType::LogAttrs)?;
                extract_attr_from_batch(attrs, log_id, &path.path)
            }
            LogFieldSelector::ResourceAttribute(path) => {
                let res_id = self.row_to_resource_id(row)?;
                let attrs = self.records.get(ArrowPayloadType::ResourceAttrs)?;
                extract_attr_from_batch(attrs, res_id, &path.path)
            }
            LogFieldSelector::ScopeAttribute(path) => {
                let scope_id = self.row_to_scope_id(row)?;
                let attrs = self.records.get(ArrowPayloadType::ScopeAttrs)?;
                extract_attr_from_batch(attrs, scope_id, &path.path)
            }
        }
    }

    /// Returns `log.id` for `row`, or `None` if `id` is null or the `id` column is absent.
    #[inline]
    #[must_use]
    pub(crate) fn row_to_log_id(&self, row: usize) -> Option<u16> {
        let id_col = self.root.column_by_name(consts::ID)?;
        let id_arr = id_col.as_any().downcast_ref::<UInt16Array>()?;
        id_arr.is_valid(row).then(|| id_arr.value(row))
    }

    /// Returns `resource.id` for `row`.
    #[inline]
    #[must_use]
    pub(crate) fn row_to_resource_id(&self, row: usize) -> Option<u16> {
        let res_col = self.root.column_by_name(consts::RESOURCE)?;
        let res_struct = res_col.as_any().downcast_ref::<StructArray>()?;
        if !res_struct.is_valid(row) {
            return None;
        }
        let id_col = res_struct.column_by_name(consts::ID)?;
        let id_arr = id_col.as_any().downcast_ref::<UInt16Array>()?;
        id_arr.is_valid(row).then(|| id_arr.value(row))
    }

    /// Returns `scope.id` for `row`.
    #[inline]
    #[must_use]
    pub(crate) fn row_to_scope_id(&self, row: usize) -> Option<u16> {
        let scope_col = self.root.column_by_name(consts::SCOPE)?;
        let scope_struct = scope_col.as_any().downcast_ref::<StructArray>()?;
        if !scope_struct.is_valid(row) {
            return None;
        }
        let id_col = scope_struct.column_by_name(consts::ID)?;
        let id_arr = id_col.as_any().downcast_ref::<UInt16Array>()?;
        id_arr.is_valid(row).then(|| id_arr.value(row))
    }

    fn extract_record_field_at_row(
        &self,
        rf: LogRecordField,
        row: usize,
    ) -> Option<ExtractedValue<'a>> {
        match rf {
            LogRecordField::Unspecified => None,
            LogRecordField::Body => {
                let body_col = self.root.column_by_name(consts::BODY)?;
                if !body_col.is_valid(row) {
                    return None;
                }
                if let Some(body_struct) = body_col.as_any().downcast_ref::<StructArray>() {
                    extract_anyval_from_struct(body_struct, row)
                } else {
                    extract_str_from_array(body_col, row)
                        .map(|s| ExtractedValue::Str(Cow::Borrowed(s)))
                }
            }
            LogRecordField::SeverityText => {
                let col = self.root.column_by_name(consts::SEVERITY_TEXT)?;
                let s = extract_str_from_array(col, row)?;
                if s.is_empty() {
                    None
                } else {
                    Some(ExtractedValue::Str(Cow::Borrowed(s)))
                }
            }
            LogRecordField::EventName => {
                let col = self.root.column_by_name(consts::EVENT_NAME)?;
                let s = extract_str_from_array(col, row)?;
                if s.is_empty() {
                    None
                } else {
                    Some(ExtractedValue::Str(Cow::Borrowed(s)))
                }
            }
            LogRecordField::SeverityNumber => {
                let col = self.root.column_by_name(consts::SEVERITY_NUMBER)?;
                let v = extract_i64_from_array(col, row)?;
                if v == 0 {
                    None
                } else {
                    Some(ExtractedValue::Int(v))
                }
            }
            LogRecordField::TraceId => {
                let col = self.root.column_by_name(consts::TRACE_ID)?;
                let bytes = extract_fixed_bytes_from_array(col, row)?;
                let hex_str = format_non_zero_hex(bytes)?;
                Some(ExtractedValue::Str(Cow::Owned(hex_str)))
            }
            LogRecordField::SpanId => {
                let col = self.root.column_by_name(consts::SPAN_ID)?;
                let bytes = extract_fixed_bytes_from_array(col, row)?;
                let hex_str = format_non_zero_hex(bytes)?;
                Some(ExtractedValue::Str(Cow::Owned(hex_str)))
            }
        }
    }

    fn extract_scope_field_at_row(&self, sf: ScopeField, row: usize) -> Option<ExtractedValue<'a>> {
        match sf {
            ScopeField::Unspecified => None,
            ScopeField::SchemaUrl => {
                let col = self.root.column_by_name(consts::SCHEMA_URL)?;
                let s = extract_str_from_array(col, row)?;
                (!s.is_empty()).then_some(ExtractedValue::Str(Cow::Borrowed(s)))
            }
            ScopeField::Name => {
                let scope_col = self.root.column_by_name(consts::SCOPE)?;
                let scope_struct = scope_col.as_any().downcast_ref::<StructArray>()?;
                if !scope_struct.is_valid(row) {
                    return None;
                }
                let col = scope_struct.column_by_name(consts::NAME)?;
                let s = extract_str_from_array(col, row)?;
                (!s.is_empty()).then_some(ExtractedValue::Str(Cow::Borrowed(s)))
            }
            ScopeField::Version => {
                let scope_col = self.root.column_by_name(consts::SCOPE)?;
                let scope_struct = scope_col.as_any().downcast_ref::<StructArray>()?;
                if !scope_struct.is_valid(row) {
                    return None;
                }
                let col = scope_struct.column_by_name(consts::VERSION)?;
                let s = extract_str_from_array(col, row)?;
                (!s.is_empty()).then_some(ExtractedValue::Str(Cow::Borrowed(s)))
            }
        }
    }
}

/// Extracts a `&str` at `row` from a `StringArray` or `DictionaryArray<UInt8 | UInt16, StringArray>`.
#[cfg(test)]
#[inline]
#[must_use]
pub(crate) fn extract_str_from_array(col: &ArrayRef, row: usize) -> Option<&str> {
    if row >= col.len() || !col.is_valid(row) {
        return None;
    }
    if let Some(sa) = col.as_any().downcast_ref::<StringArray>() {
        return Some(sa.value(row));
    }
    if let Some(da) = col.as_any().downcast_ref::<DictionaryArray<UInt8Type>>() {
        let k = da.keys().value(row) as usize;
        let vals = da.values().as_any().downcast_ref::<StringArray>()?;
        return vals.is_valid(k).then(|| vals.value(k));
    }
    if let Some(da) = col.as_any().downcast_ref::<DictionaryArray<UInt16Type>>() {
        let k = da.keys().value(row) as usize;
        let vals = da.values().as_any().downcast_ref::<StringArray>()?;
        return vals.is_valid(k).then(|| vals.value(k));
    }
    None
}

/// Extracts an `i64` at `row` from `Int32Array`, `Int64Array`, or `DictionaryArray<UInt8 | UInt16, Int32 | Int64>`.
#[cfg(test)]
#[inline]
#[must_use]
pub(crate) fn extract_i64_from_array(col: &ArrayRef, row: usize) -> Option<i64> {
    if row >= col.len() || !col.is_valid(row) {
        return None;
    }
    if let Some(a) = col.as_any().downcast_ref::<Int64Array>() {
        return Some(a.value(row));
    }
    if let Some(a) = col.as_any().downcast_ref::<Int32Array>() {
        return Some(i64::from(a.value(row)));
    }
    if let Some(da) = col.as_any().downcast_ref::<DictionaryArray<UInt8Type>>() {
        let k = da.keys().value(row) as usize;
        if let Some(vals) = da.values().as_any().downcast_ref::<Int64Array>() {
            return vals.is_valid(k).then(|| vals.value(k));
        }
        if let Some(vals) = da.values().as_any().downcast_ref::<Int32Array>() {
            return vals.is_valid(k).then(|| i64::from(vals.value(k)));
        }
    }
    if let Some(da) = col.as_any().downcast_ref::<DictionaryArray<UInt16Type>>() {
        let k = da.keys().value(row) as usize;
        if let Some(vals) = da.values().as_any().downcast_ref::<Int64Array>() {
            return vals.is_valid(k).then(|| vals.value(k));
        }
        if let Some(vals) = da.values().as_any().downcast_ref::<Int32Array>() {
            return vals.is_valid(k).then(|| i64::from(vals.value(k)));
        }
    }
    None
}

/// Extracts a `&[u8]` at `row` from a `BinaryArray` or `DictionaryArray<UInt8 | UInt16, BinaryArray>`.
#[cfg(test)]
#[inline]
#[must_use]
pub(crate) fn extract_bytes_from_array(col: &ArrayRef, row: usize) -> Option<&[u8]> {
    if row >= col.len() || !col.is_valid(row) {
        return None;
    }
    if let Some(ba) = col.as_any().downcast_ref::<BinaryArray>() {
        return Some(ba.value(row));
    }
    if let Some(da) = col.as_any().downcast_ref::<DictionaryArray<UInt8Type>>() {
        let k = da.keys().value(row) as usize;
        let vals = da.values().as_any().downcast_ref::<BinaryArray>()?;
        return vals.is_valid(k).then(|| vals.value(k));
    }
    if let Some(da) = col.as_any().downcast_ref::<DictionaryArray<UInt16Type>>() {
        let k = da.keys().value(row) as usize;
        let vals = da.values().as_any().downcast_ref::<BinaryArray>()?;
        return vals.is_valid(k).then(|| vals.value(k));
    }
    None
}

/// Extracts a fixed-size byte slice at `row` from `FixedSizeBinaryArray` or `DictionaryArray`.
#[cfg(test)]
#[inline]
#[must_use]
pub(crate) fn extract_fixed_bytes_from_array(col: &ArrayRef, row: usize) -> Option<&[u8]> {
    if row >= col.len() || !col.is_valid(row) {
        return None;
    }
    if let Some(fsb) = col.as_any().downcast_ref::<FixedSizeBinaryArray>() {
        return Some(fsb.value(row));
    }
    if let Some(da) = col.as_any().downcast_ref::<DictionaryArray<UInt8Type>>() {
        let k = da.keys().value(row) as usize;
        let vals = da
            .values()
            .as_any()
            .downcast_ref::<FixedSizeBinaryArray>()?;
        return vals.is_valid(k).then(|| vals.value(k));
    }
    if let Some(da) = col.as_any().downcast_ref::<DictionaryArray<UInt16Type>>() {
        let k = da.keys().value(row) as usize;
        let vals = da
            .values()
            .as_any()
            .downcast_ref::<FixedSizeBinaryArray>()?;
        return vals.is_valid(k).then(|| vals.value(k));
    }
    None
}

/// Extracts an [`ExtractedValue`] at `row` from pre-resolved OTAP [`AnyValueArrays`].
///
/// Callers reading from a nullable [`StructArray`] (such as `logs.body`) must check
/// `struct_arr.is_valid(row)` before calling this helper.
#[inline]
#[must_use]
pub(crate) fn extract_anyval<'a>(
    arrays: &AnyValueArrays<'a>,
    row: usize,
) -> Option<ExtractedValue<'a>> {
    if row >= arrays.attr_type.len() || !arrays.attr_type.is_valid(row) {
        return None;
    }
    let vtype = AttributeValueType::try_from(arrays.attr_type.value(row)).ok()?;
    match vtype {
        AttributeValueType::Empty => None,
        // Per pdata's `AnyValuesRecordsBuilder` (`default_values_optional: true`) and
        // `ResolvedAnyValue::resolve`, omitted or null str/int/double/bytes slots encode
        // their respective type defaults (`""`, `0`, `0.0`, `&[]`).
        AttributeValueType::Str => Some(ExtractedValue::Str(Cow::Borrowed(
            arrays
                .attr_str
                .as_ref()
                .and_then(|col| col.str_at(row))
                .unwrap_or(""),
        ))),
        AttributeValueType::Int => Some(ExtractedValue::Int(
            arrays
                .attr_int
                .as_ref()
                .and_then(|col| col.value_at(row))
                .unwrap_or(0),
        )),
        AttributeValueType::Double => Some(ExtractedValue::Double(
            arrays
                .attr_double
                .and_then(|da| da.is_valid(row).then(|| da.value(row)))
                .unwrap_or(0.0),
        )),
        AttributeValueType::Bool => {
            let ba = arrays.attr_bool?;
            ba.is_valid(row)
                .then(|| ExtractedValue::Bool(ba.value(row)))
        }
        AttributeValueType::Bytes => Some(ExtractedValue::Bytes(Cow::Borrowed(
            arrays
                .attr_bytes
                .as_ref()
                .and_then(|col| col.slice_at(row))
                .unwrap_or(&[]),
        ))),
        AttributeValueType::Map | AttributeValueType::Slice => {
            let bytes = arrays.attr_ser.as_ref()?.slice_at(row)?;
            decode_cbor_value(bytes)
        }
    }
}

/// Extracts an `ExtractedValue` at `row` from a `logs.body` `StructArray`.
#[cfg(test)]
#[must_use]
pub(crate) fn extract_anyval_from_struct(
    struct_arr: &StructArray,
    row: usize,
) -> Option<ExtractedValue<'_>> {
    if !struct_arr.is_valid(row) {
        return None;
    }
    let arrays = AnyValueArrays::try_from(struct_arr).ok()?;
    extract_anyval(&arrays, row)
}

/// Extracts an `ExtractedValue` at `row` from an attribute `RecordBatch` (`LogAttrs`, `ResourceAttrs`, `ScopeAttrs`).
#[cfg(test)]
#[must_use]
pub(crate) fn extract_anyval_from_attr_batch(
    rb: &RecordBatch,
    row: usize,
) -> Option<ExtractedValue<'_>> {
    let arrays = AnyValueArrays::try_from(rb).ok()?;
    extract_anyval(&arrays, row)
}

/// Pre-resolved `parent_id` column accessor supporting native and `UInt8`/`UInt16`
/// dictionary-encoded `UInt16` and `UInt32` arrays without per-row lookups or downcasts.
///
/// Callers must first decode transport-optimized IDs
/// (`OtapArrowRecords::decode_transport_optimized_ids()`) so `parent_id` values are plain IDs.
pub(crate) enum ParentIdColumn<'a> {
    UInt16(MaybeDictArrayAccessor<'a, UInt16Array>),
    UInt32(MaybeDictArrayAccessor<'a, UInt32Array>),
}

impl<'a> ParentIdColumn<'a> {
    /// Resolves the `parent_id` column once for an attribute `RecordBatch`.
    #[must_use]
    pub(crate) fn from_batch(rb: &'a RecordBatch) -> Option<Self> {
        let col = rb.column_by_name(consts::PARENT_ID)?;
        if let Ok(acc) = MaybeDictArrayAccessor::<UInt16Array>::try_new(col) {
            return Some(Self::UInt16(acc));
        }
        if let Ok(acc) = MaybeDictArrayAccessor::<UInt32Array>::try_new(col) {
            return Some(Self::UInt32(acc));
        }
        None
    }

    /// Reads the `parent_id` as `u16` at `row`, returning `None` if out of bounds, null, or out of
    /// `u16` range.
    #[inline]
    #[must_use]
    pub(crate) fn value_at(&self, row: usize) -> Option<u16> {
        match self {
            Self::UInt16(acc) => (row < acc.len()).then(|| acc.value_at(row)).flatten(),
            Self::UInt32(acc) => (row < acc.len())
                .then(|| acc.value_at(row))
                .flatten()
                .and_then(|v| u16::try_from(v).ok()),
        }
    }
}

/// Extracts `parent_id` (`u16`) at `attr_row` from an attribute `RecordBatch`.
#[cfg(test)]
#[inline]
#[must_use]
pub(crate) fn extract_parent_id_u16(rb: &RecordBatch, attr_row: usize) -> Option<u16> {
    ParentIdColumn::from_batch(rb)?.value_at(attr_row)
}

#[cfg(test)]
fn extract_attr_from_batch<'a>(
    rb: &'a RecordBatch,
    target_parent_id: u16,
    path: &[String],
) -> Option<ExtractedValue<'a>> {
    let first_key = path.first()?;
    let key_col = rb.column_by_name(consts::ATTRIBUTE_KEY)?;
    let parent_ids = ParentIdColumn::from_batch(rb)?;
    let num_rows = rb.num_rows();
    for r in 0..num_rows {
        if parent_ids.value_at(r) == Some(target_parent_id)
            && extract_str_from_array(key_col, r) == Some(first_key.as_str())
        {
            let val = extract_anyval_from_attr_batch(rb, r)?;
            if path.len() == 1 {
                return Some(val);
            }
            return navigate_extracted_path(val, &path[1..]);
        }
    }
    None
}

/// Applies a boolean row-keep mask (`DenseBitset` over `0..num_rows`) to an `OtapArrowRecords` batch.
///
/// Only bit positions in `0..num_rows` are consulted; if all rows in `0..num_rows` are set,
/// returns a cheap clone of `batch` without invoking `filter_otap_batch`.
///
/// For partial filtering (when at least one row in `0..num_rows` is dropped), callers must first
/// call `OtapArrowRecords::decode_transport_optimized_ids()` so `filter_otap_batch` matches
/// materialized plain parent/child IDs rather than delta-encoded IDs (consistent with
/// `LogsBatchView`, `ParentIdColumn`, and `pdata::otap::filter::filter_otap_batch`).
pub(crate) fn filter_otap_logs_by_bitmap(
    batch: &OtapArrowRecords,
    keep_rows: &DenseBitset,
    num_rows: usize,
    pool: &mut IdBitmapPool,
) -> Result<OtapArrowRecords, PolicyError> {
    if keep_rows.count_ones_prefix(num_rows) == num_rows {
        return Ok(batch.clone());
    }
    let bool_buf = keep_rows.to_boolean_buffer(num_rows);
    let selection = BooleanArray::new(bool_buf, None);
    filter_otap_batch(&selection, batch, pool).map_err(|e| PolicyError::Evaluation(e.to_string()))
}
