// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Containerd CRI partial-line (`P`/`F`) reassembly.
//!
//! Each physical line in a CRI container log has the format:
//! `<RFC3339-timestamp> <stdout|stderr> <P|F[:ext]> <payload>`.
//!
//! This framer parses the CRI header on each bounded physical line,
//! reassembles consecutive same-stream `P` chunks followed by the terminating
//! `F` chunk into one logical line (preserving the first chunk's timestamp and
//! stream header and flipping `P` to `F` upon completion), and optionally runs
//! multiline boundary matching against the reassembled CRI message body.

use super::decoder::{DecodeError, Encoding, OnDecodeError, SourceRange};
use super::framer::{
    LineBody, LineConfig, LineContinuation, LineEnding, LineError, LineFrame, LineFramer,
    LineStart, OversizeBehavior, PartialCompletion,
};
use super::multiline::{
    GroupingMode, RecordCompletion, RecordContinuation, RecordEnding, RecordFragment, RecordFrame,
    RecordStart, RecordStep,
};
use super::multiline_pattern::PatternMode;
use super::multiline_pattern::{BoundaryMatcher, BoundaryPattern, PatternError, PatternInput};
use thiserror::Error;

const INITIAL_BUF_CAPACITY: usize = 64;
const RECENT_BYTES_CAPACITY: usize = 136;

/// Containerd CRI output stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CriStream {
    /// Standard output stream (`stdout`).
    Stdout,
    /// Standard error stream (`stderr`).
    Stderr,
}

/// Parsed offsets for a single CRI header within a line buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ParsedCriHeader {
    /// Output stream (`stdout` or `stderr`).
    pub stream: CriStream,
    /// True for `P` (partial) frames, false for `F` (full) frames.
    pub is_partial: bool,
    /// Byte index of the `'P'` or `'F'` flag within the line.
    pub flag_offset: usize,
    /// Byte index where the message payload starts (after `<tag> ` or at end-of-line).
    pub payload_offset: usize,
    /// True when the line included the space delimiter after `<tag>`.
    pub has_space_after_tag: bool,
}

/// Parse a containerd CRI line header from raw UTF-8/ASCII bytes.
///
/// Expected format: `<timestamp> <stdout|stderr> <P|F[:ext]>[ <payload>]`.
/// Returns `None` for lines that do not match the CRI header grammar.
#[must_use]
pub fn parse_cri_header(line: &[u8]) -> Option<ParsedCriHeader> {
    let sp1 = memchr::memchr(b' ', line)?;
    if !is_cri_timestamp(&line[..sp1]) {
        return None;
    }
    let after_ts = sp1 + 1;
    let rest1 = line.get(after_ts..)?;
    let sp2 = memchr::memchr(b' ', rest1)?;
    let stream = match &rest1[..sp2] {
        b"stdout" => CriStream::Stdout,
        b"stderr" => CriStream::Stderr,
        _ => return None,
    };
    let flag_offset = after_ts + sp2 + 1;
    let rest2 = line.get(flag_offset..)?;
    let (tag, payload_offset, has_space_after_tag) = match memchr::memchr(b' ', rest2) {
        Some(sp3) => (&rest2[..sp3], flag_offset + sp3 + 1, true),
        None => {
            // LineFramer strips only '\n', so CRLF empty-payload lines leave a trailing '\r'.
            (
                rest2.strip_suffix(b"\r").unwrap_or(rest2),
                line.len(),
                false,
            )
        }
    };
    let is_partial = match tag {
        b"P" => true,
        b"F" => false,
        [flag @ (b'P' | b'F'), b':', ext @ ..]
            if !ext.is_empty() && ext.iter().all(u8::is_ascii_graphic) =>
        {
            *flag == b'P'
        }
        _ => return None,
    };
    Some(ParsedCriHeader {
        stream,
        is_partial,
        flag_offset,
        payload_offset,
        has_space_after_tag,
    })
}

fn two_digits(b1: u8, b2: u8) -> Option<u8> {
    (b1.is_ascii_digit() && b2.is_ascii_digit()).then(|| (b1 - b'0') * 10 + (b2 - b'0'))
}

// Validate structural RFC3339 shape (`YYYY-MM-DDTHH:MM:SS[.frac](Z|[+-]HH:MM)`) and field ranges.
fn is_cri_timestamp(ts: &[u8]) -> bool {
    if !(20..=64).contains(&ts.len())
        || !ts[0..4].iter().all(u8::is_ascii_digit)
        || ts[4] != b'-'
        || ts[7] != b'-'
        || !matches!(ts[10], b'T' | b't')
        || ts[13] != b':'
        || ts[16] != b':'
    {
        return false;
    }
    let bounds = [
        (5, 1..=12),
        (8, 1..=31),
        (11, 0..=23),
        (14, 0..=59),
        (17, 0..=60),
    ];
    if !bounds
        .into_iter()
        .all(|(i, range)| two_digits(ts[i], ts[i + 1]).is_some_and(|v| range.contains(&v)))
    {
        return false;
    }
    let mut rest = &ts[19..];
    if let Some(after_dot) = rest.strip_prefix(b".") {
        let frac_len = after_dot.iter().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 {
            return false;
        }
        rest = &after_dot[frac_len..];
    }
    match rest {
        b"Z" | b"z" => true,
        [b'+' | b'-', h1, h2, b':', m1, m2] => two_digits(*h1, *h2)
            .zip(two_digits(*m1, *m2))
            .is_some_and(|(h, m)| h <= 23 && m <= 59),
        _ => false,
    }
}

/// Optional post-CRI multiline grouping configuration evaluated on the CRI body.
#[derive(Clone, Copy, Debug)]
pub struct CriMultilineConfig {
    /// Maximum number of reassembled CRI logical lines combined into one record.
    pub max_lines: u32,
    /// Whether the boundary pattern marks record starts or ends.
    pub mode: GroupingMode,
}

/// Primitive CRI framing configuration.
#[derive(Clone, Copy, Debug)]
pub struct CriConfig {
    /// Physical-line encoding, decode policy, bounds, and oversize behavior.
    pub line: LineConfig,
    /// Optional post-CRI multiline grouping configuration.
    pub multiline: Option<CriMultilineConfig>,
}

impl CriConfig {
    /// Validate bounds and encoding compatibility for CRI framing.
    pub fn validate(&self) -> Result<(), CriError> {
        if !matches!(self.line.encoding, Encoding::Utf8 | Encoding::Ascii) {
            return Err(CriError::InvalidConfig);
        }
        if self.multiline.is_some_and(|ml| ml.max_lines == 0) {
            return Err(CriError::InvalidConfig);
        }
        self.line.validate().map_err(|_| CriError::InvalidConfig)
    }

    /// Conservative heap payload peak, including `Box<CriFramer>` inline storage,
    /// inner `LineFramer`, active accumulators, returned output, carry-over line,
    /// and bounded lossy match scratch when combining `PreserveRaw` with multiline.
    pub fn payload_peak_bytes(&self) -> Result<usize, CriError> {
        self.validate()?;
        let line_peak = self
            .line
            .payload_peak_bytes()
            .map_err(|_| CriError::InvalidConfig)?;
        let line_limit = self.line.max_line_bytes.min(self.line.max_record_bytes);
        let record_buffers = if self.multiline.is_some() { 3 } else { 2 };
        let match_scratch = if self.multiline.is_some()
            && self.line.on_decode_error == OnDecodeError::PreserveRaw
        {
            self.line
                .max_record_bytes
                .checked_mul(3)
                .ok_or(CriError::InvalidConfig)?
        } else {
            0
        };
        line_peak
            .checked_add(size_of::<CriFramer>())
            .and_then(|n| n.checked_add(self.line.max_record_bytes.checked_mul(record_buffers)?))
            .and_then(|n| n.checked_add(line_limit.checked_mul(2)?))
            .and_then(|n| n.checked_add(match_scratch))
            .filter(|n| *n <= isize::MAX as usize)
            .ok_or(CriError::InvalidConfig)
    }
}

/// Configuration, caller-contract, or terminal CRI framing failure.
#[derive(Clone, Debug, Error)]
pub enum CriError {
    /// Invalid bounds, encoding, multiline wiring, or continuation coordinates.
    #[error("invalid CRI framing configuration or continuation")]
    InvalidConfig,
    /// Caller omitted the matcher or passed one compiled for a different pattern.
    #[error("CRI multiline matcher does not match configured pattern")]
    WrongMatcher,
    /// Caller must finish the active partial completion with its original reason.
    #[error("CRI completion is already in progress")]
    CompletionInProgress,
    /// Physical-line framing error.
    #[error(transparent)]
    Line(#[from] LineError),
    /// Multiline boundary pattern execution failure.
    #[error(transparent)]
    Pattern(#[from] PatternError),
    /// Bounded buffer allocation failed.
    #[error("CRI framing buffer allocation failed")]
    Allocation,
}

/// Failure with exact fresh-input consumption.
#[derive(Clone, Debug, Error)]
#[error("{error} (consumed {consumed} source bytes)")]
pub struct CriFailure {
    /// Fresh source bytes accepted by this failing call.
    pub consumed: usize,
    /// Failure reason.
    pub error: CriError,
}

#[derive(Clone, Copy, Debug)]
struct FrontierWindow {
    end: u64,
    data: [u8; 64],
}

/// Rolling inline source window so emitted frames supply an exact 64-byte
/// `CommittedFrontierGuard` even across multi-chunk CRI lookahead.
#[derive(Debug)]
struct RecentBytes {
    buf: [u8; RECENT_BYTES_CAPACITY],
    len: usize,
    end: u64,
}

impl RecentBytes {
    fn new(offset: u64, initial_window: &[u8]) -> Self {
        let mut buf = [0u8; RECENT_BYTES_CAPACITY];
        let take = initial_window.len().min(RECENT_BYTES_CAPACITY);
        buf[..take].copy_from_slice(&initial_window[initial_window.len() - take..]);
        Self {
            buf,
            len: take,
            end: offset,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if bytes.len() >= RECENT_BYTES_CAPACITY {
            self.buf
                .copy_from_slice(&bytes[bytes.len() - RECENT_BYTES_CAPACITY..]);
            self.len = RECENT_BYTES_CAPACITY;
        } else {
            let keep = self.len.min(RECENT_BYTES_CAPACITY - bytes.len());
            self.buf.copy_within(self.len - keep..self.len, 0);
            self.buf[keep..keep + bytes.len()].copy_from_slice(bytes);
            self.len = keep + bytes.len();
        }
        self.end += bytes.len() as u64;
    }

    fn snapshot(&self, offset: u64) -> FrontierWindow {
        let behind = usize::try_from(self.end.saturating_sub(offset)).unwrap_or(self.len);
        let end_idx = self.len.saturating_sub(behind);
        let wlen = (offset.min(64) as usize).min(end_idx);
        let mut data = [0u8; 64];
        data[..wlen].copy_from_slice(&self.buf[end_idx - wlen..end_idx]);
        FrontierWindow { end: offset, data }
    }
}

#[derive(Debug)]
enum PayloadBuf {
    Text(String),
    Bytes(Vec<u8>),
}

impl PayloadBuf {
    fn from_line_body(body: LineBody) -> Self {
        match body {
            LineBody::Text(s) => Self::Text(s),
            LineBody::Bytes(b) => Self::Bytes(b),
        }
    }

    fn len(&self) -> usize {
        self.as_bytes().len()
    }

    fn capacity(&self) -> usize {
        match self {
            Self::Text(s) => s.capacity(),
            Self::Bytes(b) => b.capacity(),
        }
    }

    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Text(s) => s.as_bytes(),
            Self::Bytes(b) => b.as_slice(),
        }
    }

    fn into_line_body(self) -> LineBody {
        match self {
            Self::Text(s) => LineBody::Text(s),
            Self::Bytes(b) => LineBody::Bytes(b),
        }
    }

    fn try_push_str(&mut self, s: &str, limit: usize) -> Result<(), CriError> {
        if s.is_empty() {
            return Ok(());
        }
        match self {
            Self::Text(buf) => reserve_text(buf, s.len(), limit).map(|()| buf.push_str(s)),
            Self::Bytes(buf) => {
                reserve_bytes(buf, s.len(), limit).map(|()| buf.extend_from_slice(s.as_bytes()))
            }
        }
    }

    fn try_push_range(
        &mut self,
        other: &Self,
        start: usize,
        len: usize,
        limit: usize,
    ) -> Result<(), CriError> {
        if len == 0 {
            return Ok(());
        }
        match other {
            Self::Text(s) => self.try_push_str(&s[start..start + len], limit),
            Self::Bytes(b) => self.try_push_bytes(&b[start..start + len], limit),
        }
    }

    fn try_push_bytes(&mut self, bytes: &[u8], limit: usize) -> Result<(), CriError> {
        if bytes.is_empty() {
            return Ok(());
        }
        if let Self::Text(s) = self {
            *self = Self::Bytes(std::mem::take(s).into_bytes());
        }
        let Self::Bytes(buf) = self else {
            unreachable!("converted to bytes");
        };
        reserve_bytes(buf, bytes.len(), limit)?;
        buf.extend_from_slice(bytes);
        Ok(())
    }

    fn set_flag_full(&mut self, flag_offset: usize) {
        debug_assert_eq!(self.as_bytes().get(flag_offset), Some(&b'P'));
        match self {
            Self::Text(s) => s.replace_range(flag_offset..flag_offset + 1, "F"),
            Self::Bytes(b) => b[flag_offset] = b'F',
        }
    }
}

fn additional_capacity(
    len: usize,
    cap: usize,
    count: usize,
    limit: usize,
) -> Result<Option<usize>, CriError> {
    let needed = len.checked_add(count).ok_or(CriError::Allocation)?;
    if needed > limit {
        return Err(CriError::Allocation);
    }
    if needed <= cap {
        return Ok(None);
    }
    let target = needed.max(cap.saturating_mul(2).max(INITIAL_BUF_CAPACITY).min(limit));
    Ok(Some(target - len))
}

fn reserve_text(buf: &mut String, count: usize, limit: usize) -> Result<(), CriError> {
    if let Some(extra) = additional_capacity(buf.len(), buf.capacity(), count, limit)? {
        buf.try_reserve_exact(extra)
            .map_err(|_| CriError::Allocation)?;
    }
    Ok(())
}

fn reserve_bytes(buf: &mut Vec<u8>, count: usize, limit: usize) -> Result<(), CriError> {
    if let Some(extra) = additional_capacity(buf.len(), buf.capacity(), count, limit)? {
        buf.try_reserve_exact(extra)
            .map_err(|_| CriError::Allocation)?;
    }
    Ok(())
}

/// Largest encoding-unit-safe byte prefix of `buf[start..]` fitting in `max_bytes`.
fn safe_prefix_len(buf: &PayloadBuf, start: usize, max_bytes: usize, encoding: Encoding) -> usize {
    let slice = &buf.as_bytes()[start..];
    if slice.len() <= max_bytes {
        return slice.len();
    }
    let mut end = max_bytes;
    match buf {
        PayloadBuf::Text(s) => {
            let tail = &s[start..];
            while end > 0 && !tail.is_char_boundary(end) {
                end -= 1;
            }
        }
        PayloadBuf::Bytes(_) if encoding == Encoding::Utf8 => {
            // Avoid splitting a valid multi-byte UTF-8 codepoint across the truncation cut.
            for back in 1..=end.min(3) {
                let lead = end - back;
                let width = match slice[lead] {
                    0xC2..=0xDF => 2,
                    0xE0..=0xEF => 3,
                    0xF0..=0xF4 => 4,
                    _ => continue,
                };
                if lead + width > end
                    && lead + width <= slice.len()
                    && std::str::from_utf8(&slice[lead..lead + width]).is_ok()
                {
                    return lead;
                }
            }
        }
        PayloadBuf::Bytes(_) => {}
    }
    end
}

#[derive(Clone, Copy, Debug)]
struct FrameMeta {
    frame_range: SourceRange,
    body_range: SourceRange,
    end_window: FrontierWindow,
    truncated: bool,
    discarded_source_bytes: u64,
    malformed_units: u64,
}

impl FrameMeta {
    fn from_line(frame: &LineFrame, end_window: FrontierWindow) -> Self {
        Self {
            frame_range: frame.frame_range,
            body_range: frame.body_range,
            end_window,
            truncated: frame.truncated,
            discarded_source_bytes: frame.discarded_source_bytes,
            malformed_units: frame.malformed_units,
        }
    }

    fn extend(&mut self, other: &Self, new_body_end: Option<u64>) {
        self.frame_range.end = other.frame_range.end;
        if let Some(end) = new_body_end {
            self.body_range.end = end;
        }
        self.end_window = other.end_window;
        self.discarded_source_bytes += other.discarded_source_bytes;
        self.malformed_units += other.malformed_units;
    }

    fn retained_body_end(&self, offset: usize, keep: usize, total: usize) -> u64 {
        if keep == total {
            self.body_range.end
        } else {
            self.body_range
                .start
                .saturating_add((offset + keep) as u64)
                .min(self.body_range.end)
        }
    }

    fn into_frame(
        self,
        buf: PayloadBuf,
        ending: RecordEnding,
        pattern_not_matched: bool,
    ) -> RecordFrame {
        RecordFrame {
            body: buf.into_line_body(),
            body_range: self.body_range,
            frame_range: self.frame_range,
            ending,
            pattern_not_matched,
            fragment: None,
            continuation: None,
            truncated: self.truncated,
            discarded_source_bytes: self.discarded_source_bytes,
            malformed_units: self.malformed_units,
        }
    }
}

#[derive(Debug)]
struct PendingLine {
    frame: LineFrame,
    window: FrontierWindow,
}

#[derive(Debug)]
struct CriAccum {
    buf: PayloadBuf,
    stream: CriStream,
    flag_offset: usize,
    body_offset: usize,
    has_space_after_tag: bool,
    chunks: usize,
    meta: FrameMeta,
}

impl CriAccum {
    fn into_ready(self, ending: Option<RecordEnding>) -> ReadyCriLine {
        ReadyCriLine::new(
            self.buf,
            Some((self.stream, self.body_offset)),
            ending,
            self.meta,
        )
    }
}

#[derive(Debug)]
struct ReadyCriLine {
    buf: PayloadBuf,
    cri: Option<(CriStream, usize)>,
    ending: Option<RecordEnding>,
    meta: FrameMeta,
    cached_match: Option<bool>,
    split_continuation: bool,
}

impl ReadyCriLine {
    fn new(
        buf: PayloadBuf,
        cri: Option<(CriStream, usize)>,
        ending: Option<RecordEnding>,
        meta: FrameMeta,
    ) -> Self {
        Self {
            buf,
            cri,
            ending,
            meta,
            cached_match: None,
            split_continuation: false,
        }
    }

    const fn stream(&self) -> Option<CriStream> {
        match self.cri {
            Some((stream, _)) => Some(stream),
            None => None,
        }
    }

    const fn body_offset(&self) -> usize {
        match self.cri {
            Some((_, offset)) => offset,
            None => 0,
        }
    }
}

#[derive(Debug)]
struct RecordAccum {
    buf: PayloadBuf,
    stream: Option<CriStream>,
    lines: u32,
    meta: FrameMeta,
}

/// Incremental containerd CRI partial-line and optional post-CRI multiline framer.
#[derive(Debug)]
pub struct CriFramer {
    config: CriConfig,
    pattern: Option<BoundaryPattern>,
    line_framer: LineFramer,
    recent: RecentBytes,
    pending_line: Option<PendingLine>,
    cri_accum: Option<CriAccum>,
    ready_cri: Option<ReadyCriLine>,
    record_accum: Option<RecordAccum>,
    match_scratch: String,
    last_emitted_window: Option<FrontierWindow>,
    completing: Option<PartialCompletion>,
    line_completed: bool,
    terminal: Option<CriError>,
}

impl CriFramer {
    /// Construct a CRI framer at a validated stream boundary.
    pub fn new(
        config: CriConfig,
        pattern: Option<BoundaryPattern>,
        start: RecordStart,
        initial_window: &[u8],
    ) -> Result<Self, CriError> {
        let _ = config.payload_peak_bytes()?;
        match (config.multiline.is_some(), &pattern) {
            (true, Some(p)) if p.mode() == PatternMode::Text => {}
            (false, None) => {}
            _ => return Err(CriError::InvalidConfig),
        }
        let (offset, line_start) = match start {
            RecordStart::NewStream => (0, LineStart::NewStream),
            RecordStart::ResumeAt(offset) => (offset, LineStart::ResumeAt(offset)),
            RecordStart::Continuation {
                offset,
                continuation,
            } if continuation.record_end_offset == 0 => (
                offset,
                LineStart::Continuation {
                    offset,
                    continuation: LineContinuation {
                        record_start_offset: continuation.record_start_offset,
                        next_fragment_index: continuation.next_fragment_index,
                    },
                },
            ),
            RecordStart::Continuation { .. } => return Err(CriError::InvalidConfig),
        };
        if initial_window.len() < offset.min(64) as usize {
            return Err(CriError::InvalidConfig);
        }
        let line_framer =
            LineFramer::new(config.line, line_start).map_err(|_| CriError::InvalidConfig)?;
        Ok(Self {
            config,
            pattern,
            line_framer,
            recent: RecentBytes::new(offset, initial_window),
            pending_line: None,
            cri_accum: None,
            ready_cri: None,
            record_accum: None,
            match_scratch: String::new(),
            last_emitted_window: None,
            completing: None,
            line_completed: false,
            terminal: None,
        })
    }

    /// Process at most one bounded framing step, returning at most one record.
    pub fn next(
        &mut self,
        offset: u64,
        input: &[u8],
        matcher: Option<&mut BoundaryMatcher>,
    ) -> Result<RecordStep, CriFailure> {
        self.check_terminal()?;
        self.validate_matcher(matcher.as_deref())?;
        if self.completing.is_some() {
            return Err(contract(CriError::CompletionInProgress));
        }
        let expected = self.next_expected_input_offset();
        if offset != expected {
            return Err(contract(CriError::Line(LineError::Decode(
                DecodeError::OffsetDiscontinuity {
                    expected,
                    actual: offset,
                },
            ))));
        }
        self.advance(input, matcher)
    }

    /// Complete buffered CRI partial state on caller-authorized idle or permanent EOF.
    pub fn complete_partial(
        &mut self,
        reason: PartialCompletion,
        mut matcher: Option<&mut BoundaryMatcher>,
    ) -> Result<RecordCompletion, CriFailure> {
        self.check_terminal()?;
        self.validate_matcher(matcher.as_deref())?;
        if self.completing.is_some_and(|r| r != reason) {
            return Err(contract(CriError::CompletionInProgress));
        }
        self.completing = Some(reason);
        if self.ready_cri.is_some() || self.pending_line.is_some() {
            let step = self.advance(&[], matcher.as_deref_mut())?;
            if step.advanced {
                return Ok(RecordCompletion {
                    frame: step.frame,
                    complete: false,
                });
            }
        }
        if !self.line_completed {
            let line_step = self
                .line_framer
                .complete_partial(reason)
                .map_err(|f| self.fail(CriError::Line(f.error), 0))?;
            self.line_completed = line_step.complete;
            if let Some(mut line_frame) = line_step.frame {
                line_frame.source_body = None;
                let window = self.recent.snapshot(line_frame.frame_range.end);
                self.pending_line = Some(PendingLine {
                    frame: line_frame,
                    window,
                });
                return Ok(RecordCompletion {
                    frame: None,
                    complete: false,
                });
            }
            if !line_step.complete {
                return Ok(RecordCompletion {
                    frame: None,
                    complete: false,
                });
            }
        }
        if let Some(acc) = self.cri_accum.take() {
            // Keep the original 'P' flag because no terminating 'F' chunk arrived.
            let frame = self
                .finish_ready(acc.into_ready(Some(partial_ending(reason))), matcher)
                .map_err(|e| self.fail(e, 0))?;
            let complete = self.ready_cri.is_none() && self.record_accum.is_none();
            if complete {
                self.completing = None;
                self.line_completed = false;
            }
            return Ok(RecordCompletion { frame, complete });
        }
        self.completing = None;
        self.line_completed = false;
        let frame = self
            .record_accum
            .take()
            .map(|rec| self.emit_meta(rec.buf, rec.meta, partial_ending(reason), false));
        Ok(RecordCompletion {
            frame,
            complete: true,
        })
    }

    /// Next fresh-input position expected by the underlying decoder.
    #[must_use]
    pub const fn next_expected_input_offset(&self) -> u64 {
        self.line_framer.next_expected_input_offset()
    }

    /// Earliest consumed source byte not yet owned by returned output.
    #[must_use]
    pub fn pending_source_start(&self) -> Option<u64> {
        self.record_accum
            .as_ref()
            .map(|r| r.meta.frame_range.start)
            .or_else(|| self.ready_cri.as_ref().map(|r| r.meta.frame_range.start))
            .or_else(|| self.cri_accum.as_ref().map(|c| c.meta.frame_range.start))
            .or_else(|| {
                self.pending_line
                    .as_ref()
                    .map(|p| p.frame.frame_range.start)
            })
            .or_else(|| self.line_framer.pending_source_start())
    }

    /// Total heap memory retained by this framer (including `Box<CriFramer>` inline size).
    #[must_use]
    pub fn retained_capacity(&self) -> usize {
        let pending = self.pending_line.as_ref().map_or(0, |p| {
            p.frame.source_body.as_ref().map_or(0, Vec::capacity)
                + match &p.frame.body {
                    LineBody::Text(s) => s.capacity(),
                    LineBody::Bytes(b) => b.capacity(),
                }
        });
        size_of::<Self>()
            + self.line_framer.retained_capacity()
            + pending
            + self.cri_accum.as_ref().map_or(0, |c| c.buf.capacity())
            + self.ready_cri.as_ref().map_or(0, |r| r.buf.capacity())
            + self.record_accum.as_ref().map_or(0, |r| r.buf.capacity())
            + self.match_scratch.capacity()
    }

    /// Exact 64-byte frontier window for the most recently emitted frame, if `offset` matches.
    #[must_use]
    pub fn emitted_window(&self, offset: u64) -> Option<(u64, [u8; 64])> {
        self.last_emitted_window
            .filter(|w| w.end == offset)
            .map(|w| (w.end, w.data))
    }

    /// Sticky terminal error, if any.
    #[must_use]
    pub fn terminal_error(&self) -> Option<&CriError> {
        self.terminal.as_ref()
    }

    fn max_cri_chunks(&self) -> usize {
        // Bound empty-payload P accumulation while permitting any split up to max_record_bytes.
        self.config.line.max_record_bytes.max(1024)
    }

    fn check_terminal(&self) -> Result<(), CriFailure> {
        match &self.terminal {
            Some(error) => Err(contract(error.clone())),
            None => Ok(()),
        }
    }

    fn fail(&mut self, error: CriError, consumed: usize) -> CriFailure {
        self.terminal = Some(error.clone());
        CriFailure { consumed, error }
    }

    fn validate_matcher(&self, matcher: Option<&BoundaryMatcher>) -> Result<(), CriFailure> {
        if let Some(pattern) = &self.pattern
            && !matcher.is_some_and(|m| m.is_for(pattern))
        {
            return Err(contract(CriError::WrongMatcher));
        }
        Ok(())
    }

    fn emit_meta(
        &mut self,
        buf: PayloadBuf,
        meta: FrameMeta,
        ending: RecordEnding,
        pattern_not_matched: bool,
    ) -> RecordFrame {
        debug_assert_eq!(meta.frame_range.end, meta.end_window.end);
        self.last_emitted_window = Some(meta.end_window);
        meta.into_frame(buf, ending, pattern_not_matched)
    }

    fn finish_ready(
        &mut self,
        ready: ReadyCriLine,
        matcher: Option<&mut BoundaryMatcher>,
    ) -> Result<Option<RecordFrame>, CriError> {
        self.ready_cri = Some(ready);
        self.step_ready_cri(matcher)
    }

    fn stash_pending(&mut self, frame: LineFrame, body: PayloadBuf, window: FrontierWindow) {
        self.pending_line = Some(PendingLine {
            frame: LineFrame {
                body: body.into_line_body(),
                source_body: None,
                ..frame
            },
            window,
        });
    }

    fn advance(
        &mut self,
        input: &[u8],
        matcher: Option<&mut BoundaryMatcher>,
    ) -> Result<RecordStep, CriFailure> {
        if self.ready_cri.is_some() {
            let frame = self.step_ready_cri(matcher).map_err(|e| self.fail(e, 0))?;
            return Ok(RecordStep {
                consumed: 0,
                frame,
                advanced: true,
            });
        }
        if self.pending_line.is_some() {
            let frame = self
                .step_pending_line(matcher)
                .map_err(|e| self.fail(e, 0))?;
            return Ok(RecordStep {
                consumed: 0,
                frame,
                advanced: true,
            });
        }
        #[cfg(any(target_os = "linux", test))]
        let step_result = self.line_framer.scheduler_step(input);
        #[cfg(not(any(target_os = "linux", test)))]
        let step_result = self
            .line_framer
            .next(self.line_framer.next_expected_input_offset(), input);
        let step = step_result.map_err(|f| {
            self.recent.push(&input[..f.consumed]);
            self.fail(CriError::Line(f.error), f.consumed)
        })?;
        self.recent.push(&input[..step.consumed]);
        let frame = if let Some(mut line_frame) = step.frame {
            line_frame.source_body = None;
            let window = self.recent.snapshot(line_frame.frame_range.end);
            self.pending_line = Some(PendingLine {
                frame: line_frame,
                window,
            });
            self.step_pending_line(matcher)
                .map_err(|e| self.fail(e, step.consumed))?
        } else {
            None
        };
        Ok(RecordStep {
            consumed: step.consumed,
            frame,
            advanced: step.advanced,
        })
    }

    fn step_pending_line(
        &mut self,
        matcher: Option<&mut BoundaryMatcher>,
    ) -> Result<Option<RecordFrame>, CriError> {
        if self
            .pending_line
            .as_ref()
            .expect("pending line")
            .frame
            .fragment
            .is_some()
        {
            if let Some(rec) = self.record_accum.take() {
                return Ok(Some(self.emit_meta(
                    rec.buf,
                    rec.meta,
                    RecordEnding::OversizeLineBoundary,
                    false,
                )));
            }
            if let Some(acc) = self.cri_accum.take() {
                return Ok(Some(self.emit_meta(
                    acc.buf,
                    acc.meta,
                    RecordEnding::OversizeLineBoundary,
                    false,
                )));
            }
            let pending = self.pending_line.take().expect("pending fragment");
            return Ok(Some(self.emit_fragment(pending)));
        }

        let pending = self.pending_line.take().expect("pending line");
        let meta = FrameMeta::from_line(&pending.frame, pending.window);
        let line_partial_ending = match pending.frame.ending {
            LineEnding::Idle => Some(RecordEnding::Idle),
            LineEnding::PermanentEof => Some(RecordEnding::PermanentEof),
            LineEnding::Lf | LineEnding::Split => None,
        };
        let mut frame_stub = pending.frame;
        let line_buf = PayloadBuf::from_line_body(std::mem::replace(
            &mut frame_stub.body,
            LineBody::Bytes(Vec::new()),
        ));
        let Some(header) = parse_cri_header(line_buf.as_bytes()) else {
            if let Some(acc) = self.cri_accum.take() {
                self.stash_pending(frame_stub, line_buf, pending.window);
                return self.finish_ready(acc.into_ready(Some(RecordEnding::CriBoundary)), matcher);
            }
            let ending = line_partial_ending.or(meta.truncated.then_some(RecordEnding::ByteLimit));
            return self.finish_ready(ReadyCriLine::new(line_buf, None, ending, meta), matcher);
        };

        let is_truncate = self.config.line.oversize == OversizeBehavior::Truncate;
        if let Some(mut acc) = self.cri_accum.take() {
            if acc.stream != header.stream {
                self.stash_pending(frame_stub, line_buf, pending.window);
                return self.finish_ready(acc.into_ready(Some(RecordEnding::CriBoundary)), matcher);
            }
            let payload_len = line_buf.len() - header.payload_offset;
            let extra_space = usize::from(!acc.has_space_after_tag && payload_len > 0);
            let max_record = self.config.line.max_record_bytes;
            let fits_bytes = !acc.meta.truncated
                && acc
                    .buf
                    .len()
                    .checked_add(extra_space)
                    .and_then(|n| n.checked_add(payload_len))
                    .is_some_and(|n| n <= max_record);
            let fits_chunks = acc.chunks < self.max_cri_chunks();

            if (!fits_bytes || !fits_chunks) && !is_truncate {
                self.stash_pending(frame_stub, line_buf, pending.window);
                return self.finish_ready(acc.into_ready(Some(RecordEnding::ByteLimit)), matcher);
            }

            let mut new_body_end = None;
            if !acc.meta.truncated {
                if extra_space == 1 && acc.buf.len() < max_record {
                    acc.buf.try_push_str(" ", max_record)?;
                    acc.has_space_after_tag = true;
                    acc.body_offset += 1;
                }
                let avail = max_record - acc.buf.len();
                let keep = safe_prefix_len(
                    &line_buf,
                    header.payload_offset,
                    avail,
                    self.config.line.encoding,
                );
                acc.buf
                    .try_push_range(&line_buf, header.payload_offset, keep, max_record)?;
                if keep > 0 || fits_bytes {
                    new_body_end =
                        Some(meta.retained_body_end(header.payload_offset, keep, payload_len));
                }
                let dropped = payload_len - keep;
                acc.meta.discarded_source_bytes += dropped as u64;
                acc.meta.truncated |= dropped > 0 || meta.truncated;
            } else {
                acc.meta.discarded_source_bytes += payload_len as u64;
            }
            acc.meta.extend(&meta, new_body_end);
            acc.chunks = acc.chunks.saturating_add(1);

            if !header.is_partial || line_partial_ending.is_some() || !fits_chunks {
                if !header.is_partial {
                    acc.buf.set_flag_full(acc.flag_offset);
                }
                let ending = line_partial_ending
                    .or((acc.meta.truncated || !fits_chunks).then_some(RecordEnding::ByteLimit));
                return self.finish_ready(acc.into_ready(ending), matcher);
            }
            self.cri_accum = Some(acc);
            return Ok(None);
        }

        // Under Truncate, keep a line-truncated P chunk in cri_accum so remaining
        // P/F chunks of the same line are absorbed instead of leaking as new records.
        if header.is_partial && line_partial_ending.is_none() && (!meta.truncated || is_truncate) {
            self.cri_accum = Some(CriAccum {
                buf: line_buf,
                stream: header.stream,
                flag_offset: header.flag_offset,
                body_offset: header.payload_offset,
                has_space_after_tag: header.has_space_after_tag,
                chunks: 1,
                meta,
            });
            return Ok(None);
        }
        let ending = line_partial_ending.or(meta.truncated.then_some(RecordEnding::ByteLimit));
        self.finish_ready(
            ReadyCriLine::new(
                line_buf,
                Some((header.stream, header.payload_offset)),
                ending,
                meta,
            ),
            matcher,
        )
    }

    fn step_ready_cri(
        &mut self,
        matcher: Option<&mut BoundaryMatcher>,
    ) -> Result<Option<RecordFrame>, CriError> {
        let mut ready = self.ready_cri.take().expect("ready CRI line");
        let Some(ml_cfg) = self.config.multiline else {
            let ending = ready.ending.unwrap_or(RecordEnding::CriComplete);
            return Ok(Some(self.emit_meta(ready.buf, ready.meta, ending, false)));
        };
        let matcher = matcher.ok_or(CriError::WrongMatcher)?;
        let max_record = self.config.line.max_record_bytes;
        let encoding = self.config.line.encoding;
        let scratch_limit = max_record.saturating_mul(3);

        if let Some(mut rec) = self.record_accum.take() {
            if rec.stream != ready.stream() || ready.meta.truncated {
                let ending = if ready.meta.truncated {
                    RecordEnding::OversizeLineBoundary
                } else {
                    RecordEnding::CriBoundary
                };
                self.ready_cri = Some(ready);
                return Ok(Some(self.emit_meta(rec.buf, rec.meta, ending, false)));
            }
            if ml_cfg.mode == GroupingMode::Start
                && match_cri_body(
                    &mut ready,
                    matcher,
                    encoding,
                    &mut self.match_scratch,
                    scratch_limit,
                )?
            {
                self.ready_cri = Some(ready);
                return Ok(Some(self.emit_meta(
                    rec.buf,
                    rec.meta,
                    RecordEnding::StartPattern,
                    false,
                )));
            }
            let body_offset = ready.body_offset();
            let body_len = ready.buf.len() - body_offset;
            let fits = rec
                .buf
                .len()
                .checked_add(1)
                .and_then(|n| n.checked_add(body_len))
                .is_some_and(|n| n <= max_record);
            if !fits {
                if self.config.line.oversize == OversizeBehavior::Split {
                    // Mark overflowed lines so Start mode does not report a false mismatch.
                    ready.split_continuation = true;
                    self.ready_cri = Some(ready);
                    return Ok(Some(self.emit_meta(
                        rec.buf,
                        rec.meta,
                        RecordEnding::ByteLimit,
                        false,
                    )));
                }
                debug_assert!(rec.buf.len() < max_record);
                let avail = max_record - rec.buf.len() - 1;
                let keep = safe_prefix_len(&ready.buf, body_offset, avail, encoding);
                let new_body_end = if keep > 0 {
                    rec.buf.try_push_str("\n", max_record)?;
                    rec.buf
                        .try_push_range(&ready.buf, body_offset, keep, max_record)?;
                    Some(ready.meta.retained_body_end(body_offset, keep, body_len))
                } else {
                    None
                };
                rec.meta.discarded_source_bytes += (body_len - keep) as u64;
                rec.meta.truncated = true;
                rec.meta.extend(&ready.meta, new_body_end);
                let ending = ready.ending.unwrap_or(RecordEnding::ByteLimit);
                return Ok(Some(self.emit_meta(rec.buf, rec.meta, ending, false)));
            }
            // Join with LF and drop the redundant CRI header on continuation lines.
            rec.buf.try_push_str("\n", max_record)?;
            rec.buf
                .try_push_range(&ready.buf, body_offset, body_len, max_record)?;
            rec.meta
                .extend(&ready.meta, Some(ready.meta.body_range.end));
            rec.lines += 1;
            let end_match = ml_cfg.mode == GroupingMode::End
                && match_cri_body(
                    &mut ready,
                    matcher,
                    encoding,
                    &mut self.match_scratch,
                    scratch_limit,
                )?;
            let finish = ready.ending.or_else(|| {
                if end_match {
                    Some(RecordEnding::EndPattern)
                } else if rec.buf.len() == max_record {
                    Some(RecordEnding::ByteLimit)
                } else if rec.lines >= ml_cfg.max_lines {
                    Some(RecordEnding::LineLimit)
                } else {
                    None
                }
            });
            if let Some(ending) = finish {
                return Ok(Some(self.emit_meta(rec.buf, rec.meta, ending, false)));
            }
            self.record_accum = Some(rec);
            return Ok(None);
        }

        if ready.meta.truncated || ready.ending.is_some() {
            let ending = ready.ending.unwrap_or(RecordEnding::ByteLimit);
            return Ok(Some(self.emit_meta(ready.buf, ready.meta, ending, false)));
        }
        let matched = match_cri_body(
            &mut ready,
            matcher,
            encoding,
            &mut self.match_scratch,
            scratch_limit,
        )?;
        let immediate = match ml_cfg.mode {
            GroupingMode::Start if !matched && !ready.split_continuation => {
                Some((RecordEnding::PatternNotMatched, true))
            }
            GroupingMode::End if matched => Some((RecordEnding::EndPattern, false)),
            _ if ready.buf.len() == max_record => Some((RecordEnding::ByteLimit, false)),
            _ if ml_cfg.max_lines == 1 => Some((RecordEnding::LineLimit, false)),
            _ => None,
        };
        if let Some((ending, unmatched)) = immediate {
            return Ok(Some(
                self.emit_meta(ready.buf, ready.meta, ending, unmatched),
            ));
        }
        self.record_accum = Some(RecordAccum {
            stream: ready.stream(),
            buf: ready.buf,
            lines: 1,
            meta: ready.meta,
        });
        Ok(None)
    }

    fn emit_fragment(&mut self, pending: PendingLine) -> RecordFrame {
        let lf = pending.frame;
        let is_last = lf.fragment.is_none_or(|f| f.is_last);
        let ending = match lf.ending {
            LineEnding::Idle => RecordEnding::Idle,
            LineEnding::PermanentEof => RecordEnding::PermanentEof,
            LineEnding::Lf if is_last => RecordEnding::OversizeLine,
            LineEnding::Lf | LineEnding::Split => RecordEnding::ByteLimit,
        };
        let frame = RecordFrame {
            body: lf.body,
            body_range: lf.body_range,
            frame_range: lf.frame_range,
            ending,
            pattern_not_matched: false,
            fragment: lf.fragment.map(|f| RecordFragment {
                record_start_offset: f.record_start_offset,
                index: f.index,
                is_last: f.is_last,
            }),
            continuation: lf.continuation.map(|c| RecordContinuation {
                record_start_offset: c.record_start_offset,
                record_end_offset: 0,
                next_fragment_index: c.next_fragment_index,
            }),
            truncated: lf.truncated,
            discarded_source_bytes: lf.discarded_source_bytes,
            malformed_units: lf.malformed_units,
        };
        debug_assert_eq!(frame.frame_range.end, pending.window.end);
        self.last_emitted_window = Some(pending.window);
        frame
    }
}

fn match_cri_body(
    ready: &mut ReadyCriLine,
    matcher: &mut BoundaryMatcher,
    encoding: Encoding,
    scratch: &mut String,
    scratch_limit: usize,
) -> Result<bool, CriError> {
    if let Some(cached) = ready.cached_match {
        return Ok(cached);
    }
    let offset = ready.body_offset();
    let matched = match &ready.buf {
        PayloadBuf::Text(s) => matcher.is_match(PatternInput::Text(&s[offset..]))?,
        PayloadBuf::Bytes(b) => {
            decode_lossy_into(&b[offset..], encoding, scratch, scratch_limit)?;
            matcher.is_match(PatternInput::Text(scratch.as_str()))?
        }
    };
    ready.cached_match = Some(matched);
    Ok(matched)
}

fn decode_lossy_into(
    bytes: &[u8],
    encoding: Encoding,
    out: &mut String,
    limit: usize,
) -> Result<(), CriError> {
    out.clear();
    if encoding == Encoding::Ascii {
        let mut i = 0;
        while i < bytes.len() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii() {
                i += 1;
            }
            if i > start {
                let ascii = std::str::from_utf8(&bytes[start..i]).expect("ASCII is UTF-8");
                reserve_text(out, ascii.len(), limit)?;
                out.push_str(ascii);
            }
            while i < bytes.len() && !bytes[i].is_ascii() {
                reserve_text(out, '\u{FFFD}'.len_utf8(), limit)?;
                out.push('\u{FFFD}');
                i += 1;
            }
        }
        return Ok(());
    }
    for chunk in bytes.utf8_chunks() {
        if !chunk.valid().is_empty() {
            reserve_text(out, chunk.valid().len(), limit)?;
            out.push_str(chunk.valid());
        }
        if !chunk.invalid().is_empty() {
            reserve_text(out, '\u{FFFD}'.len_utf8(), limit)?;
            out.push('\u{FFFD}');
        }
    }
    Ok(())
}

const fn contract(error: CriError) -> CriFailure {
    CriFailure { consumed: 0, error }
}

const fn partial_ending(reason: PartialCompletion) -> RecordEnding {
    match reason {
        PartialCompletion::Idle => RecordEnding::Idle,
        PartialCompletion::PermanentEof => RecordEnding::PermanentEof,
    }
}

#[cfg(test)]
mod tests;
