// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Data model for `opentelemetry.proto.policies.v1development` (`open-telemetry/opentelemetry-proto#865`).

// Crate-internal helpers are exercised by unit tests until the evaluation engine is implemented.
#![allow(dead_code)]

use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt::Write as _;

use regex_automata::meta::{Config as MetaConfig, Regex as MetaRegex};
use regex_automata::nfa::thompson::WhichCaptures;
use regex_automata::util::iter::Searcher;
use regex_automata::{Input, PatternID};
use regex_syntax::ast::{
    self, AssertionKind, Ast, ClassBracketed, ClassPerl, ClassPerlKind, ClassSet, ClassSetItem,
    ClassSetRange, ClassSetUnion, ClassUnicode, ClassUnicodeKind, Flag, Flags, FlagsItem,
    FlagsItemKind, Group, GroupKind, HexLiteralKind, Literal, LiteralKind, RepetitionKind,
    RepetitionRange, Span, SpecialLiteralKind,
};
use regex_syntax::hir::Hir;
use regex_syntax::hir::translate::TranslatorBuilder;
use thiserror::Error;

/// Maximum RE2 regex source length accepted per policy pattern (bytes).
pub(crate) const MAX_REGEX_PATTERN_BYTES: usize = 4096;
/// Maximum AST nesting depth accepted per policy pattern.
pub(crate) const MAX_REGEX_NESTING: u32 = 64;
/// Maximum RE2 counted repetition bound (both per operator and across nested repetitions).
pub(crate) const MAX_RE2_REPEAT_COUNT: u32 = 1000;
/// Maximum Thompson NFA size per compiled pattern (256 KiB).
pub(crate) const MAX_REGEX_NFA_BYTES: usize = 256 * 1024;
/// Maximum lazy-DFA hybrid cache capacity per compiled pattern (64 KiB).
pub(crate) const MAX_REGEX_HYBRID_CACHE_BYTES: usize = 64 * 1024;
/// Maximum net byte expansion permitted for a single regex redaction output beyond the input length (64 KiB).
pub(crate) const MAX_REDACTION_EXPANSION_BYTES: usize = 64 * 1024;

/// Errors returned during policy compilation or evaluation.
#[derive(Debug, Error)]
pub enum PolicyError {
    /// Fatal engine compilation error.
    #[error("policy compilation error: {0}")]
    Compile(String),
    /// Error reading or mutating Arrow / OTAP records.
    #[error("otap evaluation error: {0}")]
    Evaluation(String),
}

/// Per-policy validation or unsupported-feature error collected during policy compilation.
///
/// Per `policy.md` ("Compilation Errors"), offending policies are kept inert while valid
/// policies in the same batch continue to compile and run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyCompileError {
    /// Identifier (`Policy.id`) of the offending policy.
    pub policy_id: String,
    /// Human-readable error message with the location within the policy (for example `matches[0]: ...`).
    pub message: String,
}

impl std::fmt::Display for PolicyCompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "policy '{}': {}", self.policy_id, self.message)
    }
}

/// Action taken by a filter or sampling policy (`common.proto`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// Unspecified action (`ACTION_UNSPECIFIED`).
    Unspecified,
    /// Explicitly keep matching telemetry (`ACTION_KEEP`). Overrides `Drop`.
    Keep,
    /// Drop matching telemetry unless exempted by a `Keep` policy (`ACTION_DROP`).
    Drop,
}

/// Scalar value matched by `equals`/`contains` or set by `LogAdd` (`common.proto`).
#[derive(Debug, Clone, PartialEq)]
pub enum ScalarValue {
    /// UTF-8 string value.
    String(String),
    /// 64-bit signed integer value.
    Int(i64),
    /// Boolean value.
    Bool(bool),
    /// 64-bit IEEE-754 floating-point value.
    Double(f64),
    /// Raw byte sequence.
    Bytes(Vec<u8>),
}

/// Numeric value for range predicates (`gt`, `gte`, `lt`, `lte` in `common.proto`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NumericValue {
    /// 64-bit signed integer threshold.
    Int(i64),
    /// 64-bit floating-point threshold.
    Double(f64),
}

impl NumericValue {
    /// Compares a candidate `i64` field value against this `NumericValue` threshold (`candidate ? threshold`),
    /// preserving exact 64-bit integer precision above `2^53` per `policy.md` ("Typed Values").
    #[inline]
    #[must_use]
    pub(crate) fn cmp_candidate_i64(&self, candidate: i64) -> Option<Ordering> {
        match *self {
            Self::Int(thresh) => Some(candidate.cmp(&thresh)),
            Self::Double(thresh) => cmp_i64_with_f64(candidate, thresh),
        }
    }

    /// Compares a candidate `f64` field value against this `NumericValue` threshold (`candidate ? threshold`),
    /// preserving exact 64-bit integer precision above `2^53` per `policy.md` ("Typed Values").
    #[inline]
    #[must_use]
    pub(crate) fn cmp_candidate_f64(&self, candidate: f64) -> Option<Ordering> {
        if candidate.is_nan() {
            return None;
        }
        match *self {
            Self::Int(thresh) => cmp_i64_with_f64(thresh, candidate).map(Ordering::reverse),
            Self::Double(thresh) => candidate.partial_cmp(&thresh),
        }
    }
}

/// Exact comparison between an `i64` and an `f64` without losing precision on integers > 2^53.
#[inline]
#[must_use]
pub(crate) fn cmp_i64_with_f64(int_val: i64, float_val: f64) -> Option<Ordering> {
    if float_val.is_nan() {
        return None;
    }
    if float_val == f64::INFINITY {
        return Some(Ordering::Less);
    }
    if float_val == f64::NEG_INFINITY {
        return Some(Ordering::Greater);
    }
    // 9223372036854775808.0 == 2^63, which is strictly greater than i64::MAX (2^63 - 1).
    if float_val >= 9_223_372_036_854_775_808.0_f64 {
        return Some(Ordering::Less);
    }
    // -9223372036854775808.0 == -2^63 == i64::MIN.
    if float_val < -9_223_372_036_854_775_808.0_f64 {
        return Some(Ordering::Greater);
    }
    // Within [-2^63, 2^63), truncating float_val to i128 is exact for its integral part.
    let float_trunc = float_val.trunc();
    let float_int = float_trunc as i128;
    let lhs = int_val as i128;
    match lhs.cmp(&float_int) {
        Ordering::Less => Some(Ordering::Less),
        Ordering::Greater => Some(Ordering::Greater),
        Ordering::Equal => {
            let frac = float_val - float_trunc;
            if frac > 0.0 {
                Some(Ordering::Less)
            } else if frac < 0.0 {
                Some(Ordering::Greater)
            } else {
                Some(Ordering::Equal)
            }
        }
    }
}

/// Exact cross-type equality between `i64` and `f64` (`policy.md` "Typed Values").
#[inline]
#[must_use]
pub(crate) fn eq_i64_f64(int_val: i64, float_val: f64) -> bool {
    cmp_i64_with_f64(int_val, float_val) == Some(Ordering::Equal)
}

/// Case-sensitive full-string glob matcher (`*` matches any sequence of characters including none,
/// `?` matches any single Unicode scalar value, and every other character matches only itself)
/// per `policy.md` ("glob") and `common.proto` (`Predicate.glob`).
#[must_use]
pub(crate) fn matches_glob(pattern: &str, text: &str) -> bool {
    let mut p_idx = 0usize;
    let mut t_idx = 0usize;
    let mut star_p: Option<usize> = None;
    let mut star_t = 0usize;

    while let Some(tc) = text[t_idx..].chars().next() {
        if let Some(pc) = pattern[p_idx..].chars().next() {
            if pc == '*' {
                p_idx += 1;
                star_p = Some(p_idx);
                star_t = t_idx;
                continue;
            }
            if pc == '?' || pc == tc {
                p_idx += pc.len_utf8();
                t_idx += tc.len_utf8();
                continue;
            }
        }
        if let Some(sp) = star_p
            && let Some(stc) = text[star_t..].chars().next()
        {
            star_t += stc.len_utf8();
            t_idx = star_t;
            p_idx = sp;
            continue;
        }
        return false;
    }

    while pattern[p_idx..].starts_with('*') {
        p_idx += 1;
    }
    p_idx == pattern.len()
}

/// Unified predicate (`common.proto` `Predicate`).
#[derive(Debug, Clone, PartialEq)]
pub enum Predicate {
    /// Field exists (`google.protobuf.Empty`).
    Exists,
    /// Exact scalar equality (`ScalarValue`).
    Equals(ScalarValue),
    /// Case-sensitive full-string wildcard pattern (`*` and `?`) (`common.proto` `Predicate.glob`).
    Glob(String),
    /// RE2 regular expression (`string`). Case-insensitive matching uses inline `(?i)`.
    Regex(String),
    /// Strictly greater than (`NumericValue`).
    Gt(NumericValue),
    /// Greater than or equal to (`NumericValue`).
    Gte(NumericValue),
    /// Strictly less than (`NumericValue`).
    Lt(NumericValue),
    /// Less than or equal to (`NumericValue`).
    Lte(NumericValue),
    /// Substring on `String`, byte subsequence on `Bytes`, or element membership on `Array`.
    Contains(ScalarValue),
}

impl Predicate {
    /// Evaluates a numeric ordering result (`candidate.cmp(threshold)`).
    #[inline]
    #[must_use]
    pub(crate) fn matches_ordering(&self, ord: Option<Ordering>) -> bool {
        let Some(ord) = ord else {
            return false;
        };
        match self {
            Self::Gt(_) => ord == Ordering::Greater,
            Self::Gte(_) => ord == Ordering::Greater || ord == Ordering::Equal,
            Self::Lt(_) => ord == Ordering::Less,
            Self::Lte(_) => ord == Ordering::Less || ord == Ordering::Equal,
            _ => false,
        }
    }
}

/// Path into flat or nested map attributes (`common.proto`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AttributePath {
    /// Path segments (`path[0]` is the top-level attribute key).
    pub path: Vec<String>,
}

impl AttributePath {
    /// Creates a single-segment attribute path.
    #[must_use]
    pub fn single(key: impl Into<String>) -> Self {
        Self {
            path: vec![key.into()],
        }
    }

    /// Creates a multi-segment nested attribute path.
    #[must_use]
    pub fn nested<I, S>(segments: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            path: segments.into_iter().map(Into::into).collect(),
        }
    }
}

/// Top-level log record fields (`logs.proto` `LogRecordField`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogRecordField {
    /// Unspecified field.
    Unspecified,
    /// Log body (`logs.body` `StructArray`).
    Body,
    /// Severity text (`logs.severity_text`).
    SeverityText,
    /// Severity number (`logs.severity_number`).
    SeverityNumber,
    /// 16-byte trace ID (`logs.trace_id`, evaluated as 32-char lowercase hex).
    TraceId,
    /// 8-byte span ID (`logs.span_id`, evaluated as 16-char lowercase hex).
    SpanId,
    /// Event name (`logs.event_name`).
    EventName,
}

/// Instrumentation scope fields (`common.proto`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScopeField {
    /// Unspecified scope field.
    Unspecified,
    /// Scope name (`logs.scope.name`).
    Name,
    /// Scope version (`logs.scope.version`).
    Version,
    /// Scope schema URL (`logs.schema_url`).
    SchemaUrl,
}

/// Field selector for `LogMatcher` (`logs.proto` `LogFieldSelector`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LogFieldSelector {
    /// Top-level log record field.
    RecordField(LogRecordField),
    /// Instrumentation scope field.
    ScopeField(ScopeField),
    /// Log record attribute (`LogAttrs`).
    LogAttribute(AttributePath),
    /// Resource attribute (`ResourceAttrs`).
    ResourceAttribute(AttributePath),
    /// Instrumentation scope attribute (`ScopeAttrs`).
    ScopeAttribute(AttributePath),
    /// Nested field inside a map-valued `logs.body` (`body_field`).
    BodyField(AttributePath),
}

/// Target selector for `LogAdd` and `LogRedact` (`logs.proto` `LogTargetSelector`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LogTargetSelector {
    /// Writable first-class log record field: `Body` (any `ScalarValue`), `SeverityText` /
    /// `EventName` (`String`), or `SeverityNumber` (`Int` in `1..=24`) for `LogAdd`;
    /// `Body`, `SeverityText`, or `EventName` for `LogRedact`. `TraceId` and `SpanId` are
    /// read-only and rejected at compile time per `logs.proto` and `policy.md`.
    RecordField(LogRecordField),
    /// Log record attribute (`LogAttrs`).
    LogAttribute(AttributePath),
    /// Nested field inside a structured (map) log record body (`body_field`).
    BodyField(AttributePath),
}

/// Attribute or structured body selector for `LogRename` and `LogRemove` (`logs.proto` `LogAttributeSelector`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LogAttributeSelector {
    /// Log record attribute (`LogAttrs`).
    LogAttribute(AttributePath),
    /// Nested field inside a structured (map) log record body (`body_field`).
    BodyField(AttributePath),
}

/// Single matcher within a `LogFilterPolicy` or `LogTransformPolicy` (`logs.proto` `LogMatcher`).
#[derive(Debug, Clone, PartialEq)]
pub struct LogMatcher {
    /// Field to inspect.
    pub field: LogFieldSelector,
    /// Predicate to evaluate.
    pub predicate: Predicate,
    /// When true, inverts the boolean result of `predicate`.
    pub negate: bool,
}

/// Atomic log filter policy (`logs.proto` `LogFilterPolicy`).
#[derive(Debug, Clone, PartialEq)]
pub struct LogFilterPolicy {
    /// Conjunction (`AND`) of matchers. Must be non-empty.
    pub matches: Vec<LogMatcher>,
    /// Keep or drop action (`ACTION_KEEP` overrides `ACTION_DROP`).
    pub action: Action,
}

/// Stage 1 transform: rename a log attribute or structured body field (`logs.proto` `LogRename`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRename {
    /// Source attribute or structured body selector.
    pub from: LogAttributeSelector,
    /// Destination attribute or structured body selector.
    pub to: LogAttributeSelector,
    /// When false, does not overwrite an existing `to` field (and leaves `from` intact).
    pub upsert: bool,
}

/// Stage 2 transform: add/set a field/attribute (`logs.proto` `LogAdd`).
#[derive(Debug, Clone, PartialEq)]
pub struct LogAdd {
    /// Target field/attribute to set.
    pub target: LogTargetSelector,
    /// Scalar value to write.
    pub value: ScalarValue,
    /// When false, only writes if `target` does not already exist.
    pub upsert: bool,
}

/// Stage 3 transform: remove a log attribute or structured body field (`logs.proto` `LogRemove`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRemove {
    /// Attribute or structured body field to remove.
    pub target: LogAttributeSelector,
}

/// Stage 4 transform: redact a field/attribute (`logs.proto` `LogRedact`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRedact {
    /// Target field/attribute to redact.
    pub target: LogTargetSelector,
    /// Replacement mask string; defaults to `"[REDACTED]"` when `None`.
    pub replacement: Option<String>,
    /// Optional RE2 regex pattern. When `None`, masks the entire value; when `Some`, replaces
    /// non-overlapping regex matches and expands `$0`, `$1`..`$99`, `${1}`..`${99}`, `${name}`, `$$`.
    pub regex: Option<String>,
}

impl LogRedact {
    /// Returns the effective replacement template (`"[REDACTED]"` when `None`).
    #[inline]
    #[must_use]
    pub fn effective_replacement(&self) -> &str {
        self.replacement.as_deref().unwrap_or("[REDACTED]")
    }
}

/// Atomic log transform policy (`logs.proto` `LogTransformPolicy`).
#[derive(Debug, Clone, PartialEq)]
pub struct LogTransformPolicy {
    /// Conjunction (`AND`) of matchers. Empty `matches` matches all log records (`policy.md` "Log Transform Policy").
    pub matches: Vec<LogMatcher>,
    /// Stage 1: Rename operations.
    pub rename: Vec<LogRename>,
    /// Stage 2: Add operations.
    pub add: Vec<LogAdd>,
    /// Stage 3: Remove operations.
    pub remove: Vec<LogRemove>,
    /// Stage 4: Redact operations.
    pub redact: Vec<LogRedact>,
}

/// Metric filter policy placeholder (`metrics.proto` in `#865`).
#[derive(Debug, Clone, PartialEq)]
pub struct MetricFilterPolicy {
    /// Action (`Keep` or `Drop`).
    pub action: Action,
}

/// Span sampling mode placeholder (`traces.proto` `SamplingMode` in `#865`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SamplingMode {
    /// Unspecified mode.
    Unspecified,
    /// Proportional sampling mode.
    Proportional,
    /// Equalizing sampling mode (spec default).
    Equalizing,
}

/// Span sampling configuration placeholder (`traces.proto` `SamplingConfig` in `#865`).
#[derive(Debug, Clone, PartialEq)]
pub struct SamplingConfig {
    /// Share of matching spans to keep (`0.0..=100.0`).
    pub percentage: Option<f64>,
    /// Sampling mode (defaults to `Equalizing`).
    pub mode: Option<SamplingMode>,
    /// Number of hex digits encoding threshold in tracestate (`1..=14`, defaults to `4`).
    pub sampling_precision: Option<u32>,
}

/// Span sampling policy placeholder (`traces.proto` `SpanSamplingPolicy` in `#865`).
#[derive(Debug, Clone, PartialEq)]
pub struct SpanSamplingPolicy {
    /// Sampling configuration.
    pub sampling: Option<SamplingConfig>,
}

/// Custom or experimental policy payload placeholder (`policies.proto` `Policy.custom_policy` in `#865`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomPolicy {
    /// Protobuf `google.protobuf.Any.type_url` identifying the custom policy schema.
    pub type_url: String,
    /// Raw serialized payload bytes.
    pub value: Vec<u8>,
}

/// Policy definition oneof (`policies.proto` `Policy.definition`).
#[derive(Debug, Clone, PartialEq)]
pub enum PolicyDefinition {
    /// Log filter policy.
    LogFilter(LogFilterPolicy),
    /// Log transform policy (boxed to keep `PolicyDefinition` enum size compact).
    LogTransform(Box<LogTransformPolicy>),
    /// Metric filter policy (unsupported by this log-only engine; kept inert at compile time).
    MetricFilter(MetricFilterPolicy),
    /// Span sampling policy (unsupported by this log-only engine; kept inert at compile time).
    SpanSampling(SpanSamplingPolicy),
    /// Custom policy payload (unsupported by this engine; kept inert at compile time).
    CustomPolicy(CustomPolicy),
}

/// Top-level `opentelemetry.proto.policies.v1development.Policy` (`policies.proto` `Policy`).
#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    /// Unique identifier used for deterministic stage ordering (`policy.md` "Execution Order").
    pub id: String,
    /// Human-readable short name.
    pub name: String,
    /// Explanation of the policy's purpose (`policies.proto` `Policy.description`).
    pub description: String,
    /// Whether the policy is enabled (`policies.proto` `Policy.enabled`, defaults to `true`).
    pub enabled: bool,
    /// Operator routing/organization labels (`policies.proto` `Policy.labels`, not interpreted).
    pub labels: Vec<(String, ScalarValue)>,
    /// Policy definition variant.
    pub definition: PolicyDefinition,
}

impl Policy {
    /// Helper constructor for an enabled `LogFilterPolicy`.
    #[must_use]
    pub fn log_filter(id: impl Into<String>, matches: Vec<LogMatcher>, action: Action) -> Self {
        let id = id.into();
        Self {
            name: id.clone(),
            id,
            description: String::new(),
            enabled: true,
            labels: Vec::new(),
            definition: PolicyDefinition::LogFilter(LogFilterPolicy { matches, action }),
        }
    }

    /// Helper constructor for an enabled `LogTransformPolicy`.
    #[must_use]
    pub fn log_transform(id: impl Into<String>, transform: LogTransformPolicy) -> Self {
        let id = id.into();
        Self {
            name: id.clone(),
            id,
            description: String::new(),
            enabled: true,
            labels: Vec::new(),
            definition: PolicyDefinition::LogTransform(Box::new(transform)),
        }
    }
}

/// Parses a non-negative decimal integer following RE2 `ParseInteger` (`re2/parse.cc`):
/// no leading zeros on multi-digit numbers and rejects values once the running prefix reaches `10^8`.
fn parse_re2_decimal_int(bytes: &[u8]) -> Option<usize> {
    let first = *bytes.first()?;
    if !first.is_ascii_digit() {
        return None;
    }
    if first == b'0' && bytes.get(1).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let mut n: u32 = 0;
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        if n >= 100_000_000 {
            return None;
        }
        n = n * 10 + u32::from(bytes[i] - b'0');
        i += 1;
    }
    Some(i)
}

/// Matches RE2 `MaybeParseRepetition` (`{n}`, `{n,}`, `{n,m}` with no whitespace or leading zeros).
fn match_re2_counted_repetition(bytes: &[u8]) -> Option<usize> {
    if bytes.first() != Some(&b'{') {
        return None;
    }
    let mut i = 1;
    i += parse_re2_decimal_int(&bytes[i..])?;
    match bytes.get(i) {
        Some(&b'}') => Some(i + 1),
        Some(&b',') => {
            i += 1;
            if bytes.get(i) == Some(&b'}') {
                return Some(i + 1);
            }
            i += parse_re2_decimal_int(&bytes[i..])?;
            if bytes.get(i) == Some(&b'}') {
                Some(i + 1)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Matches a POSIX character class inside `[...]` (`[:name:]` or `[:^name:]`).
fn match_posix_char_class(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 5 || bytes[0] != b'[' || bytes[1] != b':' {
        return None;
    }
    let mut i = 2;
    if bytes.get(i) == Some(&b'^') {
        i += 1;
    }
    let name_start = i;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    if i > name_start && bytes.get(i) == Some(&b':') && bytes.get(i + 1) == Some(&b']') {
        Some(i + 2)
    } else {
        None
    }
}

/// Matches Rust-only braced word-boundary assertions (`\b{start}`, `\b{end}`, `\b{start-half}`,
/// `\b{end-half}`) starting at `{`, so they remain rejected instead of being escaped as literal `{`.
fn match_rust_special_word_boundary(bytes: &[u8]) -> Option<usize> {
    for suffix in [
        b"{start}".as_slice(),
        b"{end}".as_slice(),
        b"{start-half}".as_slice(),
        b"{end-half}".as_slice(),
    ] {
        if bytes.starts_with(suffix) {
            return Some(suffix.len());
        }
    }
    None
}

/// Parses an RE2 octal escape starting at `\` (`re2/parse.cc` `ParseEscape`):
/// `\0` consumes 1..=3 octal digits; `\1`..`\7` requires at least 2 octal digits (2..=3 total)
/// so single non-zero digits remain rejected as unsupported backreferences.
fn parse_re2_octal_escape(bytes: &[u8]) -> Option<(u32, usize)> {
    if bytes.first() != Some(&b'\\') {
        return None;
    }
    let d1 = *bytes.get(1)?;
    if !(b'0'..=b'7').contains(&d1) {
        return None;
    }
    if d1 != b'0' && !bytes.get(2).is_some_and(|b| (b'0'..=b'7').contains(b)) {
        return None;
    }
    let mut code = u32::from(d1 - b'0');
    let mut consumed = 2;
    if let Some(&d2 @ b'0'..=b'7') = bytes.get(2) {
        code = code * 8 + u32::from(d2 - b'0');
        consumed = 3;
        if let Some(&d3 @ b'0'..=b'7') = bytes.get(3) {
            code = code * 8 + u32::from(d3 - b'0');
            consumed = 4;
        }
    }
    Some((code, consumed))
}

/// Escapes all regex metacharacters in a literal slice from `\Q...\E`.
fn push_escaped_re2_literal(buf: &mut String, literal: &str) {
    for ch in literal.chars() {
        if matches!(
            ch,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
        ) {
            buf.push('\\');
        }
        buf.push(ch);
    }
}

/// Normalizes RE2 lexical forms that `regex-syntax` parses differently or rejects before AST parsing:
/// - `\Q...\E` quoted literals outside `[...]` (literal up to first `\E` or end of pattern).
/// - RE2 octal escapes (`\0`..`\777`, excluding single `\1`..`\7` backreferences) outside and inside `[...]`.
/// - Non-RE2 `{` outside `[...]` (escaped to `\{` whenever it does not begin `{n}`, `{n,}`, or `{n,m}`
///   with no whitespace or multi-digit leading zeros).
fn normalize_re2_syntax(pat: &str) -> Result<Cow<'_, str>, PolicyError> {
    let bytes = pat.as_bytes();
    let mut out: Option<String> = None;
    let mut last_copied = 0usize;
    let mut i = 0usize;
    let mut in_class = false;
    let mut class_first = false;
    let mut prev_was_open_paren = false;
    let mut prev_was_quantifier = false;
    let mut empty_q_after_quantifier = false;

    while i < bytes.len() {
        if in_class {
            if bytes[i] == b'\\' {
                if let Some((code, len)) = parse_re2_octal_escape(&bytes[i..]) {
                    let buf = out.get_or_insert_with(|| String::with_capacity(pat.len() + 8));
                    buf.push_str(&pat[last_copied..i]);
                    let _ = write!(buf, r"\x{{{code:x}}}");
                    i += len;
                    last_copied = i;
                } else if i + 1 < bytes.len() {
                    let next_len = pat[i + 1..].chars().next().map_or(1, char::len_utf8);
                    i += 1 + next_len;
                } else {
                    i += 1;
                }
                class_first = false;
                continue;
            }
            if bytes[i] == b'['
                && bytes.get(i + 1) == Some(&b':')
                && let Some(len) = match_posix_char_class(&bytes[i..])
            {
                i += len;
                class_first = false;
                continue;
            }
            if bytes[i] == b']' && !class_first {
                in_class = false;
                i += 1;
                continue;
            }
            let ch_len = pat[i..].chars().next().map_or(1, char::len_utf8);
            i += ch_len;
            class_first = false;
            continue;
        }

        if prev_was_open_paren && bytes[i] == b'?' {
            return Err(PolicyError::Compile(format!(
                "invalid regex '{pat}': missing repetition argument"
            )));
        }
        if empty_q_after_quantifier && bytes[i] == b'?' {
            return Err(PolicyError::Compile(format!(
                "invalid regex '{pat}': unsupported non-RE2 stacked repetition operator"
            )));
        }

        match bytes[i] {
            b'(' if bytes.get(i + 1) == Some(&b'?') => {
                prev_was_open_paren = false;
                prev_was_quantifier = false;
                empty_q_after_quantifier = false;
                match bytes.get(i + 2) {
                    Some(&b':') => i += 3,
                    Some(&b'<') => {
                        let start = i + 3;
                        if let Some(end_rel) = memchr::memchr(b'>', &bytes[start..]) {
                            if memchr::memchr(b'\\', &bytes[start..start + end_rel]).is_some() {
                                return Err(PolicyError::Compile(format!(
                                    "invalid regex '{pat}': invalid capture group header"
                                )));
                            }
                            i = start + end_rel + 1;
                        } else {
                            i += 2;
                        }
                    }
                    Some(&b'P') => {
                        if bytes.get(i + 3) == Some(&b'<') {
                            let start = i + 4;
                            if let Some(end_rel) = memchr::memchr(b'>', &bytes[start..]) {
                                if memchr::memchr(b'\\', &bytes[start..start + end_rel]).is_some() {
                                    return Err(PolicyError::Compile(format!(
                                        "invalid regex '{pat}': invalid capture group header"
                                    )));
                                }
                                i = start + end_rel + 1;
                            } else {
                                i += 2;
                            }
                        } else {
                            return Err(PolicyError::Compile(format!(
                                "invalid regex '{pat}': invalid capture group header"
                            )));
                        }
                    }
                    Some(b) if b.is_ascii_alphabetic() || *b == b'-' => {
                        let mut j = i + 2;
                        while j < bytes.len()
                            && (bytes[j].is_ascii_alphabetic() || bytes[j] == b'-')
                        {
                            j += 1;
                        }
                        if bytes.get(j) == Some(&b'\\') {
                            return Err(PolicyError::Compile(format!(
                                "invalid regex '{pat}': invalid flag group header"
                            )));
                        }
                        i = j;
                    }
                    Some(&b'\\') => {
                        return Err(PolicyError::Compile(format!(
                            "invalid regex '{pat}': invalid group header"
                        )));
                    }
                    _ => i += 2,
                }
            }
            b'(' => {
                prev_was_open_paren = true;
                prev_was_quantifier = false;
                empty_q_after_quantifier = false;
                i += 1;
            }
            b'\\' => {
                if i + 1 >= bytes.len() {
                    prev_was_open_paren = false;
                    prev_was_quantifier = false;
                    empty_q_after_quantifier = false;
                    i += 1;
                    continue;
                }
                match bytes[i + 1] {
                    b'Q' => {
                        let buf = out.get_or_insert_with(|| String::with_capacity(pat.len() + 8));
                        buf.push_str(&pat[last_copied..i]);
                        let lit_start = i + 2;
                        let (lit_end, next_i) = match pat[lit_start..].find(r"\E") {
                            Some(rel) => (lit_start + rel, lit_start + rel + 2),
                            None => (bytes.len(), bytes.len()),
                        };
                        if lit_end > lit_start {
                            push_escaped_re2_literal(buf, &pat[lit_start..lit_end]);
                            prev_was_open_paren = false;
                            prev_was_quantifier = false;
                            empty_q_after_quantifier = false;
                        } else {
                            empty_q_after_quantifier |= prev_was_quantifier;
                        }
                        i = next_i;
                        last_copied = i;
                    }
                    b'0'..=b'7' => {
                        prev_was_open_paren = false;
                        prev_was_quantifier = false;
                        empty_q_after_quantifier = false;
                        if let Some((code, len)) = parse_re2_octal_escape(&bytes[i..]) {
                            let buf =
                                out.get_or_insert_with(|| String::with_capacity(pat.len() + 8));
                            buf.push_str(&pat[last_copied..i]);
                            let _ = write!(buf, r"\x{{{code:x}}}");
                            i += len;
                            last_copied = i;
                        } else {
                            return Err(PolicyError::Compile(format!(
                                "invalid regex '{pat}': unsupported non-RE2 backreference or invalid octal escape"
                            )));
                        }
                    }
                    b'x' => {
                        prev_was_open_paren = false;
                        prev_was_quantifier = false;
                        empty_q_after_quantifier = false;
                        if bytes.get(i + 2) == Some(&b'{') {
                            let mut j = i + 3;
                            while j < bytes.len() && bytes[j].is_ascii_hexdigit() {
                                j += 1;
                            }
                            if j > i + 3 && bytes.get(j) == Some(&b'}') {
                                i = j + 1;
                            } else {
                                return Err(PolicyError::Compile(format!(
                                    "invalid regex '{pat}': invalid hex escape"
                                )));
                            }
                        } else if bytes.get(i + 2).is_some_and(u8::is_ascii_hexdigit)
                            && bytes.get(i + 3).is_some_and(u8::is_ascii_hexdigit)
                        {
                            i += 4;
                        } else {
                            return Err(PolicyError::Compile(format!(
                                "invalid regex '{pat}': invalid hex escape"
                            )));
                        }
                    }
                    b'p' | b'P' => {
                        prev_was_open_paren = false;
                        prev_was_quantifier = false;
                        empty_q_after_quantifier = false;
                        if bytes.get(i + 2) == Some(&b'{') {
                            if let Some(close_rel) = memchr::memchr(b'}', &bytes[i + 3..]) {
                                if memchr::memchr(b'\\', &bytes[i + 3..i + 3 + close_rel]).is_some()
                                {
                                    return Err(PolicyError::Compile(format!(
                                        "invalid regex '{pat}': invalid Unicode class escape"
                                    )));
                                }
                                i += 3 + close_rel + 1;
                            } else {
                                return Err(PolicyError::Compile(format!(
                                    "invalid regex '{pat}': unclosed Unicode class escape"
                                )));
                            }
                        } else if bytes.get(i + 2).is_some_and(u8::is_ascii_alphabetic) {
                            i += 3;
                        } else {
                            return Err(PolicyError::Compile(format!(
                                "invalid regex '{pat}': invalid Unicode class escape"
                            )));
                        }
                    }
                    b'b' => {
                        prev_was_open_paren = false;
                        prev_was_quantifier = false;
                        empty_q_after_quantifier = false;
                        if let Some(len) = match_rust_special_word_boundary(&bytes[i + 2..]) {
                            i += 2 + len;
                        } else {
                            i += 2;
                        }
                    }
                    b'u' | b'U' if bytes.get(i + 2) == Some(&b'{') => {
                        prev_was_open_paren = false;
                        prev_was_quantifier = false;
                        empty_q_after_quantifier = false;
                        if let Some(close_rel) = memchr::memchr(b'}', &bytes[i + 3..]) {
                            i += 3 + close_rel + 1;
                        } else {
                            i += 3;
                        }
                    }
                    _ => {
                        prev_was_open_paren = false;
                        prev_was_quantifier = false;
                        empty_q_after_quantifier = false;
                        let next_len = pat[i + 1..].chars().next().map_or(1, char::len_utf8);
                        i += 1 + next_len;
                    }
                }
            }
            b'[' => {
                prev_was_open_paren = false;
                prev_was_quantifier = false;
                empty_q_after_quantifier = false;
                in_class = true;
                i += 1;
                if bytes.get(i) == Some(&b'^') {
                    i += 1;
                }
                class_first = true;
            }
            b'*' | b'+' | b'?' => {
                prev_was_open_paren = false;
                prev_was_quantifier = true;
                empty_q_after_quantifier = false;
                i += 1;
            }
            b'{' => {
                prev_was_open_paren = false;
                empty_q_after_quantifier = false;
                if let Some(len) = match_re2_counted_repetition(&bytes[i..]) {
                    prev_was_quantifier = true;
                    i += len;
                } else {
                    prev_was_quantifier = false;
                    let buf = out.get_or_insert_with(|| String::with_capacity(pat.len() + 8));
                    buf.push_str(&pat[last_copied..i]);
                    buf.push_str(r"\{");
                    i += 1;
                    last_copied = i;
                }
            }
            _ => {
                prev_was_open_paren = false;
                prev_was_quantifier = false;
                empty_q_after_quantifier = false;
                let ch_len = pat[i..].chars().next().map_or(1, char::len_utf8);
                i += ch_len;
            }
        }
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&pat[last_copied..]);
            Ok(Cow::Owned(buf))
        }
        None => Ok(Cow::Borrowed(pat)),
    }
}

/// Parses, validates RE2-only syntax, and translates an RE2 pattern directly into a
/// `regex_syntax::hir::Hir` (with ASCII-only `\d`/`\w`/`\s`/`\b`/`\B` and `multi_line(false)`)
/// without printing or double-parsing the rewritten AST.
pub(crate) fn parse_re2_hir(pat: &str) -> Result<Hir, PolicyError> {
    if pat.len() > MAX_REGEX_PATTERN_BYTES {
        return Err(PolicyError::Compile(format!(
            "regex exceeds maximum length of {MAX_REGEX_PATTERN_BYTES} bytes"
        )));
    }
    let normalized = normalize_re2_syntax(pat)?;
    let mut ast = ast::parse::ParserBuilder::new()
        .nest_limit(MAX_REGEX_NESTING)
        .build()
        .parse(&normalized)
        .map_err(|e| PolicyError::Compile(format!("invalid regex '{pat}': {e}")))?;
    rewrite_re2_ast(&mut ast, MAX_RE2_REPEAT_COUNT)?;
    TranslatorBuilder::new()
        .multi_line(false)
        .build()
        .translate(&normalized, &ast)
        .map_err(|e| PolicyError::Compile(format!("invalid regex '{pat}': {e}")))
}

/// Compiles a bounded `regex_automata::meta::Regex` for filter/transform matching (no captures)
/// directly from a pre-parsed `Hir`.
pub(crate) fn compile_matcher_regex(pat: &str) -> Result<(Hir, MetaRegex), PolicyError> {
    let hir = parse_re2_hir(pat)?;
    let re = MetaRegex::builder()
        .configure(
            MetaConfig::new()
                .which_captures(WhichCaptures::None)
                .nfa_size_limit(Some(MAX_REGEX_NFA_BYTES))
                .hybrid(true)
                .hybrid_cache_capacity(MAX_REGEX_HYBRID_CACHE_BYTES)
                .dfa(false),
        )
        .build_from_hir(&hir)
        .map_err(|e| PolicyError::Compile(format!("invalid regex '{pat}': {e}")))?;
    Ok((hir, re))
}

/// Compiles a bounded `regex_automata::meta::Regex` for `LogRedact` replacement directly from a
/// pre-parsed `Hir`. Rejects empty `pat` per `policy.md` ("Redact") and omits capture tracking
/// (`WhichCaptures::Implicit`) when `needs_captures` is `false`.
pub(crate) fn compile_redact_regex(
    pat: &str,
    needs_captures: bool,
) -> Result<MetaRegex, PolicyError> {
    if pat.is_empty() {
        return Err(PolicyError::Compile(
            "redact regex must not be empty (leave pattern unset for whole-field redaction)".into(),
        ));
    }
    let hir = parse_re2_hir(pat)?;
    let which = if needs_captures {
        WhichCaptures::All
    } else {
        WhichCaptures::Implicit
    };
    MetaRegex::builder()
        .configure(
            MetaConfig::new()
                .which_captures(which)
                .nfa_size_limit(Some(MAX_REGEX_NFA_BYTES))
                .hybrid(true)
                .hybrid_cache_capacity(MAX_REGEX_HYBRID_CACHE_BYTES)
                .dfa(false),
        )
        .build_from_hir(&hir)
        .map_err(|e| PolicyError::Compile(format!("invalid regex '{pat}': {e}")))
}

fn validate_re2_flags(flags: &Flags) -> Result<(), PolicyError> {
    for item in &flags.items {
        if let FlagsItemKind::Flag(flag) = item.kind
            && matches!(flag, Flag::IgnoreWhitespace | Flag::Unicode | Flag::CRLF)
        {
            return Err(PolicyError::Compile(format!(
                "unsupported non-RE2 regex flag '{flag:?}'"
            )));
        }
    }
    Ok(())
}

fn re2_lit(span: Span, c: char) -> Literal {
    let kind = match c {
        '\t' => LiteralKind::Special(SpecialLiteralKind::Tab),
        '\n' => LiteralKind::Special(SpecialLiteralKind::LineFeed),
        '\x0c' => LiteralKind::Special(SpecialLiteralKind::FormFeed),
        '\r' => LiteralKind::Special(SpecialLiteralKind::CarriageReturn),
        ' ' => LiteralKind::HexFixed(HexLiteralKind::X),
        _ => LiteralKind::Verbatim,
    };
    Literal { span, kind, c }
}

fn re2_range(span: Span, start: char, end: char) -> ClassSetItem {
    ClassSetItem::Range(ClassSetRange {
        span,
        start: re2_lit(span, start),
        end: re2_lit(span, end),
    })
}

fn re2_perl_bracketed(perl: &ClassPerl) -> ClassBracketed {
    let span = perl.span;
    let items = match perl.kind {
        ClassPerlKind::Digit => vec![re2_range(span, '0', '9')],
        ClassPerlKind::Word => vec![
            re2_range(span, '0', '9'),
            re2_range(span, 'A', 'Z'),
            re2_range(span, 'a', 'z'),
            ClassSetItem::Literal(re2_lit(span, '_')),
        ],
        // RE2 defines \s as [\t\n\f\r ] (note: excludes \v / \x0b).
        ClassPerlKind::Space => vec![
            ClassSetItem::Literal(re2_lit(span, '\t')),
            ClassSetItem::Literal(re2_lit(span, '\n')),
            ClassSetItem::Literal(re2_lit(span, '\x0c')),
            ClassSetItem::Literal(re2_lit(span, '\r')),
            ClassSetItem::Literal(re2_lit(span, ' ')),
        ],
    };
    ClassBracketed {
        span,
        negated: perl.negated,
        kind: ClassSet::Item(ClassSetItem::Union(ClassSetUnion { span, items })),
    }
}

fn wrap_negated_flag(span: Span, flag: Flag, inner: Ast) -> Ast {
    Ast::group(Group {
        span,
        kind: GroupKind::NonCapturing(Flags {
            span,
            items: vec![
                FlagsItem {
                    span,
                    kind: FlagsItemKind::Negation,
                },
                FlagsItem {
                    span,
                    kind: FlagsItemKind::Flag(flag),
                },
            ],
        }),
        ast: Box::new(inner),
    })
}

fn validate_re2_literal(lit: &Literal) -> Result<(), PolicyError> {
    if matches!(
        lit.kind,
        LiteralKind::HexFixed(HexLiteralKind::UnicodeShort | HexLiteralKind::UnicodeLong)
            | LiteralKind::HexBrace(HexLiteralKind::UnicodeShort | HexLiteralKind::UnicodeLong)
    ) {
        return Err(PolicyError::Compile(
            "unsupported non-RE2 Unicode hex escape (\\u/\\U); use \\xHH or \\x{H+}".into(),
        ));
    }
    Ok(())
}

/// Sorted allowlist of case-sensitive Unicode group names accepted by RE2 (`\p{Name}` / `\P{Name}`):
/// `"Any"`, 1- and 2-letter General Categories (excluding UTF-16 surrogates `Cs`, which cannot
/// appear in UTF-8 and are not defined in `regex-syntax`), and canonical Unicode Script names.
/// Rejects Rust-only Unicode binary properties (`White_Space`, `Emoji`, `Alphabetic`, etc.),
/// long category names (`Letter`), non-RE2 shorthands (`ASCII`, `Assigned`, `Latn`), and non-canonical case.
pub(crate) const RE2_UNICODE_GROUPS: &[&str] = &[
    "Adlam",
    "Ahom",
    "Anatolian_Hieroglyphs",
    "Any",
    "Arabic",
    "Armenian",
    "Avestan",
    "Balinese",
    "Bamum",
    "Bassa_Vah",
    "Batak",
    "Bengali",
    "Bhaiksuki",
    "Bopomofo",
    "Brahmi",
    "Braille",
    "Buginese",
    "Buhid",
    "C",
    "Canadian_Aboriginal",
    "Carian",
    "Caucasian_Albanian",
    "Cc",
    "Cf",
    "Chakma",
    "Cham",
    "Cherokee",
    "Chorasmian",
    "Co",
    "Common",
    "Coptic",
    "Cuneiform",
    "Cypriot",
    "Cypro_Minoan",
    "Cyrillic",
    "Deseret",
    "Devanagari",
    "Dives_Akuru",
    "Dogra",
    "Duployan",
    "Egyptian_Hieroglyphs",
    "Elbasan",
    "Elymaic",
    "Ethiopic",
    "Garay",
    "Georgian",
    "Glagolitic",
    "Gothic",
    "Grantha",
    "Greek",
    "Gujarati",
    "Gunjala_Gondi",
    "Gurmukhi",
    "Gurung_Khema",
    "Han",
    "Hangul",
    "Hanifi_Rohingya",
    "Hanunoo",
    "Hatran",
    "Hebrew",
    "Hiragana",
    "Imperial_Aramaic",
    "Inherited",
    "Inscriptional_Pahlavi",
    "Inscriptional_Parthian",
    "Javanese",
    "Kaithi",
    "Kannada",
    "Katakana",
    "Kawi",
    "Kayah_Li",
    "Kharoshthi",
    "Khitan_Small_Script",
    "Khmer",
    "Khojki",
    "Khudawadi",
    "Kirat_Rai",
    "L",
    "Lao",
    "Latin",
    "Lepcha",
    "Limbu",
    "Linear_A",
    "Linear_B",
    "Lisu",
    "Ll",
    "Lm",
    "Lo",
    "Lt",
    "Lu",
    "Lycian",
    "Lydian",
    "M",
    "Mahajani",
    "Makasar",
    "Malayalam",
    "Mandaic",
    "Manichaean",
    "Marchen",
    "Masaram_Gondi",
    "Mc",
    "Me",
    "Medefaidrin",
    "Meetei_Mayek",
    "Mende_Kikakui",
    "Meroitic_Cursive",
    "Meroitic_Hieroglyphs",
    "Miao",
    "Mn",
    "Modi",
    "Mongolian",
    "Mro",
    "Multani",
    "Myanmar",
    "N",
    "Nabataean",
    "Nag_Mundari",
    "Nandinagari",
    "Nd",
    "New_Tai_Lue",
    "Newa",
    "Nko",
    "Nl",
    "No",
    "Nushu",
    "Nyiakeng_Puachue_Hmong",
    "Ogham",
    "Ol_Chiki",
    "Ol_Onal",
    "Old_Hungarian",
    "Old_Italic",
    "Old_North_Arabian",
    "Old_Permic",
    "Old_Persian",
    "Old_Sogdian",
    "Old_South_Arabian",
    "Old_Turkic",
    "Old_Uyghur",
    "Oriya",
    "Osage",
    "Osmanya",
    "P",
    "Pahawh_Hmong",
    "Palmyrene",
    "Pau_Cin_Hau",
    "Pc",
    "Pd",
    "Pe",
    "Pf",
    "Phags_Pa",
    "Phoenician",
    "Pi",
    "Po",
    "Ps",
    "Psalter_Pahlavi",
    "Rejang",
    "Runic",
    "S",
    "Samaritan",
    "Saurashtra",
    "Sc",
    "Sharada",
    "Shavian",
    "Siddham",
    "SignWriting",
    "Sinhala",
    "Sk",
    "Sm",
    "So",
    "Sogdian",
    "Sora_Sompeng",
    "Soyombo",
    "Sundanese",
    "Sunuwar",
    "Syloti_Nagri",
    "Syriac",
    "Tagalog",
    "Tagbanwa",
    "Tai_Le",
    "Tai_Tham",
    "Tai_Viet",
    "Takri",
    "Tamil",
    "Tangsa",
    "Tangut",
    "Telugu",
    "Thaana",
    "Thai",
    "Tibetan",
    "Tifinagh",
    "Tirhuta",
    "Todhri",
    "Toto",
    "Tulu_Tigalari",
    "Ugaritic",
    "Vai",
    "Vithkuqi",
    "Wancho",
    "Warang_Citi",
    "Yezidi",
    "Yi",
    "Z",
    "Zanabazar_Square",
    "Zl",
    "Zp",
    "Zs",
];

fn re2_named_unicode(span: Span, name: &str) -> ClassSetItem {
    ClassSetItem::Unicode(ClassUnicode {
        span,
        negated: false,
        kind: ClassUnicodeKind::Named(name.to_owned()),
    })
}

/// RE2's `C` Unicode category is `Cc | Cf | Cs | Co` (excluding unassigned `Cn`), whereas
/// `regex-syntax` includes `Cn` in `C`. Because `Cs` surrogates cannot appear in valid UTF-8,
/// rewriting `C` to `[\p{Cc}\p{Cf}\p{Co}]` (or negated `[^\p{Cc}\p{Cf}\p{Co}]`) matches RE2.
fn re2_other_category_bracketed(span: Span, negated: bool) -> ClassBracketed {
    ClassBracketed {
        span,
        negated,
        kind: ClassSet::Item(ClassSetItem::Union(ClassSetUnion {
            span,
            items: vec![
                re2_named_unicode(span, "Cc"),
                re2_named_unicode(span, "Cf"),
                re2_named_unicode(span, "Co"),
            ],
        })),
    }
}

fn rewrite_re2_unicode_class(
    class: &mut ClassUnicode,
) -> Result<Option<ClassBracketed>, PolicyError> {
    match &mut class.kind {
        ClassUnicodeKind::OneLetter(c) => match c {
            'C' => Ok(Some(re2_other_category_bracketed(
                class.span,
                class.negated,
            ))),
            'L' | 'M' | 'N' | 'P' | 'S' | 'Z' => Ok(None),
            _ => Err(PolicyError::Compile(format!(
                "unsupported non-RE2 Unicode character class '\\p{c}'"
            ))),
        },
        ClassUnicodeKind::Named(name) => {
            // RE2 supports leading `^` negation inside braced Unicode classes (`\p{^Name}` == `\P{Name}`,
            // `\P{^Name}` == `\p{Name}`), which `regex-syntax` parses as a literal `"^Name"`.
            let (lookup, flip_negated) = match name.strip_prefix('^') {
                Some(stripped) => (stripped, true),
                None => (name.as_str(), false),
            };
            if RE2_UNICODE_GROUPS.binary_search(&lookup).is_ok() {
                let negated = class.negated ^ flip_negated;
                if lookup == "C" {
                    return Ok(Some(re2_other_category_bracketed(class.span, negated)));
                }
                if flip_negated {
                    class.negated = negated;
                    *name = lookup.to_owned();
                }
                Ok(None)
            } else {
                Err(PolicyError::Compile(format!(
                    "unsupported non-RE2 Unicode character class '\\p{{{name}}}'"
                )))
            }
        }
        ClassUnicodeKind::NamedValue { .. } => Err(PolicyError::Compile(
            "unsupported non-RE2 Unicode property key=value syntax".into(),
        )),
    }
}

fn rewrite_re2_class_set(set: &mut ClassSet) -> Result<(), PolicyError> {
    match set {
        ClassSet::Item(item) => rewrite_re2_class_item(item),
        ClassSet::BinaryOp(_) => Err(PolicyError::Compile(
            "unsupported non-RE2 character-class set operator (&&, --, ~~)".into(),
        )),
    }
}

fn rewrite_re2_class_item(item: &mut ClassSetItem) -> Result<(), PolicyError> {
    match item {
        ClassSetItem::Perl(perl) => {
            *item = ClassSetItem::Bracketed(Box::new(re2_perl_bracketed(perl)));
            Ok(())
        }
        ClassSetItem::Bracketed(_) => Err(PolicyError::Compile(
            "unsupported non-RE2 nested bracketed character class".into(),
        )),
        ClassSetItem::Union(union) => {
            for child in &mut union.items {
                rewrite_re2_class_item(child)?;
            }
            Ok(())
        }
        ClassSetItem::Literal(lit) => validate_re2_literal(lit),
        ClassSetItem::Range(range) => {
            validate_re2_literal(&range.start)?;
            validate_re2_literal(&range.end)
        }
        ClassSetItem::Unicode(u) => {
            if let Some(bracketed) = rewrite_re2_unicode_class(u)? {
                *item = ClassSetItem::Bracketed(Box::new(bracketed));
            }
            Ok(())
        }
        ClassSetItem::Empty(_) | ClassSetItem::Ascii(_) => Ok(()),
    }
}

fn rewrite_re2_ast(ast: &mut Ast, repeat_budget: u32) -> Result<(), PolicyError> {
    match ast {
        Ast::Flags(set_flags) => validate_re2_flags(&set_flags.flags),
        Ast::ClassPerl(perl) => {
            // Rewrites \d, \w, \s (and negations) to RE2 ASCII definitions while keeping `(?i)\w`
            // consistent with `(?i)[\w]` and RE2's Unicode case folding.
            *ast = Ast::class_bracketed(re2_perl_bracketed(perl));
            Ok(())
        }
        Ast::Assertion(a) => match &a.kind {
            AssertionKind::WordBoundary | AssertionKind::NotWordBoundary => {
                let span = a.span;
                let inner = Ast::assertion((**a).clone());
                *ast = wrap_negated_flag(span, Flag::Unicode, inner);
                Ok(())
            }
            AssertionKind::StartLine
            | AssertionKind::EndLine
            | AssertionKind::StartText
            | AssertionKind::EndText => Ok(()),
            other => Err(PolicyError::Compile(format!(
                "unsupported non-RE2 regex assertion '{other:?}'"
            ))),
        },
        Ast::ClassBracketed(cb) => rewrite_re2_class_set(&mut cb.kind),
        Ast::Repetition(rep) => {
            if matches!(&*rep.ast, Ast::Repetition(_)) {
                return Err(PolicyError::Compile(
                    "unsupported non-RE2 stacked repetition operator".into(),
                ));
            }
            let next_budget = match &rep.op.kind {
                RepetitionKind::Range(range) => {
                    let (min, max) = match *range {
                        RepetitionRange::Exactly(n) => (n, Some(n)),
                        RepetitionRange::AtLeast(n) => (n, None),
                        RepetitionRange::Bounded(lo, hi) => (lo, Some(hi)),
                    };
                    if min > MAX_RE2_REPEAT_COUNT || max.is_some_and(|hi| hi > MAX_RE2_REPEAT_COUNT)
                    {
                        return Err(PolicyError::Compile(format!(
                            "regex repetition count exceeds RE2 maximum of {MAX_RE2_REPEAT_COUNT}"
                        )));
                    }
                    let factor = max.unwrap_or(min);
                    if factor > 0 {
                        let remaining = repeat_budget / factor;
                        if remaining == 0 {
                            return Err(PolicyError::Compile(format!(
                                "nested regex repetition count exceeds RE2 maximum of {MAX_RE2_REPEAT_COUNT}"
                            )));
                        }
                        remaining
                    } else {
                        repeat_budget
                    }
                }
                RepetitionKind::ZeroOrOne
                | RepetitionKind::ZeroOrMore
                | RepetitionKind::OneOrMore => repeat_budget,
            };
            rewrite_re2_ast(&mut rep.ast, next_budget)
        }
        Ast::Group(group) => {
            match &group.kind {
                GroupKind::NonCapturing(flags) => validate_re2_flags(flags)?,
                GroupKind::CaptureName { name, .. } => {
                    if name.name.is_empty()
                        || !name
                            .name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    {
                        return Err(PolicyError::Compile(format!(
                            "unsupported non-RE2 capture group name '{}'",
                            name.name
                        )));
                    }
                }
                GroupKind::CaptureIndex(_) => {}
            }
            rewrite_re2_ast(&mut group.ast, repeat_budget)
        }
        Ast::Alternation(alt) => {
            for sub in &mut alt.asts {
                rewrite_re2_ast(sub, repeat_budget)?;
            }
            Ok(())
        }
        Ast::Concat(concat) => {
            for sub in &mut concat.asts {
                rewrite_re2_ast(sub, repeat_budget)?;
            }
            Ok(())
        }
        Ast::Literal(lit) => validate_re2_literal(lit),
        Ast::ClassUnicode(u) => {
            if let Some(bracketed) = rewrite_re2_unicode_class(u)? {
                *ast = Ast::class_bracketed(bracketed);
            }
            Ok(())
        }
        Ast::Empty(_) | Ast::Dot(_) => Ok(()),
    }
}

#[inline]
fn push_bounded(dst: &mut String, slice: &str, max_output_bytes: usize) -> Result<(), PolicyError> {
    if slice.len() > max_output_bytes.saturating_sub(dst.len()) {
        return Err(PolicyError::Evaluation(format!(
            "regex redaction output exceeds maximum size of {max_output_bytes} bytes"
        )));
    }
    dst.push_str(slice);
    Ok(())
}

/// Expands RE2 / Rust regex replacement template syntax (`$0`, `$1`..`$99`, `${1}`..`${99}`, `${name}`, `$$`)
/// against a `regex_automata::meta::Regex` match per `policy.md` ("Redact").
///
/// Uses a single-pass `find_iter` fast path when `replacement_template` contains no `$`,
/// reuses a caller-supplied `Captures` buffer (allocating one only if `None`) when capture
/// expansion is needed, and enforces a bounded output size (`haystack.len() + MAX_REDACTION_EXPANSION_BYTES`)
/// before appending so repeated matches cannot cause unbounded allocation.
pub(crate) fn apply_regex_redaction_with_caps(
    re: &MetaRegex,
    haystack: &str,
    replacement_template: &str,
    caps: Option<&mut regex_automata::util::captures::Captures>,
) -> Result<Option<String>, PolicyError> {
    apply_regex_redaction_with_limit(
        re,
        haystack,
        replacement_template,
        caps,
        haystack.len().saturating_add(MAX_REDACTION_EXPANSION_BYTES),
    )
}

/// Applies regex redaction enforcing an explicit `max_output_bytes` ceiling before appending in
/// both the literal and capture paths. Returns `PolicyError::Evaluation` on overflow so the caller
/// can preserve the original record.
pub(crate) fn apply_regex_redaction_with_limit(
    re: &MetaRegex,
    haystack: &str,
    replacement_template: &str,
    caps: Option<&mut regex_automata::util::captures::Captures>,
    max_output_bytes: usize,
) -> Result<Option<String>, PolicyError> {
    if !replacement_template.contains('$') {
        let mut iter = re.find_iter(haystack);
        let Some(first) = iter.next() else {
            return Ok(None);
        };
        let mut out = String::with_capacity(haystack.len().min(max_output_bytes));
        push_bounded(&mut out, &haystack[..first.start()], max_output_bytes)?;
        push_bounded(&mut out, replacement_template, max_output_bytes)?;
        let mut last_end = first.end();
        for m in iter {
            push_bounded(&mut out, &haystack[last_end..m.start()], max_output_bytes)?;
            push_bounded(&mut out, replacement_template, max_output_bytes)?;
            last_end = m.end();
        }
        push_bounded(&mut out, &haystack[last_end..], max_output_bytes)?;
        return Ok(Some(out));
    }

    let group_info = re.group_info();
    let mut local_caps;
    let caps = match caps {
        Some(c) => c,
        None => {
            local_caps = re.create_captures();
            &mut local_caps
        }
    };
    let mut searcher = Searcher::new(Input::new(haystack));
    let mut out: Option<String> = None;
    let mut tokens: Option<Vec<RedactionToken<'_>>> = None;
    let mut last_end = 0;

    while let Some(m0) = searcher.advance(|input| {
        re.search_captures(input, caps);
        Ok(caps.get_match())
    }) {
        let dst =
            out.get_or_insert_with(|| String::with_capacity(haystack.len().min(max_output_bytes)));
        let parsed_tokens = tokens
            .get_or_insert_with(|| parse_redaction_template(replacement_template, group_info));
        push_bounded(dst, &haystack[last_end..m0.start()], max_output_bytes)?;
        expand_redaction_tokens(parsed_tokens, haystack, caps, dst, max_output_bytes)?;
        last_end = m0.end();
    }

    let Some(mut out) = out else {
        return Ok(None);
    };
    push_bounded(&mut out, &haystack[last_end..], max_output_bytes)?;
    Ok(Some(out))
}

#[cfg(test)]
pub(crate) fn apply_regex_redaction(
    re: &MetaRegex,
    haystack: &str,
    replacement_template: &str,
) -> Result<Option<String>, PolicyError> {
    apply_regex_redaction_with_caps(re, haystack, replacement_template, None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RedactionToken<'a> {
    Literal(&'a str),
    Group(usize),
}

/// Tokenizes an RE2 / Rust replacement template once in a single linear forward pass, resolving
/// numbered (`$0`..`$99`, `${0}`..`${99}`) and named (`${name}`) references against `group_info`
/// while preserving literal fallback for malformed or unclosed `${` references.
fn parse_redaction_template<'a>(
    template: &'a str,
    group_info: &regex_automata::util::captures::GroupInfo,
) -> Vec<RedactionToken<'a>> {
    let bytes = template.as_bytes();
    let mut tokens = Vec::new();
    let mut lit_start = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let Some(off) = memchr::memchr(b'$', &bytes[i..]) else {
            break;
        };
        let dollar = i + off;
        if dollar + 1 >= bytes.len() {
            break;
        }
        match bytes[dollar + 1] {
            b'$' => {
                tokens.push(RedactionToken::Literal(&template[lit_start..=dollar]));
                i = dollar + 2;
                lit_start = i;
            }
            b'{' => {
                let mut j = dollar + 2;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                if j > dollar + 2 && j < bytes.len() && bytes[j] == b'}' {
                    if dollar > lit_start {
                        tokens.push(RedactionToken::Literal(&template[lit_start..dollar]));
                    }
                    let key = &template[dollar + 2..j];
                    if key.bytes().all(|b| b.is_ascii_digit()) {
                        if let Ok(idx) = key.parse::<usize>() {
                            tokens.push(RedactionToken::Group(idx));
                        }
                    } else if let Some(idx) = group_info.to_index(PatternID::ZERO, key) {
                        tokens.push(RedactionToken::Group(idx));
                    }
                    i = j + 1;
                    lit_start = i;
                } else {
                    // Every byte in `dollar + 2..j` is ASCII alphanumeric or `_` (contains no `$`),
                    // so keep `[lit_start..j]` in the active literal span and advance directly to `j`.
                    i = j;
                }
            }
            b'0'..=b'9' => {
                if dollar > lit_start {
                    tokens.push(RedactionToken::Literal(&template[lit_start..dollar]));
                }
                let d1 = (bytes[dollar + 1] - b'0') as usize;
                let (idx, consumed) =
                    if dollar + 2 < bytes.len() && bytes[dollar + 2].is_ascii_digit() {
                        let d2 = (bytes[dollar + 2] - b'0') as usize;
                        (d1 * 10 + d2, 3)
                    } else {
                        (d1, 2)
                    };
                tokens.push(RedactionToken::Group(idx));
                i = dollar + consumed;
                lit_start = i;
            }
            _ => {
                i = dollar + 1;
            }
        }
    }

    if lit_start < bytes.len() {
        tokens.push(RedactionToken::Literal(&template[lit_start..]));
    }
    tokens
}

fn expand_redaction_tokens(
    tokens: &[RedactionToken<'_>],
    haystack: &str,
    caps: &regex_automata::util::captures::Captures,
    dst: &mut String,
    max_output_bytes: usize,
) -> Result<(), PolicyError> {
    for &token in tokens {
        match token {
            RedactionToken::Literal(lit) => push_bounded(dst, lit, max_output_bytes)?,
            RedactionToken::Group(idx) => {
                if let Some(span) = caps.get_group(idx) {
                    push_bounded(dst, &haystack[span.range()], max_output_bytes)?;
                }
            }
        }
    }
    Ok(())
}
