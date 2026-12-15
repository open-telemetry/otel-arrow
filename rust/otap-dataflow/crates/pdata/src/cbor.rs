// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Zero-copy streaming RFC 8949 CBOR cursor shared across OTAP readers.

use std::borrow::Cow;
use std::fmt;

/// CBOR major type 0: unsigned integer.
pub const CBOR_MAJOR_UINT: u8 = 0;
/// CBOR major type 1: negative integer.
pub const CBOR_MAJOR_NINT: u8 = 1;
/// CBOR major type 2: byte string.
pub const CBOR_MAJOR_BYTES: u8 = 2;
/// CBOR major type 3: UTF-8 text string.
pub const CBOR_MAJOR_TEXT: u8 = 3;
/// CBOR major type 4: array.
pub const CBOR_MAJOR_ARRAY: u8 = 4;
/// CBOR major type 5: map.
pub const CBOR_MAJOR_MAP: u8 = 5;
/// CBOR major type 6: semantic tag.
pub const CBOR_MAJOR_TAG: u8 = 6;
/// CBOR major type 7: simple values and IEEE 754 floating-point numbers.
pub const CBOR_MAJOR_SIMPLE: u8 = 7;

/// CBOR indefinite-length break stop code (`0xff`).
pub const CBOR_BREAK: u8 = 0xff;
/// CBOR `null` simple value (`0xf6`).
pub const CBOR_NULL: u8 = 0xf6;

/// Default maximum CBOR nesting depth scanned while validating or skipping items.
///
/// Matches `serde_cbor`'s default recursion limit. Callers that need a tighter limit
/// can construct a cursor with [`CborCursor::with_max_depth`].
pub const DEFAULT_MAX_DEPTH: usize = 128;

/// Error returned when an RFC 8949 CBOR payload is truncated, malformed, or exceeds
/// the cursor's maximum nesting depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CborReadError;

impl fmt::Display for CborReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid or truncated CBOR payload")
    }
}

impl std::error::Error for CborReadError {}

/// Decoded argument following a CBOR initial byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CborArg {
    /// Definite numeric value or item/byte length.
    Val(u64),
    /// Indefinite-length marker (additional info `31`).
    Indefinite,
}

/// Decoded CBOR major type 7 (simple value or IEEE 754 float) item.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CborSimple {
    /// Boolean `false` (additional info `20`).
    False,
    /// Boolean `true` (additional info `21`).
    True,
    /// IEEE 754 binary16 (25), binary32 (26), or binary64 (27) widened to `f64`.
    Float(f64),
    /// CBOR `null` (22, `0xf6`).
    Null,
    /// Valid simple value with no OTLP scalar equivalent (`undefined` 23 or unassigned).
    Other,
}

/// Zero-copy streaming cursor over an RFC 8949 CBOR byte slice.
#[derive(Debug, Clone)]
pub struct CborCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
    max_depth: usize,
}

impl<'a> CborCursor<'a> {
    /// Creates a cursor positioned at byte 0 with [`DEFAULT_MAX_DEPTH`].
    #[inline]
    #[must_use]
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self::with_max_depth(bytes, DEFAULT_MAX_DEPTH)
    }

    /// Creates a cursor positioned at byte 0 with an explicit maximum nesting depth.
    #[inline]
    #[must_use]
    pub const fn with_max_depth(bytes: &'a [u8], max_depth: usize) -> Self {
        Self {
            bytes,
            pos: 0,
            max_depth,
        }
    }

    /// Returns the current byte offset into the input slice.
    #[inline]
    #[must_use]
    pub const fn position(&self) -> usize {
        self.pos
    }

    /// Returns the configured maximum nesting depth.
    #[inline]
    #[must_use]
    pub const fn max_depth(&self) -> usize {
        self.max_depth
    }

    /// Returns the unread tail of the input slice.
    #[inline]
    #[must_use]
    pub fn remaining(&self) -> &'a [u8] {
        self.bytes.get(self.pos..).unwrap_or(&[])
    }

    /// Returns the number of unread bytes remaining.
    #[inline]
    #[must_use]
    pub const fn remaining_len(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    /// Returns `true` when all input bytes have been consumed.
    #[inline]
    #[must_use]
    pub const fn is_at_end(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    /// Peeks at the next byte without advancing the cursor.
    #[inline]
    #[must_use]
    pub fn peek_byte(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    /// Reads and consumes the next byte.
    #[inline]
    pub fn read_byte(&mut self) -> Result<u8, CborReadError> {
        let &b = self.bytes.get(self.pos).ok_or(CborReadError)?;
        self.pos += 1;
        Ok(b)
    }

    /// Reads a CBOR initial byte and returns `(major_type, additional_info)`.
    #[inline]
    pub fn read_head(&mut self) -> Result<(u8, u8), CborReadError> {
        let ib = self.read_byte()?;
        Ok((ib >> 5, ib & 0x1f))
    }

    /// Reads and consumes exactly `len` bytes from the input slice.
    #[inline]
    pub fn take_bytes(&mut self, len: usize) -> Result<&'a [u8], CborReadError> {
        let end = self.pos.checked_add(len).ok_or(CborReadError)?;
        let slice = self.bytes.get(self.pos..end).ok_or(CborReadError)?;
        self.pos = end;
        Ok(slice)
    }

    /// Reads the CBOR argument encoded by additional info `ai`.
    pub fn read_arg(&mut self, ai: u8) -> Result<CborArg, CborReadError> {
        match ai {
            0..=23 => Ok(CborArg::Val(u64::from(ai))),
            24 => Ok(CborArg::Val(u64::from(self.read_byte()?))),
            25 => {
                let b: [u8; 2] = self.take_bytes(2)?.try_into().map_err(|_| CborReadError)?;
                Ok(CborArg::Val(u64::from(u16::from_be_bytes(b))))
            }
            26 => {
                let b: [u8; 4] = self.take_bytes(4)?.try_into().map_err(|_| CborReadError)?;
                Ok(CborArg::Val(u64::from(u32::from_be_bytes(b))))
            }
            27 => {
                let b: [u8; 8] = self.take_bytes(8)?.try_into().map_err(|_| CborReadError)?;
                Ok(CborArg::Val(u64::from_be_bytes(b)))
            }
            31 => Ok(CborArg::Indefinite),
            _ => Err(CborReadError),
        }
    }

    /// Reads a major type 0 unsigned integer body, returning `Ok(None)` if it exceeds `i64::MAX`.
    pub fn read_uint_i64(&mut self, ai: u8) -> Result<Option<i64>, CborReadError> {
        match self.read_arg(ai)? {
            CborArg::Val(n) => Ok(i64::try_from(n).ok()),
            CborArg::Indefinite => Err(CborReadError),
        }
    }

    /// Reads a major type 1 negative integer body, returning `Ok(None)` if it is below `i64::MIN`.
    pub fn read_nint_i64(&mut self, ai: u8) -> Result<Option<i64>, CborReadError> {
        match self.read_arg(ai)? {
            CborArg::Val(n) => Ok(i64::try_from(n).ok().and_then(|v| (-1i64).checked_sub(v))),
            CborArg::Indefinite => Err(CborReadError),
        }
    }

    /// Reads a definite- or indefinite-length major type 2 byte string body.
    ///
    /// Definite-length byte strings are borrowed without allocation; indefinite-length byte
    /// strings concatenate their definite chunks into an owned `Vec<u8>`.
    pub fn read_bytes(&mut self, ai: u8) -> Result<Cow<'a, [u8]>, CborReadError> {
        match self.read_arg(ai)? {
            CborArg::Val(n) => {
                let len = usize::try_from(n).map_err(|_| CborReadError)?;
                Ok(Cow::Borrowed(self.take_bytes(len)?))
            }
            CborArg::Indefinite => {
                let mut buf = Vec::new();
                loop {
                    match self.peek_byte() {
                        Some(CBOR_BREAK) => {
                            self.pos += 1;
                            return Ok(Cow::Owned(buf));
                        }
                        Some(_) => {
                            let (major, cai) = self.read_head()?;
                            if major != CBOR_MAJOR_BYTES {
                                return Err(CborReadError);
                            }
                            let CborArg::Val(n) = self.read_arg(cai)? else {
                                return Err(CborReadError);
                            };
                            let len = usize::try_from(n).map_err(|_| CborReadError)?;
                            buf.extend_from_slice(self.take_bytes(len)?);
                        }
                        None => return Err(CborReadError),
                    }
                }
            }
        }
    }

    /// Reads a definite-length byte string as a borrowed slice without allocating.
    ///
    /// For indefinite-length byte strings, validates and skips all chunks and returns `Ok(None)`.
    pub fn read_borrowed_bytes(&mut self, ai: u8) -> Result<Option<&'a [u8]>, CborReadError> {
        match self.read_arg(ai)? {
            CborArg::Val(n) => {
                let len = usize::try_from(n).map_err(|_| CborReadError)?;
                Ok(Some(self.take_bytes(len)?))
            }
            CborArg::Indefinite => {
                self.skip_indefinite_string_chunks(CBOR_MAJOR_BYTES, false)?;
                Ok(None)
            }
        }
    }

    /// Reads a definite- or indefinite-length major type 3 UTF-8 text string body.
    ///
    /// Validates UTF-8 on every chunk per RFC 8949 Sections 3.1 and 3.2.3. Definite-length strings
    /// are borrowed without allocation.
    pub fn read_text(&mut self, ai: u8) -> Result<Cow<'a, str>, CborReadError> {
        match self.read_arg(ai)? {
            CborArg::Val(n) => {
                let len = usize::try_from(n).map_err(|_| CborReadError)?;
                let slice = self.take_bytes(len)?;
                let s = std::str::from_utf8(slice).map_err(|_| CborReadError)?;
                Ok(Cow::Borrowed(s))
            }
            CborArg::Indefinite => {
                let mut buf = String::new();
                loop {
                    match self.peek_byte() {
                        Some(CBOR_BREAK) => {
                            self.pos += 1;
                            return Ok(Cow::Owned(buf));
                        }
                        Some(_) => {
                            let (major, cai) = self.read_head()?;
                            if major != CBOR_MAJOR_TEXT {
                                return Err(CborReadError);
                            }
                            let CborArg::Val(n) = self.read_arg(cai)? else {
                                return Err(CborReadError);
                            };
                            let len = usize::try_from(n).map_err(|_| CborReadError)?;
                            let slice = self.take_bytes(len)?;
                            let s = std::str::from_utf8(slice).map_err(|_| CborReadError)?;
                            buf.push_str(s);
                        }
                        None => return Err(CborReadError),
                    }
                }
            }
        }
    }

    /// Reads a definite-length major type 3 text string as a borrowed raw byte slice without
    /// checking UTF-8 or allocating.
    ///
    /// For indefinite-length text strings, validates UTF-8 and skips all chunks, returning
    /// `Ok(None)`. Used by OTAP views so UTF-8 validation stays with downstream `Str` consumers
    /// instead of ending iteration early.
    pub(crate) fn read_borrowed_text_bytes(
        &mut self,
        ai: u8,
    ) -> Result<Option<&'a [u8]>, CborReadError> {
        match self.read_arg(ai)? {
            CborArg::Val(n) => {
                let len = usize::try_from(n).map_err(|_| CborReadError)?;
                Ok(Some(self.take_bytes(len)?))
            }
            CborArg::Indefinite => {
                self.skip_indefinite_string_chunks(CBOR_MAJOR_TEXT, true)?;
                Ok(None)
            }
        }
    }

    /// Reads a definite-length UTF-8 text string as a borrowed `&str` without allocating.
    ///
    /// For indefinite-length text strings, validates UTF-8 and skips all chunks, returning
    /// `Ok(None)`.
    pub fn read_borrowed_text(&mut self, ai: u8) -> Result<Option<&'a str>, CborReadError> {
        self.read_borrowed_text_bytes(ai)?
            .map(|slice| std::str::from_utf8(slice).map_err(|_| CborReadError))
            .transpose()
    }

    /// Reads a major type 7 simple value or IEEE 754 float body (binary16, binary32, or binary64).
    ///
    /// Rejects ill-formed 1-byte simple values below 32 (RFC 8949 Section 3.3) and reserved
    /// additional info values `28..=31`.
    pub fn read_simple_or_float(&mut self, ai: u8) -> Result<CborSimple, CborReadError> {
        match ai {
            0..=19 | 23 => Ok(CborSimple::Other),
            20 => Ok(CborSimple::False),
            21 => Ok(CborSimple::True),
            22 => Ok(CborSimple::Null),
            24 => {
                let v = self.read_byte()?;
                if v < 32 {
                    Err(CborReadError)
                } else {
                    Ok(CborSimple::Other)
                }
            }
            25 => {
                let b: [u8; 2] = self.take_bytes(2)?.try_into().map_err(|_| CborReadError)?;
                Ok(CborSimple::Float(decode_f16(u16::from_be_bytes(b))))
            }
            26 => {
                let b: [u8; 4] = self.take_bytes(4)?.try_into().map_err(|_| CborReadError)?;
                Ok(CborSimple::Float(f64::from(f32::from_be_bytes(b))))
            }
            27 => {
                let b: [u8; 8] = self.take_bytes(8)?.try_into().map_err(|_| CborReadError)?;
                Ok(CborSimple::Float(f64::from_be_bytes(b)))
            }
            _ => Err(CborReadError),
        }
    }

    fn skip_indefinite_string_chunks(
        &mut self,
        expected_major: u8,
        validate_utf8: bool,
    ) -> Result<(), CborReadError> {
        loop {
            match self.peek_byte() {
                Some(CBOR_BREAK) => {
                    self.pos += 1;
                    return Ok(());
                }
                Some(_) => {
                    let (major, cai) = self.read_head()?;
                    if major != expected_major {
                        return Err(CborReadError);
                    }
                    let CborArg::Val(n) = self.read_arg(cai)? else {
                        return Err(CborReadError);
                    };
                    let len = usize::try_from(n).map_err(|_| CborReadError)?;
                    let slice = self.take_bytes(len)?;
                    if validate_utf8 && expected_major == CBOR_MAJOR_TEXT {
                        let _ = std::str::from_utf8(slice).map_err(|_| CborReadError)?;
                    }
                }
                None => return Err(CborReadError),
            }
        }
    }

    fn skip_string_body(
        &mut self,
        major: u8,
        ai: u8,
        validate_utf8: bool,
    ) -> Result<(), CborReadError> {
        match self.read_arg(ai)? {
            CborArg::Val(n) => {
                let len = usize::try_from(n).map_err(|_| CborReadError)?;
                let slice = self.take_bytes(len)?;
                if validate_utf8 && major == CBOR_MAJOR_TEXT {
                    let _ = std::str::from_utf8(slice).map_err(|_| CborReadError)?;
                }
                Ok(())
            }
            CborArg::Indefinite => self.skip_indefinite_string_chunks(major, validate_utf8),
        }
    }

    fn skip_array_body_inner(
        &mut self,
        ai: u8,
        depth: usize,
        validate_utf8: bool,
    ) -> Result<usize, CborReadError> {
        if depth >= self.max_depth {
            return Err(CborReadError);
        }
        let mut max_child = 0usize;
        match self.read_arg(ai)? {
            CborArg::Val(count) => {
                let count = usize::try_from(count).map_err(|_| CborReadError)?;
                if count > self.remaining_len() {
                    return Err(CborReadError);
                }
                for _ in 0..count {
                    max_child = max_child.max(self.measure_depth_inner(depth + 1, validate_utf8)?);
                }
            }
            CborArg::Indefinite => loop {
                match self.peek_byte() {
                    Some(CBOR_BREAK) => {
                        self.pos += 1;
                        break;
                    }
                    Some(_) => {
                        max_child =
                            max_child.max(self.measure_depth_inner(depth + 1, validate_utf8)?);
                    }
                    None => return Err(CborReadError),
                }
            },
        }
        Ok(max_child)
    }

    fn skip_map_body_inner(
        &mut self,
        ai: u8,
        depth: usize,
        validate_utf8: bool,
    ) -> Result<usize, CborReadError> {
        if depth >= self.max_depth {
            return Err(CborReadError);
        }
        let mut max_child = 0usize;
        match self.read_arg(ai)? {
            CborArg::Val(pairs) => {
                let pairs = usize::try_from(pairs).map_err(|_| CborReadError)?;
                if pairs > self.remaining_len() / 2 {
                    return Err(CborReadError);
                }
                for _ in 0..pairs {
                    max_child = max_child.max(self.measure_depth_inner(depth + 1, validate_utf8)?);
                    max_child = max_child.max(self.measure_depth_inner(depth + 1, validate_utf8)?);
                }
            }
            CborArg::Indefinite => loop {
                match self.peek_byte() {
                    Some(CBOR_BREAK) => {
                        self.pos += 1;
                        break;
                    }
                    Some(_) => {
                        max_child =
                            max_child.max(self.measure_depth_inner(depth + 1, validate_utf8)?);
                        max_child =
                            max_child.max(self.measure_depth_inner(depth + 1, validate_utf8)?);
                    }
                    None => return Err(CborReadError),
                }
            },
        }
        Ok(max_child)
    }

    fn measure_depth_inner(
        &mut self,
        depth: usize,
        validate_utf8: bool,
    ) -> Result<usize, CborReadError> {
        if depth >= self.max_depth {
            return Err(CborReadError);
        }
        let (major, ai) = self.read_head()?;
        match major {
            CBOR_MAJOR_UINT | CBOR_MAJOR_NINT => match self.read_arg(ai)? {
                CborArg::Val(_) => Ok(1),
                CborArg::Indefinite => Err(CborReadError),
            },
            CBOR_MAJOR_BYTES | CBOR_MAJOR_TEXT => {
                self.skip_string_body(major, ai, validate_utf8)?;
                Ok(1)
            }
            CBOR_MAJOR_ARRAY => Ok(1 + self.skip_array_body_inner(ai, depth, validate_utf8)?),
            CBOR_MAJOR_MAP => Ok(1 + self.skip_map_body_inner(ai, depth, validate_utf8)?),
            CBOR_MAJOR_TAG => match self.read_arg(ai)? {
                CborArg::Val(_) => Ok(1 + self.measure_depth_inner(depth + 1, validate_utf8)?),
                CborArg::Indefinite => Err(CborReadError),
            },
            CBOR_MAJOR_SIMPLE => {
                let _ = self.read_simple_or_float(ai)?;
                Ok(1)
            }
            _ => Err(CborReadError),
        }
    }

    /// Validates and skips the body of an array at nesting `depth`, returning the maximum child
    /// depth (`0` for an empty array).
    pub fn skip_array_body(&mut self, ai: u8, depth: usize) -> Result<usize, CborReadError> {
        self.skip_array_body_inner(ai, depth, true)
    }

    /// Validates and skips the body of a map at nesting `depth`, returning the maximum child depth
    /// (`0` for an empty map).
    pub fn skip_map_body(&mut self, ai: u8, depth: usize) -> Result<usize, CborReadError> {
        self.skip_map_body_inner(ai, depth, true)
    }

    /// Skips the body of an array at nesting `depth`, validating CBOR framing, lengths, and depth
    /// without checking UTF-8 on descendant text payloads.
    pub(crate) fn skip_array_body_structure(
        &mut self,
        ai: u8,
        depth: usize,
    ) -> Result<(), CborReadError> {
        self.skip_array_body_inner(ai, depth, false).map(|_| ())
    }

    /// Skips the body of a map at nesting `depth`, validating CBOR framing, lengths, and depth
    /// without checking UTF-8 on descendant text payloads.
    pub(crate) fn skip_map_body_structure(
        &mut self,
        ai: u8,
        depth: usize,
    ) -> Result<(), CborReadError> {
        self.skip_map_body_inner(ai, depth, false).map(|_| ())
    }

    /// Validates and skips one CBOR item starting at depth 0, returning its nesting depth (`>= 1`).
    pub fn measure_depth(&mut self) -> Result<usize, CborReadError> {
        self.measure_depth_at(0)
    }

    /// Validates and skips one CBOR item at `depth`, returning its subtree nesting depth (`>= 1`).
    pub fn measure_depth_at(&mut self, depth: usize) -> Result<usize, CborReadError> {
        self.measure_depth_inner(depth, true)
    }

    /// Validates and skips one CBOR item starting at depth 0.
    pub fn skip_item(&mut self) -> Result<(), CborReadError> {
        self.skip_item_at(0)
    }

    /// Validates and skips one CBOR item starting at `depth`.
    pub fn skip_item_at(&mut self, depth: usize) -> Result<(), CborReadError> {
        self.measure_depth_at(depth).map(|_| ())
    }

    /// Compares a CBOR map key against `target` without allocating (including indefinite-length
    /// UTF-8 text keys), validating and skipping non-text keys as non-matching.
    pub fn match_text_key(&mut self, target: &str, depth: usize) -> Result<bool, CborReadError> {
        if depth >= self.max_depth {
            return Err(CborReadError);
        }
        let ib = self.peek_byte().ok_or(CborReadError)?;
        if (ib >> 5) != CBOR_MAJOR_TEXT {
            self.skip_item_at(depth)?;
            return Ok(false);
        }
        let _ = self.read_byte()?;
        match self.read_arg(ib & 0x1f)? {
            CborArg::Val(n) => {
                let len = usize::try_from(n).map_err(|_| CborReadError)?;
                let slice = self.take_bytes(len)?;
                let s = std::str::from_utf8(slice).map_err(|_| CborReadError)?;
                Ok(s == target)
            }
            CborArg::Indefinite => {
                let target_bytes = target.as_bytes();
                let mut offset = 0usize;
                let mut matches = true;
                loop {
                    match self.peek_byte() {
                        Some(CBOR_BREAK) => {
                            self.pos += 1;
                            return Ok(matches && offset == target_bytes.len());
                        }
                        Some(_) => {
                            let (major, cai) = self.read_head()?;
                            if major != CBOR_MAJOR_TEXT {
                                return Err(CborReadError);
                            }
                            let CborArg::Val(n) = self.read_arg(cai)? else {
                                return Err(CborReadError);
                            };
                            let len = usize::try_from(n).map_err(|_| CborReadError)?;
                            let slice = self.take_bytes(len)?;
                            let _ = std::str::from_utf8(slice).map_err(|_| CborReadError)?;
                            if matches {
                                if let Some(end) = offset.checked_add(slice.len())
                                    && target_bytes.get(offset..end) == Some(slice)
                                {
                                    offset = end;
                                } else {
                                    matches = false;
                                }
                            }
                        }
                        None => return Err(CborReadError),
                    }
                }
            }
        }
    }
}

/// Decodes an IEEE 754 binary16 (half-precision) bit pattern into an `f64`.
///
/// NaN values preserve their sign bit and payload while setting the quiet NaN bit, matching
/// IEEE 754 widening and `half::f16::to_f64`.
#[must_use]
pub fn decode_f16(bits: u16) -> f64 {
    let sign = (bits & 0x8000) != 0;
    let exp = (bits >> 10) & 0x1f;
    let mant = bits & 0x03ff;

    if exp == 0 {
        let val = if mant == 0 {
            0.0
        } else {
            // Subnormal binary16: mant * 2^-24 (f64 biased exponent 1023 - 24 = 999).
            f64::from(mant) * f64::from_bits(999u64 << 52)
        };
        if sign { -val } else { val }
    } else if exp == 31 {
        if mant == 0 {
            if sign {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            }
        } else {
            let f64_sign = u64::from(bits & 0x8000) << 48;
            let f64_mant = u64::from(mant) << 42;
            f64::from_bits(f64_sign | 0x7ff8_0000_0000_0000 | f64_mant)
        }
    } else {
        let f64_sign = u64::from(bits & 0x8000) << 48;
        let f64_exp = (u64::from(exp) + 1008) << 52;
        let f64_mant = u64::from(mant) << 42;
        f64::from_bits(f64_sign | f64_exp | f64_mant)
    }
}

/// Measures the nesting depth (`1..=max_depth`) of a single well-formed CBOR item with no
/// trailing bytes (`1` for scalars and empty containers; `1 + max_child_depth` for non-empty
/// containers and tags).
#[must_use]
pub fn item_depth(bytes: &[u8], max_depth: usize) -> Option<usize> {
    let mut cursor = CborCursor::with_max_depth(bytes, max_depth);
    let depth = cursor.measure_depth().ok()?;
    cursor.is_at_end().then_some(depth)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: Decode IEEE 754 binary16 bit patterns covering zeros, normal numbers, subnormals, infinities, and NaN.
    /// Guarantees: `decode_f16` preserves signed zero, exact subnormal scaling, and IEEE 754 special values when widening to `f64`.
    #[test]
    fn test_decode_f16_values() {
        assert_eq!(decode_f16(0x0000).to_bits(), 0.0f64.to_bits());
        assert_eq!(decode_f16(0x8000).to_bits(), (-0.0f64).to_bits());
        assert_eq!(decode_f16(0x3c00), 1.0);
        assert_eq!(decode_f16(0x3e00), 1.5);
        assert_eq!(decode_f16(0xc000), -2.0);
        assert_eq!(decode_f16(0x0001), 2.0f64.powi(-24));
        assert_eq!(decode_f16(0x8001), -(2.0f64.powi(-24)));
        assert_eq!(decode_f16(0x7c00), f64::INFINITY);
        assert_eq!(decode_f16(0xfc00), f64::NEG_INFINITY);
        assert_eq!(decode_f16(0x7e00).to_bits(), 0x7ff8_0000_0000_0000);
        assert_eq!(decode_f16(0x7e01).to_bits(), 0x7ff8_0400_0000_0000);
        assert_eq!(decode_f16(0xfe01).to_bits(), 0xfff8_0400_0000_0000);
        assert_eq!(decode_f16(0x7c01).to_bits(), 0x7ff8_0400_0000_0000);
        assert_eq!(decode_f16(0xfc01).to_bits(), 0xfff8_0400_0000_0000);
    }

    /// Scenario: Read unsigned and negative CBOR integers at `i64` limits and validate major type 7 simple values and half-precision floats.
    /// Guarantees: `i64::MAX`/`i64::MIN` decode exactly, out-of-range integers return `Ok(None)`, ill-formed 1-byte simple values (`< 32`) and truncated floats fail closed, and valid simple values (`>= 32`) are accepted.
    #[test]
    fn test_integer_bounds_and_simple_values() {
        let mut c = CborCursor::new(&[0x1b, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
        let (major, ai) = c.read_head().unwrap();
        assert_eq!(major, CBOR_MAJOR_UINT);
        assert_eq!(c.read_uint_i64(ai), Ok(Some(i64::MAX)));

        let mut c = CborCursor::new(&[0x1b, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let (_, ai) = c.read_head().unwrap();
        assert_eq!(c.read_uint_i64(ai), Ok(None));

        let mut c = CborCursor::new(&[0x3b, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
        let (major, ai) = c.read_head().unwrap();
        assert_eq!(major, CBOR_MAJOR_NINT);
        assert_eq!(c.read_nint_i64(ai), Ok(Some(i64::MIN)));

        let mut c = CborCursor::new(&[0x3b, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let (_, ai) = c.read_head().unwrap();
        assert_eq!(c.read_nint_i64(ai), Ok(None));

        // RFC 8949 Section 3.3: 1-byte simple value < 32 is ill-formed; >= 32 is valid unassigned.
        assert_eq!(item_depth(&[0xf8, 0x1f], DEFAULT_MAX_DEPTH), None);
        assert_eq!(item_depth(&[0xf8, 0x20], DEFAULT_MAX_DEPTH), Some(1));
        assert_eq!(item_depth(&[0xf9, 0x3e, 0x00], DEFAULT_MAX_DEPTH), Some(1));
        assert_eq!(item_depth(&[0xf9, 0x3e], DEFAULT_MAX_DEPTH), None);
    }

    /// Scenario: Parse indefinite text/byte strings, match text keys without allocating, and validate malformed CBOR inputs and depth guards.
    /// Guarantees: Indefinite strings concatenate or skip cleanly, invalid UTF-8, trailing bytes, forged container counts, malformed indefinite encodings, and depth overflows all fail closed.
    #[test]
    fn test_strings_match_text_key_and_validation() {
        let indef_text = [0x7f, 0x61, b'a', 0x62, b'b', b'c', 0xff];
        let mut c = CborCursor::new(&indef_text);
        let (_, ai) = c.read_head().unwrap();
        assert_eq!(c.read_text(ai), Ok(Cow::Owned("abc".to_owned())));
        assert!(c.is_at_end());

        let mut c = CborCursor::new(&indef_text);
        let (_, ai) = c.read_head().unwrap();
        assert_eq!(c.read_borrowed_text(ai), Ok(None));
        assert!(c.is_at_end());

        let mut c = CborCursor::new(&indef_text);
        assert_eq!(c.match_text_key("abc", 0), Ok(true));
        let mut c = CborCursor::new(&indef_text);
        assert_eq!(c.match_text_key("ab", 0), Ok(false));

        // Invalid UTF-8 fails closed in strict skip_item, while structural container skips advance
        // past framing without checking UTF-8 (still enforcing bounds, simple values, and depth).
        assert_eq!(
            CborCursor::new(&[0x62, 0xff, 0xfe]).skip_item(),
            Err(CborReadError)
        );
        let mut structural = CborCursor::new(&[0x62, 0xff, 0xfe]);
        assert_eq!(structural.skip_array_body_structure(1, 0), Ok(()));
        assert!(structural.is_at_end());
        assert_eq!(
            CborCursor::new(&[0x62, 0xff]).skip_array_body_structure(1, 0),
            Err(CborReadError)
        );
        assert_eq!(
            CborCursor::new(&[0xf8, 0x1f]).skip_array_body_structure(1, 0),
            Err(CborReadError)
        );
        // Trailing bytes are rejected by item_depth while skip_item consumes only the first item.
        let mut c = CborCursor::new(&[0x01, 0x02]);
        assert_eq!(c.skip_item(), Ok(()));
        assert_eq!(c.position(), 1);
        assert_eq!(item_depth(&[0x01, 0x02], DEFAULT_MAX_DEPTH), None);
        // Forged container count rejected upfront.
        assert_eq!(
            CborCursor::new(&[0x9a, 0x00, 0x10, 0x00, 0x00, 0x01]).skip_item(),
            Err(CborReadError)
        );
        assert_eq!(
            CborCursor::new(&[0xba, 0x00, 0x10, 0x00, 0x00, 0x61, b'k', 0x01]).skip_item(),
            Err(CborReadError)
        );
        // Semantic tag counts toward nesting depth.
        assert_eq!(item_depth(&[0xc1, 0x01], 2), Some(2));
        assert_eq!(item_depth(&[0xc1, 0x01], 1), None);
        // match_text_key, skip_array_body, and skip_map_body all enforce max_depth.
        let mut c = CborCursor::with_max_depth(&[0x61, b'a'], 1);
        assert_eq!(c.match_text_key("a", 1), Err(CborReadError));
        let mut c = CborCursor::with_max_depth(&[], 1);
        assert_eq!(c.skip_array_body(0, 1), Err(CborReadError));
        assert_eq!(c.skip_map_body(0, 1), Err(CborReadError));
        assert_eq!(c.skip_array_body(1, usize::MAX), Err(CborReadError));
        assert_eq!(c.skip_map_body(1, usize::MAX), Err(CborReadError));

        // Indefinite byte strings: owned concatenation vs. zero-alloc borrowed skip.
        let indef_bytes = [0x5f, 0x42, 0xde, 0xad, 0x41, 0xef, 0xff];
        let mut c = CborCursor::new(&indef_bytes);
        let (_, ai) = c.read_head().unwrap();
        assert_eq!(c.read_bytes(ai), Ok(Cow::Owned(vec![0xde, 0xad, 0xef])));
        assert!(c.is_at_end());
        let mut c = CborCursor::new(&indef_bytes);
        let (_, ai) = c.read_head().unwrap();
        assert_eq!(c.read_borrowed_bytes(ai), Ok(None));
        assert!(c.is_at_end());

        // Malformed indefinite strings (mixed chunk type, nested indefinite, split UTF-8,
        // unterminated), odd-length indefinite map, and stray break byte all fail closed.
        for malformed in [
            [0x5f, 0x61, b'a', 0xff].as_slice(),
            [0x7f, 0x7f, 0xff, 0xff].as_slice(),
            [0x7f, 0x61, 0xc3, 0x61, 0xa9, 0xff].as_slice(),
            [0x7f, 0x61, b'a'].as_slice(),
            [0xbf, 0x61, b'a', 0xff].as_slice(),
            [0xff].as_slice(),
        ] {
            assert_eq!(CborCursor::new(malformed).skip_item(), Err(CborReadError));
        }
    }
}
