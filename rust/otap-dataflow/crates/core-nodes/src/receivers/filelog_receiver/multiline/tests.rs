// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;

fn config(mode: GroupingMode) -> MultilineConfig {
    MultilineConfig {
        line: LineConfig {
            encoding: Encoding::Utf8,
            on_decode_error: OnDecodeError::PreserveRaw,
            max_line_bytes: 64,
            max_record_bytes: 128,
            oversize: OversizeBehavior::Split,
        },
        max_lines: 10,
        mode,
    }
}
fn make(
    config: MultilineConfig,
    source: &str,
    start: RecordStart,
) -> (MultilineFramer, BoundaryMatcher) {
    let mode = if config.line.encoding == Encoding::Raw {
        PatternMode::Raw
    } else {
        PatternMode::Text
    };
    let pattern = BoundaryPattern::compile(source, mode).unwrap();
    let matcher = pattern.matcher();
    (
        MultilineFramer::new(config, pattern, start).unwrap(),
        matcher,
    )
}
fn feed(
    framer: &mut MultilineFramer,
    matcher: &mut BoundaryMatcher,
    input: &[u8],
    output: &mut Vec<RecordFrame>,
) -> Result<(), MultilineFailure> {
    let mut pos = 0;
    for _ in 0..100_000 {
        let step = framer.next(framer.next_expected_input_offset(), &input[pos..], matcher)?;
        pos += step.consumed;
        if let Some(frame) = step.frame {
            if framer.next_expected_input_offset() > frame.frame_range.end {
                assert_eq!(framer.pending_source_start(), Some(frame.frame_range.end));
            }
            output.push(frame);
        }
        if !step.advanced {
            assert_eq!(pos, input.len());
            return Ok(());
        }
    }
    panic!("step loop did not stop");
}
fn complete(
    framer: &mut MultilineFramer,
    matcher: &mut BoundaryMatcher,
    reason: PartialCompletion,
    output: &mut Vec<RecordFrame>,
) -> Result<(), MultilineFailure> {
    for _ in 0..100_000 {
        let step = framer.complete_partial(reason, matcher)?;
        if let Some(frame) = step.frame {
            if framer.next_expected_input_offset() > frame.frame_range.end {
                assert_eq!(framer.pending_source_start(), Some(frame.frame_range.end));
            }
            output.push(frame);
        }
        if step.complete {
            return Ok(());
        }
    }
    panic!("completion loop did not stop");
}
fn bytes(frame: &RecordFrame) -> &[u8] {
    match &frame.body {
        LineBody::Text(s) => s.as_bytes(),
        LineBody::Bytes(b) => b,
    }
}

/// Scenario: Start mode encounters unmatched input, a new start, and an authorized idle boundary.
/// Guarantees: Fallback, internal LF, output ordering, and exact source ranges are preserved.
#[test]
fn start_boundaries() {
    let (mut f, mut m) = make(
        config(GroupingMode::Start),
        "^START",
        RecordStart::NewStream,
    );
    let mut out = vec![];
    feed(&mut f, &mut m, b"noise\nSTART\na\nSTART\nb\n", &mut out).unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(bytes(&out[0]), b"noise");
    assert_eq!(out[0].ending, RecordEnding::PatternNotMatched);
    assert_eq!(bytes(&out[1]), b"START\na");
    assert_eq!(out[1].frame_range, SourceRange { start: 6, end: 14 });
    assert_eq!(out[1].body_range, SourceRange { start: 6, end: 13 });
    complete(&mut f, &mut m, PartialCompletion::Idle, &mut out).unwrap();
    assert_eq!(bytes(&out[2]), b"START\nb");
    assert_eq!(out[2].ending, RecordEnding::Idle);
}

/// Scenario: End mode groups empty lines, CR, and NUL before the matching final line.
/// Guarantees: Only the final LF is omitted and a match includes the entire matching line.
#[test]
fn end_boundaries() {
    let (mut f, mut m) = make(config(GroupingMode::End), "^END$", RecordStart::NewStream);
    let mut out = vec![];
    feed(&mut f, &mut m, b"\nA\r\n\0\nEND\n", &mut out).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(bytes(&out[0]), b"\nA\r\n\0\nEND");
    assert_eq!(out[0].frame_range, SourceRange { start: 0, end: 10 });
    assert_eq!(out[0].ending, RecordEnding::EndPattern);
}

/// Scenario: A line within its own limit crosses the combined record limit.
/// Guarantees: Split fragments reconstruct the trigger-line-bounded record and carry its known end.
#[test]
fn known_end_split() {
    let mut c = config(GroupingMode::End);
    c.line.max_record_bytes = 5;
    let (mut f, mut m) = make(c, "^END$", RecordStart::NewStream);
    let mut out = vec![];
    feed(&mut f, &mut m, b"abc\ndef\n", &mut out).unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(bytes(&out[0]), b"abc\nd");
    assert_eq!(bytes(&out[1]), b"ef");
    assert!(
        out.iter()
            .all(|frame| matches!(frame.body, LineBody::Bytes(_)))
    );
    assert_eq!(
        out[0].continuation,
        Some(RecordContinuation {
            record_start_offset: 0,
            record_end_offset: 8,
            next_fragment_index: 1
        })
    );
    assert_eq!(out[0].frame_range.end, 5);
    assert!(out[1].fragment.unwrap().is_last);
    assert_eq!(out[1].frame_range, SourceRange { start: 5, end: 8 });
}

/// Scenario: A physical line exceeds its limit after an unfinished multiline group.
/// Guarantees: The earlier group emits first and the oversized line is isolated and bounded.
#[test]
fn oversized_line_order() {
    let mut c = config(GroupingMode::End);
    c.line.max_line_bytes = 4;
    let (mut f, mut m) = make(c, "END", RecordStart::NewStream);
    let mut out = vec![];
    feed(&mut f, &mut m, b"a\n123456\n", &mut out).unwrap();
    assert_eq!(out.len(), 3);
    assert_eq!(bytes(&out[0]), b"a");
    assert_eq!(out[0].ending, RecordEnding::OversizeLineBoundary);
    assert_eq!(bytes(&out[1]), b"1234");
    assert_eq!(out[1].continuation.unwrap().record_end_offset, 0);
    assert_eq!(bytes(&out[2]), b"56");
}

/// Scenario: A source resumes inside a known-end split sequence that contains another LF.
/// Guarantees: Resume suppresses pattern/line-count decisions and stops at the stored end.
#[test]
fn known_end_recovery() {
    let mut c = config(GroupingMode::Start);
    c.line.max_record_bytes = 4;
    c.max_lines = 1;
    let start = RecordStart::Continuation {
        offset: 2,
        continuation: RecordContinuation {
            record_start_offset: 0,
            record_end_offset: 9,
            next_fragment_index: 1,
        },
    };
    let (mut f, mut m) = make(c, "^", start);
    let mut out = vec![];
    feed(&mut f, &mut m, b"c\ndefg\nz\n", &mut out).unwrap();
    assert_eq!(bytes(&out[0]), b"c\nde");
    assert_eq!(out[0].frame_range, SourceRange { start: 2, end: 6 });
    assert_eq!(bytes(&out[1]), b"fg");
    assert_eq!(out[1].frame_range.end, 9);
    assert_eq!(out[1].fragment.unwrap().index, 2);
    assert_eq!(bytes(&out[2]), b"z");
    assert!(out[2].fragment.is_none());
}

fn encoded(text: &str, encoding: Encoding) -> Vec<u8> {
    match encoding {
        Encoding::Utf16Le => text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
        Encoding::Utf16Be => text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
        _ => text.as_bytes().to_vec(),
    }
}

/// Scenario: The same short source arrives in every possible nonempty chunk partition.
/// Guarantees: Group bodies, source ranges, and completion evidence are independent of read boundaries.
#[test]
fn all_small_chunk_partitions() {
    for encoding in [
        Encoding::Utf8,
        Encoding::Ascii,
        Encoding::Raw,
        Encoding::Utf16Le,
        Encoding::Utf16Be,
    ] {
        for mode in [GroupingMode::Start, GroupingMode::End] {
            let mut c = config(mode);
            c.line.encoding = encoding;
            let source = encoded("S\nx\nE\n", encoding);
            let pattern = BoundaryPattern::compile(
                if mode == GroupingMode::Start {
                    "^S$"
                } else {
                    "^E$"
                },
                if encoding == Encoding::Raw {
                    PatternMode::Raw
                } else {
                    PatternMode::Text
                },
            )
            .unwrap();
            let mut baseline = vec![];
            let mut f = MultilineFramer::new(c, pattern.clone(), RecordStart::NewStream).unwrap();
            let mut m = pattern.matcher();
            feed(&mut f, &mut m, &source, &mut baseline).unwrap();
            complete(&mut f, &mut m, PartialCompletion::Idle, &mut baseline).unwrap();
            assert_eq!(baseline.len(), 1);
            for mask in 0..(1usize << (source.len() - 1)) {
                let mut f =
                    MultilineFramer::new(c, pattern.clone(), RecordStart::NewStream).unwrap();
                let mut m = pattern.matcher();
                let mut out = vec![];
                let mut start = 0;
                for end in 1..=source.len() {
                    if end == source.len() || mask & (1 << (end - 1)) != 0 {
                        feed(&mut f, &mut m, &source[start..end], &mut out).unwrap();
                        start = end;
                    }
                }
                complete(&mut f, &mut m, PartialCompletion::Idle, &mut out).unwrap();
                assert_eq!(out, baseline, "{encoding:?} {mode:?} partition {mask}");
            }
        }
    }
}

/// Scenario: A later malformed UTF-16 unit changes an unsplit group's representation.
/// Guarantees: Text pattern matching still works and exact original body bytes preserve internal LFs and omit the BOM.
#[test]
fn malformed_shadow_and_bom() {
    for encoding in [Encoding::Utf16Le, Encoding::Utf16Be] {
        let mut c = config(GroupingMode::End);
        c.line.encoding = encoding;
        let mut source = encoded("\u{feff}S\n", encoding);
        source.extend(encoded("\u{fffd}", encoding));
        // Replace the valid unit with an unpaired low surrogate.
        let n = source.len();
        source[n - 2..].copy_from_slice(&if encoding == Encoding::Utf16Le {
            0xdc00u16.to_le_bytes()
        } else {
            0xdc00u16.to_be_bytes()
        });
        source.extend(encoded("\nE\n", encoding));
        let (mut f, mut m) = make(c, "^E$", RecordStart::NewStream);
        let mut out = vec![];
        for b in &source {
            feed(&mut f, &mut m, &[*b], &mut out).unwrap();
        }
        assert_eq!(out.len(), 1);
        assert_eq!(bytes(&out[0]), &source[2..source.len() - 2]);
        assert!(matches!(out[0].body, LineBody::Bytes(_)));
        assert_eq!(out[0].malformed_units, 1);
        assert_eq!(
            out[0].body_range,
            SourceRange {
                start: 2,
                end: source.len() as u64 - 2
            }
        );
    }
}

/// Scenario: Decoded UTF-16 text overflows a smaller record bound while its physical lines fit.
/// Guarantees: Split positions use source-unit offsets rather than decoded UTF-8 byte counts.
#[test]
fn replacement_mode_utf16_split_ranges() {
    let mut c = config(GroupingMode::End);
    c.line.encoding = Encoding::Utf16Le;
    c.line.on_decode_error = OnDecodeError::Replace;
    c.line.max_record_bytes = 4;
    let source = encoded("ab\ncd\n", Encoding::Utf16Le);
    let (mut f, mut m) = make(c, "END", RecordStart::NewStream);
    let mut out = vec![];
    feed(&mut f, &mut m, &source, &mut out).unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(bytes(&out[0]), b"ab\nc");
    assert_eq!(out[0].frame_range, SourceRange { start: 0, end: 8 });
    assert_eq!(out[0].continuation.unwrap().record_end_offset, 12);
    assert_eq!(bytes(&out[1]), b"d");
    assert_eq!(out[1].body_range, SourceRange { start: 8, end: 10 });
    assert_eq!(out[1].frame_range.end, 12);
}

/// Scenario: Restart occurs after each nonfinal fragment of known-end and scan-to-LF sequences.
/// Guarantees: Recovery reproduces remaining bodies, ranges, indices, and continuation coordinates.
#[test]
fn every_fragment_restart() {
    for (max_line, source) in [(64, &b"a\n123456789\n"[..]), (4, &b"a\n123456789\n"[..])] {
        let mut c = config(GroupingMode::End);
        c.line.max_record_bytes = 4;
        c.line.max_line_bytes = max_line;
        let (mut f, mut m) = make(c, "END", RecordStart::NewStream);
        let mut expected = vec![];
        feed(&mut f, &mut m, source, &mut expected).unwrap();
        for (index, frame) in expected.iter().enumerate() {
            let Some(continuation) = frame.continuation else {
                continue;
            };
            let offset = frame.frame_range.end;
            let (mut f, mut m) = make(
                c,
                "END",
                RecordStart::Continuation {
                    offset,
                    continuation,
                },
            );
            let mut out = vec![];
            feed(&mut f, &mut m, &source[offset as usize..], &mut out).unwrap();
            assert_eq!(out.len(), expected.len() - index - 1);
            for (actual, wanted) in out.iter().zip(&expected[index + 1..]) {
                assert_eq!(actual.body, wanted.body);
                assert_eq!(actual.body_range, wanted.body_range);
                assert_eq!(actual.frame_range, wanted.frame_range);
                assert_eq!(actual.fragment, wanted.fragment);
                assert_eq!(actual.continuation, wanted.continuation);
            }
        }
    }
}

/// Scenario: An oversized line's discarded tail is malformed under decode-fail.
/// Guarantees: Earlier grouped content emits first, but no prefix of the failing line escapes.
#[test]
fn truncate_failure_order() {
    let mut c = config(GroupingMode::End);
    c.line.max_line_bytes = 4;
    c.line.oversize = OversizeBehavior::Truncate;
    c.line.on_decode_error = OnDecodeError::Fail;
    let (mut f, mut m) = make(c, "END", RecordStart::NewStream);
    let mut out = vec![];
    let error = feed(&mut f, &mut m, b"a\n12345\xff\n", &mut out).unwrap_err();
    assert!(matches!(
        error.error,
        MultilineError::Decode(DecodeError::FatalMalformed { .. })
    ));
    assert_eq!(out.len(), 1);
    assert_eq!(bytes(&out[0]), b"a");
    assert_eq!(out[0].ending, RecordEnding::OversizeLineBoundary);
    assert!(f.terminal_error().is_some());
    assert_eq!(
        f.next(f.next_expected_input_offset(), b"", &mut m)
            .unwrap_err()
            .consumed,
        0
    );
}

/// Scenario: A malformed unit occurs only in a truncated multiline tail.
/// Guarantees: The clean prefix remains text, discarded bytes count, and progress ends at the trigger-line LF.
#[test]
fn truncate_discard_evidence() {
    let mut c = config(GroupingMode::End);
    c.line.max_record_bytes = 4;
    c.line.oversize = OversizeBehavior::Truncate;
    let (mut f, mut m) = make(c, "END", RecordStart::NewStream);
    let mut out = vec![];
    feed(&mut f, &mut m, b"ab\nc\xffd\n", &mut out).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].body, LineBody::Text("ab\nc".into()));
    assert!(out[0].truncated);
    assert_eq!(out[0].discarded_source_bytes, 2);
    assert_eq!(out[0].malformed_units, 1);
    assert_eq!(out[0].frame_range.end, 7);
    assert_eq!(out[0].body_range.end, 4);
}

/// Scenario: A line-count bound completes start-mode grouping before an unmatched line.
/// Guarantees: Completion resets seeking and unmatched input is emitted independently.
#[test]
fn line_count_resets_seeking() {
    let mut c = config(GroupingMode::Start);
    c.max_lines = 2;
    let (mut f, mut m) = make(c, "^S", RecordStart::NewStream);
    let mut out = vec![];
    feed(&mut f, &mut m, b"S\nx\ny\n", &mut out).unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(bytes(&out[0]), b"S\nx");
    assert_eq!(out[0].ending, RecordEnding::LineLimit);
    assert_eq!(out[1].ending, RecordEnding::PatternNotMatched);
}

/// Scenario: A grouped body exactly fills the record limit before later malformed input.
/// Guarantees: The clean byte boundary emits before decoding later input and does not create fragments.
#[test]
fn exact_bound_before_later_failure() {
    let mut c = config(GroupingMode::End);
    c.line.max_record_bytes = 4;
    c.line.on_decode_error = OnDecodeError::Fail;
    let (mut f, mut m) = make(c, "END", RecordStart::NewStream);
    let mut out = vec![];
    assert!(feed(&mut f, &mut m, b"abcd\n\xff", &mut out).is_err());
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].ending, RecordEnding::ByteLimit);
    assert_eq!(out[0].frame_range.end, 5);
    assert!(out[0].fragment.is_none());
}

/// Scenario: Idle completion ends an oversized partial line, then new bytes arrive.
/// Guarantees: The new line starts at the completed source boundary without stale replay offsets.
#[test]
fn completion_resets_stream_offsets() {
    let mut c = config(GroupingMode::End);
    c.line.max_line_bytes = 4;
    let (mut f, mut m) = make(c, "^E$", RecordStart::NewStream);
    let mut out = vec![];
    feed(&mut f, &mut m, b"123456", &mut out).unwrap();
    complete(&mut f, &mut m, PartialCompletion::Idle, &mut out).unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(out[1].ending, RecordEnding::Idle);
    assert_eq!(f.pending_source_start(), None);
    feed(&mut f, &mut m, b"E\n", &mut out).unwrap();
    assert_eq!(out[2].frame_range, SourceRange { start: 6, end: 8 });
}

/// Scenario: A known-end continuation reaches live EOF with no new bytes.
/// Guarantees: Neither idle nor permanent completion invents output or shortens the stored end.
#[test]
fn empty_recovery_stays_pending() {
    let c = config(GroupingMode::End);
    let start = RecordStart::Continuation {
        offset: 4,
        continuation: RecordContinuation {
            record_start_offset: 0,
            record_end_offset: 20,
            next_fragment_index: 1,
        },
    };
    let (mut f, mut m) = make(c, "END", start);
    let mut out = vec![];
    for reason in [PartialCompletion::Idle, PartialCompletion::PermanentEof] {
        complete(&mut f, &mut m, reason, &mut out).unwrap();
        assert!(out.is_empty());
        assert_eq!(f.next_expected_input_offset(), 4);
    }
}

/// Scenario: Caller supplies another pattern cache, an incorrect offset, or changes completion authority.
/// Guarantees: Contract errors consume nothing and leave the original operation usable.
#[test]
fn recoverable_caller_errors() {
    let (mut f, mut m) = make(config(GroupingMode::End), "END", RecordStart::NewStream);
    let mut other = BoundaryPattern::compile("OTHER", PatternMode::Text)
        .unwrap()
        .matcher();
    assert!(matches!(
        f.next(0, b"a", &mut other).unwrap_err().error,
        MultilineError::WrongMatcher
    ));
    assert!(matches!(
        f.next(1, b"a", &mut m).unwrap_err().error,
        MultilineError::Decode(DecodeError::OffsetDiscontinuity { .. })
    ));
    let mut out = vec![];
    feed(&mut f, &mut m, b"a", &mut out).unwrap();
    assert!(
        !f.complete_partial(PartialCompletion::Idle, &mut m)
            .unwrap()
            .complete
    );
    assert!(matches!(
        f.complete_partial(PartialCompletion::PermanentEof, &mut m)
            .unwrap_err()
            .error,
        MultilineError::CompletionInProgress
    ));
    assert!(matches!(
        f.next(f.next_expected_input_offset(), b"x", &mut m)
            .unwrap_err()
            .error,
        MultilineError::CompletionInProgress
    ));
    complete(&mut f, &mut m, PartialCompletion::Idle, &mut out).unwrap();
    assert_eq!(bytes(&out[0]), b"a");
}

// Exercise both fresh-input partitioning and reconstruction from every output
// boundary. Known-end recovery intentionally cannot reproduce completion reasons.
fn assert_partitions_and_restarts(c: MultilineConfig, source: &[u8], expected: &[RecordFrame]) {
    for cut in 0..=source.len() {
        let (mut f, mut m) = make(c, "^S", RecordStart::NewStream);
        let mut out = vec![];
        feed(&mut f, &mut m, &source[..cut], &mut out).unwrap();
        feed(&mut f, &mut m, &source[cut..], &mut out).unwrap();
        complete(&mut f, &mut m, PartialCompletion::Idle, &mut out).unwrap();
        assert_eq!(out, expected, "partition {cut}, {c:?}");
    }
    for (index, frame) in expected.iter().enumerate() {
        let offset = frame.frame_range.end;
        let start = match frame.continuation {
            Some(continuation) => RecordStart::Continuation {
                offset,
                continuation,
            },
            None => RecordStart::ResumeAt(offset),
        };
        let (mut f, mut m) = make(c, "^S", start);
        let mut out = vec![];
        feed(&mut f, &mut m, &source[offset as usize..], &mut out).unwrap();
        complete(&mut f, &mut m, PartialCompletion::Idle, &mut out).unwrap();
        assert_eq!(out.len(), expected.len() - index - 1);
        for (actual, wanted) in out.iter_mut().zip(&expected[index + 1..]) {
            if actual.ending == RecordEnding::Continuation {
                assert_eq!(wanted.ending, RecordEnding::ByteLimit);
                actual.ending = wanted.ending;
            }
            assert_eq!(actual, wanted, "restart at {offset}, {c:?}");
        }
    }
}

/// Scenario: A bounded start line fits a new record but would overflow the previous one.
/// Guarantees: Split/truncate preserve the new header and its continuation; chunking and clean restart agree.
#[test]
fn start_match_precedes_record_overflow() {
    for encoding in [
        Encoding::Raw,
        Encoding::Ascii,
        Encoding::Utf8,
        Encoding::Utf16Le,
        Encoding::Utf16Be,
    ] {
        for policy in [
            OnDecodeError::PreserveRaw,
            OnDecodeError::Replace,
            OnDecodeError::Fail,
        ] {
            for oversize in [OversizeBehavior::Split, OversizeBehavior::Truncate] {
                let mut c = config(GroupingMode::Start);
                c.line.encoding = encoding;
                c.line.on_decode_error = policy;
                c.line.oversize = oversize;
                c.line.max_record_bytes = if policy == OnDecodeError::PreserveRaw
                    && matches!(encoding, Encoding::Utf16Le | Encoding::Utf16Be)
                {
                    9
                } else {
                    5
                };
                let source = encoded("Sabc\nS\nx\n", encoding);
                let boundary = encoded("Sabc\n", encoding).len() as u64;
                let (mut f, mut m) = make(c, "^S", RecordStart::NewStream);
                let mut out = vec![];
                feed(&mut f, &mut m, &source, &mut out).unwrap();
                complete(&mut f, &mut m, PartialCompletion::Idle, &mut out).unwrap();
                assert_eq!(out.len(), 2);
                assert_eq!(bytes(&out[0]), b"Sabc");
                assert_eq!(out[0].ending, RecordEnding::StartPattern);
                assert_eq!(
                    out[0].frame_range,
                    SourceRange {
                        start: 0,
                        end: boundary
                    }
                );
                assert_eq!(bytes(&out[1]), b"S\nx");
                assert_eq!(
                    out[1].frame_range,
                    SourceRange {
                        start: boundary,
                        end: source.len() as u64
                    }
                );
                assert!(out.iter().all(|frame| !frame.truncated
                    && frame.fragment.is_none()
                    && frame.continuation.is_none()));
                assert_partitions_and_restarts(c, &source, &out);
            }
        }
    }
}

/// Scenario: A matching physical line fits the line limit but exceeds the record limit on its own.
/// Guarantees: The old record ends cleanly; the new header owns its split/truncate range and restarts reproduce the suffix.
#[test]
fn oversized_start_record_has_its_own_boundary() {
    for encoding in [
        Encoding::Raw,
        Encoding::Utf8,
        Encoding::Utf16Le,
        Encoding::Utf16Be,
    ] {
        for policy in [OnDecodeError::PreserveRaw, OnDecodeError::Replace] {
            for oversize in [OversizeBehavior::Split, OversizeBehavior::Truncate] {
                let mut c = config(GroupingMode::Start);
                c.line.encoding = encoding;
                c.line.on_decode_error = policy;
                c.line.oversize = oversize;
                c.line.max_record_bytes = if policy == OnDecodeError::PreserveRaw
                    && matches!(encoding, Encoding::Utf16Le | Encoding::Utf16Be)
                {
                    9
                } else {
                    5
                };
                let source = encoded("Sabc\nS123456789\nS\nx\n", encoding);
                let start = encoded("Sabc\n", encoding).len() as u64;
                let end = encoded("Sabc\nS123456789\n", encoding).len() as u64;
                let (mut f, mut m) = make(c, "^S", RecordStart::NewStream);
                let mut out = vec![];
                feed(&mut f, &mut m, &source, &mut out).unwrap();
                complete(&mut f, &mut m, PartialCompletion::Idle, &mut out).unwrap();
                assert_eq!(bytes(&out[0]), b"Sabc");
                assert_eq!(out[0].ending, RecordEnding::StartPattern);
                assert_eq!(out[0].frame_range.end, start);
                assert!(out[0].fragment.is_none());
                let sequence = &out[1..out.len() - 1];
                assert_eq!(sequence[0].frame_range.start, start);
                assert_eq!(sequence.last().unwrap().frame_range.end, end);
                if oversize == OversizeBehavior::Split {
                    let mut body = vec![];
                    for (index, frame) in sequence.iter().enumerate() {
                        body.extend_from_slice(bytes(frame));
                        assert_eq!(
                            frame.fragment,
                            Some(RecordFragment {
                                record_start_offset: start,
                                index: index as u32,
                                is_last: index + 1 == sequence.len(),
                            })
                        );
                        if let Some(continuation) = frame.continuation {
                            assert_eq!(continuation.record_start_offset, start);
                            assert_eq!(continuation.record_end_offset, end);
                            assert_eq!(continuation.next_fragment_index, index as u32 + 1);
                        }
                    }
                    let wanted = if policy == OnDecodeError::PreserveRaw {
                        encoded("S123456789", encoding)
                    } else {
                        b"S123456789".to_vec()
                    };
                    assert_eq!(body, wanted);
                } else {
                    assert_eq!(sequence.len(), 1);
                    assert!(sequence[0].truncated);
                    assert_eq!(
                        bytes(&sequence[0]),
                        if c.line.max_record_bytes == 9 {
                            &b"S123"[..]
                        } else {
                            &b"S1234"[..]
                        }
                    );
                }
                let last = out.last().unwrap();
                assert_eq!(bytes(last), b"S\nx");
                assert_eq!(last.frame_range.start, end);
                assert!(last.fragment.is_none() && !last.truncated);
                assert_partitions_and_restarts(c, &source, &out);
            }
        }
    }
}

/// Scenario: Idle or permanent EOF authorizes a matching partial start line that would overflow the old group.
/// Guarantees: The old record keeps StartPattern while the new partial record keeps its completion authority.
#[test]
fn partial_start_preserves_completion_authority() {
    for oversize in [OversizeBehavior::Split, OversizeBehavior::Truncate] {
        for reason in [PartialCompletion::Idle, PartialCompletion::PermanentEof] {
            let mut c = config(GroupingMode::Start);
            c.line.max_record_bytes = 5;
            c.line.oversize = oversize;
            let (mut f, mut m) = make(c, "^S", RecordStart::NewStream);
            let mut out = vec![];
            feed(&mut f, &mut m, b"Sabc\nS", &mut out).unwrap();
            assert!(out.is_empty());
            complete(&mut f, &mut m, reason, &mut out).unwrap();
            assert_eq!(out.len(), 2);
            assert_eq!(bytes(&out[0]), b"Sabc");
            assert_eq!(out[0].ending, RecordEnding::StartPattern);
            assert_eq!(out[0].frame_range, SourceRange { start: 0, end: 5 });
            assert_eq!(bytes(&out[1]), b"S");
            assert_eq!(out[1].frame_range, SourceRange { start: 5, end: 6 });
            assert_eq!(
                out[1].ending,
                if reason == PartialCompletion::Idle {
                    RecordEnding::Idle
                } else {
                    RecordEnding::PermanentEof
                }
            );
            assert!(
                out.iter()
                    .all(|frame| !frame.truncated && frame.fragment.is_none())
            );
        }
    }
}

/// Scenario: A line begins like a start header but exceeds the physical-line bound.
/// Guarantees: Physical-line isolation still wins over start matching and the previous record is preserved.
#[test]
fn oversized_physical_start_is_not_matched() {
    for oversize in [OversizeBehavior::Split, OversizeBehavior::Truncate] {
        let mut c = config(GroupingMode::Start);
        c.line.max_line_bytes = 4;
        c.line.oversize = oversize;
        let (mut f, mut m) = make(c, "^S", RecordStart::NewStream);
        let mut out = vec![];
        feed(&mut f, &mut m, b"Sabc\nS123456\nnoise\n", &mut out).unwrap();
        assert_eq!(bytes(&out[0]), b"Sabc");
        assert_eq!(out[0].ending, RecordEnding::OversizeLineBoundary);
        assert_eq!(out[0].frame_range, SourceRange { start: 0, end: 5 });
        assert_eq!(out[1].frame_range.start, 5);
        assert!(
            out.iter()
                .all(|frame| frame.ending != RecordEnding::StartPattern)
        );
    }
}

/// Scenario: Permanent EOF makes a grouped incomplete UTF-8 unit eligible under each decode policy.
/// Guarantees: Preserve/replace retain the terminal range; fail suppresses the incomplete record after earlier output.
#[test]
fn permanent_eof_decode_policies() {
    for policy in [
        OnDecodeError::PreserveRaw,
        OnDecodeError::Replace,
        OnDecodeError::Fail,
    ] {
        let mut c = config(GroupingMode::End);
        c.line.on_decode_error = policy;
        let (mut f, mut m) = make(c, "^E$", RecordStart::NewStream);
        let mut out = vec![];
        feed(&mut f, &mut m, b"E\na\n\xe2", &mut out).unwrap();
        assert_eq!(out.len(), 1);
        let result = complete(&mut f, &mut m, PartialCompletion::PermanentEof, &mut out);
        if policy == OnDecodeError::Fail {
            assert!(result.is_err());
            assert_eq!(out.len(), 1);
        } else {
            result.unwrap();
            assert_eq!(out.len(), 2);
            let wanted = if policy == OnDecodeError::PreserveRaw {
                LineBody::Bytes(b"a\n\xe2".to_vec())
            } else {
                LineBody::Text("a\n\u{fffd}".into())
            };
            assert_eq!(out[1].body, wanted);
            assert_eq!(out[1].frame_range, SourceRange { start: 2, end: 5 });
            assert_eq!(out[1].ending, RecordEnding::PermanentEof);
            assert_eq!(out[1].malformed_units, 1);
        }
    }
}

/// Scenario: A conflicting BOM begins a stream whose lines fit the record limit.
/// Guarantees: Direct append preserves the decoder's malformed-unit grouping and replacement text.
#[test]
fn conflicting_bom_direct_append() {
    let mut c = config(GroupingMode::End);
    c.line.on_decode_error = OnDecodeError::Replace;
    let (mut f, mut m) = make(c, "^E$", RecordStart::NewStream);
    let mut out = vec![];
    feed(&mut f, &mut m, b"\xff\xfe\nx\nE\n", &mut out).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].body, LineBody::Text("\u{fffd}\nx\nE".into()));
    assert_eq!(out[0].malformed_units, 1);
}

/// Scenario: A first line with a matching or conflicting BOM exceeds the record or physical-line bound.
/// Guarantees: Replay strips matching BOMs, preserves conflicting-BOM grouping, and retains exact source ownership.
#[test]
fn bom_overflow_replay() {
    for encoding in [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be] {
        for conflicting in [false, true] {
            for oversize in [OversizeBehavior::Split, OversizeBehavior::Truncate] {
                for line_limit in [4, 64] {
                    let mut c = config(GroupingMode::End);
                    c.line.encoding = encoding;
                    c.line.on_decode_error = OnDecodeError::Replace;
                    c.line.max_line_bytes = line_limit;
                    c.line.max_record_bytes = 4;
                    c.line.oversize = oversize;
                    let bom: &[u8] = match (encoding, conflicting) {
                        (Encoding::Utf8, false) => b"\xef\xbb\xbf",
                        (Encoding::Utf8, true)
                        | (Encoding::Utf16Le, false)
                        | (Encoding::Utf16Be, true) => b"\xff\xfe",
                        _ => b"\xfe\xff",
                    };
                    let mut source = bom.to_vec();
                    source.extend(encoded("abcdef\n", encoding));
                    let wanted = if conflicting {
                        "\u{fffd}abcdef"
                    } else {
                        "abcdef"
                    };
                    let mut baseline = None;
                    for cut in 0..=source.len() {
                        let (mut f, mut m) = make(c, "END", RecordStart::NewStream);
                        let mut out = vec![];
                        feed(&mut f, &mut m, &source[..cut], &mut out).unwrap();
                        feed(&mut f, &mut m, &source[cut..], &mut out).unwrap();
                        assert_eq!(f.pending_source_start(), None);
                        assert_eq!(
                            out.iter().map(|frame| frame.malformed_units).sum::<u64>(),
                            u64::from(conflicting)
                        );
                        assert_eq!(
                            out[0].body_range.start,
                            if conflicting { 0 } else { bom.len() as u64 }
                        );
                        let mut offset = 0;
                        let mut body = vec![];
                        for frame in &out {
                            assert_eq!(frame.frame_range.start, offset);
                            offset = frame.frame_range.end;
                            body.extend_from_slice(bytes(frame));
                        }
                        assert_eq!(offset, source.len() as u64);
                        if oversize == OversizeBehavior::Split {
                            assert_eq!(body, wanted.as_bytes());
                            assert!(out.len() > 1);
                            assert_eq!(
                                out[0].continuation.unwrap().record_end_offset,
                                if line_limit == 4 {
                                    0
                                } else {
                                    source.len() as u64
                                }
                            );
                        } else {
                            assert_eq!(out.len(), 1);
                            assert!(out[0].truncated);
                            assert_eq!(
                                body,
                                if conflicting {
                                    "\u{fffd}a".as_bytes()
                                } else {
                                    b"abcd"
                                }
                            );
                        }
                        if let Some(expected) = &baseline {
                            assert_eq!(
                                &out, expected,
                                "{encoding:?}, conflicting={conflicting}, cut={cut}"
                            );
                        } else {
                            baseline = Some(out);
                        }
                    }
                }
            }
        }
    }
}

/// Scenario: An unmatched complete line in seeking state exceeds the record bound but fits the physical-line bound.
/// Guarantees: Fallback evidence appears once per line, byte-limit endings remain intact, and recovery does not recount it.
#[test]
fn unmatched_overflow_reports_fallback_once() {
    for encoding in [Encoding::Raw, Encoding::Utf8, Encoding::Utf16Le] {
        for oversize in [OversizeBehavior::Split, OversizeBehavior::Truncate] {
            let mut c = config(GroupingMode::Start);
            c.line.encoding = encoding;
            c.line.max_record_bytes = 4;
            c.line.oversize = oversize;
            let source = encoded("abcdefghi\n", encoding);
            let (mut f, mut m) = make(c, "^S", RecordStart::NewStream);
            let mut out = vec![];
            feed(&mut f, &mut m, &source, &mut out).unwrap();
            assert!(out[0].pattern_not_matched);
            assert_eq!(
                out.iter().filter(|frame| frame.pattern_not_matched).count(),
                1
            );
            assert!(
                out.iter()
                    .all(|frame| frame.ending == RecordEnding::ByteLimit)
            );
            assert_partitions_and_restarts(c, &source, &out);
        }
    }
}

/// Scenario: Matching, appended, partial, and physically oversized lines are processed in start mode.
/// Guarantees: Only complete unmatched seeking-state lines produce fallback evidence, independent of completion reasons.
#[test]
fn fallback_evidence_excludes_nonfallback_lines() {
    let mut c = config(GroupingMode::Start);
    c.line.max_record_bytes = 4;
    for (source, count) in [
        (&b"x\n"[..], 1),
        (&b"Sabcdef\n"[..], 0),
        (&b"S\nabcdef\n"[..], 0),
        (&b"abcdef"[..], 0),
    ] {
        let (mut f, mut m) = make(c, "^S", RecordStart::NewStream);
        let mut out = vec![];
        feed(&mut f, &mut m, source, &mut out).unwrap();
        complete(&mut f, &mut m, PartialCompletion::Idle, &mut out).unwrap();
        assert_eq!(
            out.iter().filter(|frame| frame.pattern_not_matched).count(),
            count
        );
    }
    c.line.max_line_bytes = 4;
    let (mut f, mut m) = make(c, "^S", RecordStart::NewStream);
    let mut out = vec![];
    feed(&mut f, &mut m, b"abcdef\n", &mut out).unwrap();
    assert!(out.iter().all(|frame| !frame.pattern_not_matched));
}

/// Scenario: Scan-to-LF recovery reaches temporary EOF before any new bytes, then completes an unterminated suffix.
/// Guarantees: Empty completion preserves recovery; authorized completion emits one final fragment and resets framing.
#[test]
fn scan_to_lf_recovery_completion() {
    for reason in [PartialCompletion::Idle, PartialCompletion::PermanentEof] {
        for policy in [
            OnDecodeError::PreserveRaw,
            OnDecodeError::Replace,
            OnDecodeError::Fail,
        ] {
            for suffix in [&b"xy"[..], &b"x\xe2"[..]] {
                let mut c = config(GroupingMode::Start);
                c.line.max_line_bytes = 4;
                c.line.on_decode_error = policy;
                let continuation = RecordContinuation {
                    record_start_offset: 0,
                    record_end_offset: 0,
                    next_fragment_index: 1,
                };
                let (mut f, mut m) = make(
                    c,
                    "^S",
                    RecordStart::Continuation {
                        offset: 4,
                        continuation,
                    },
                );
                let mut out = vec![];
                feed(&mut f, &mut m, b"", &mut out).unwrap();
                complete(&mut f, &mut m, reason, &mut out).unwrap();
                assert!(out.is_empty());
                assert!(f.recovering);
                assert_eq!(f.sequence, Some(continuation));
                assert_eq!(f.next_expected_input_offset(), 4);
                feed(&mut f, &mut m, suffix, &mut out).unwrap();
                assert!(out.is_empty());
                let result = complete(&mut f, &mut m, reason, &mut out);
                if suffix.ends_with(b"\xe2") && policy == OnDecodeError::Fail {
                    assert!(matches!(
                        result.unwrap_err().error,
                        MultilineError::Decode(DecodeError::FatalMalformed { .. })
                    ));
                    assert!(out.is_empty());
                    assert!(f.terminal_error().is_some());
                    continue;
                }
                result.unwrap();
                assert_eq!(out.len(), 1);
                let frame = &out[0];
                let end = 4 + suffix.len() as u64;
                assert_eq!(frame.frame_range, SourceRange { start: 4, end });
                assert_eq!(frame.body_range, SourceRange { start: 4, end });
                assert_eq!(
                    frame.fragment,
                    Some(RecordFragment {
                        record_start_offset: 0,
                        index: 1,
                        is_last: true
                    })
                );
                assert_eq!(frame.continuation, None);
                assert!(!frame.pattern_not_matched);
                assert_eq!(
                    frame.ending,
                    if reason == PartialCompletion::Idle {
                        RecordEnding::Idle
                    } else {
                        RecordEnding::PermanentEof
                    }
                );
                let wanted = if suffix.ends_with(b"\xe2") && policy == OnDecodeError::Replace {
                    "x\u{fffd}".as_bytes()
                } else {
                    suffix
                };
                assert_eq!(bytes(frame), wanted);
                assert_eq!(frame.malformed_units, u64::from(suffix.ends_with(b"\xe2")));
                assert_eq!(f.pending_source_start(), None);
                // A new unmatched line must use ordinary seeking semantics.
                feed(&mut f, &mut m, b"z\n", &mut out).unwrap();
                assert_eq!(out.len(), 2);
                assert_eq!(
                    out[1].frame_range,
                    SourceRange {
                        start: end,
                        end: end + 2
                    }
                );
                assert_eq!(out[1].ending, RecordEnding::PatternNotMatched);
                assert!(out[1].pattern_not_matched);
                assert!(out[1].fragment.is_none());
            }
        }
    }
}

/// Scenario: Split recovery starts at the maximum fragment index.
/// Guarantees: A final maximum-index fragment is allowed, but no nonfinal fragment escapes on overflow.
#[test]
fn fragment_index_overflow() {
    let mut c = config(GroupingMode::End);
    c.line.max_record_bytes = 4;
    for source in [&b"abc\n"[..], &b"abcde\n"[..]] {
        let start = RecordStart::Continuation {
            offset: 1,
            continuation: RecordContinuation {
                record_start_offset: 0,
                record_end_offset: 0,
                next_fragment_index: u32::MAX,
            },
        };
        let (mut f, mut m) = make(c, "END", start);
        let mut out = vec![];
        let result = feed(&mut f, &mut m, source, &mut out);
        if source.len() == 4 {
            result.unwrap();
            assert_eq!(out[0].fragment.unwrap().index, u32::MAX);
            assert!(out[0].fragment.unwrap().is_last);
        } else {
            assert!(matches!(
                result.unwrap_err().error,
                MultilineError::FragmentIndexOverflow
            ));
            assert!(out.is_empty());
        }
    }
}

/// Scenario: UTF-16 and malformed UTF-8 overflow records at different chunk boundaries and restart points.
/// Guarantees: Partitions and recovery never cut encoded units or alter output representations.
#[test]
fn split_partitions_and_encoded_restart() {
    for encoding in [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be] {
        for policy in [OnDecodeError::PreserveRaw, OnDecodeError::Replace] {
            let mut c = config(GroupingMode::End);
            c.line.encoding = encoding;
            c.line.on_decode_error = policy;
            c.line.max_record_bytes = 5;
            let mut source = encoded("ab\ncdef\n", encoding);
            if encoding == Encoding::Utf8 {
                source[4] = 0xff;
            }
            let (mut f, mut m) = make(c, "END", RecordStart::NewStream);
            let mut baseline = vec![];
            feed(&mut f, &mut m, &source, &mut baseline).unwrap();
            complete(&mut f, &mut m, PartialCompletion::Idle, &mut baseline).unwrap();
            for cut in 0..=source.len() {
                let (mut f, mut m) = make(c, "END", RecordStart::NewStream);
                let mut out = vec![];
                feed(&mut f, &mut m, &source[..cut], &mut out).unwrap();
                feed(&mut f, &mut m, &source[cut..], &mut out).unwrap();
                complete(&mut f, &mut m, PartialCompletion::Idle, &mut out).unwrap();
                assert_eq!(out, baseline, "{encoding:?} {policy:?} cut {cut}");
            }
            for (index, frame) in baseline.iter().enumerate() {
                let Some(continuation) = frame.continuation else {
                    continue;
                };
                let offset = frame.frame_range.end;
                let (mut f, mut m) = make(
                    c,
                    "END",
                    RecordStart::Continuation {
                        offset,
                        continuation,
                    },
                );
                let mut out = vec![];
                feed(&mut f, &mut m, &source[offset as usize..], &mut out).unwrap();
                complete(&mut f, &mut m, PartialCompletion::Idle, &mut out).unwrap();
                for (actual, expected) in out.iter().zip(&baseline[index + 1..]) {
                    assert_eq!(actual.body, expected.body);
                    assert_eq!(actual.body_range, expected.body_range);
                    assert_eq!(actual.frame_range, expected.frame_range);
                    assert_eq!(actual.fragment, expected.fragment);
                    assert_eq!(actual.malformed_units, expected.malformed_units);
                }
                assert_eq!(out.len(), baseline.len() - index - 1);
            }
        }
    }
}

/// Scenario: Invalid bounds, a wrong pattern representation, or malformed resume coordinates are supplied.
/// Guarantees: Construction rejects them before retaining any source bytes.
#[test]
fn construction_validation() {
    let c = config(GroupingMode::Start);
    let pattern = BoundaryPattern::compile("^", PatternMode::Text).unwrap();
    for invalid in [
        MultilineConfig { max_lines: 0, ..c },
        MultilineConfig {
            line: LineConfig {
                max_record_bytes: 1,
                ..c.line
            },
            ..c
        },
        MultilineConfig {
            line: LineConfig {
                max_line_bytes: usize::MAX,
                ..c.line
            },
            ..c
        },
    ] {
        assert!(MultilineFramer::new(invalid, pattern.clone(), RecordStart::NewStream).is_err());
    }
    assert!(
        MultilineFramer::new(
            c,
            BoundaryPattern::compile("^", PatternMode::Raw).unwrap(),
            RecordStart::NewStream
        )
        .is_err()
    );
    for (offset, start, end, index) in [(0, 0, 0, 1), (3, 4, 0, 1), (3, 0, 3, 1), (3, 0, 4, 0)] {
        assert!(
            MultilineFramer::new(
                c,
                pattern.clone(),
                RecordStart::Continuation {
                    offset,
                    continuation: RecordContinuation {
                        record_start_offset: start,
                        record_end_offset: end,
                        next_fragment_index: index
                    }
                }
            )
            .is_err()
        );
    }
}

/// Scenario: Raw input uses all combinations of tiny physical-line and record limits.
/// Guarantees: Output ranges cover the source contiguously and every body is the exact bounded source slice.
#[test]
fn tiny_raw_bounds_cover_source() {
    let source = b"\nA\nBBBBBB\nCC\nD";
    for line_limit in 1..=4 {
        for record_limit in 1..=4 {
            for mode in [GroupingMode::Start, GroupingMode::End] {
                for pattern in ["^", "^Z$"] {
                    let mut c = config(mode);
                    c.line.encoding = Encoding::Raw;
                    c.line.max_line_bytes = line_limit;
                    c.line.max_record_bytes = record_limit;
                    c.max_lines = 2;
                    let (mut f, mut m) = make(c, pattern, RecordStart::NewStream);
                    let mut out = vec![];
                    for b in source {
                        feed(&mut f, &mut m, &[*b], &mut out).unwrap();
                    }
                    complete(&mut f, &mut m, PartialCompletion::Idle, &mut out).unwrap();
                    let mut offset = 0;
                    for frame in &out {
                        assert_eq!(frame.frame_range.start, offset);
                        assert!(frame.frame_range.end > offset);
                        assert!(bytes(frame).len() <= record_limit);
                        assert_eq!(
                            bytes(frame),
                            &source[frame.body_range.start as usize..frame.body_range.end as usize]
                        );
                        if frame.continuation.is_some() {
                            assert_eq!(frame.body_range.end, frame.frame_range.end);
                        }
                        offset = frame.frame_range.end;
                    }
                    assert_eq!(offset, source.len() as u64);
                    assert_eq!(f.pending_source_start(), None);
                }
            }
        }
    }
}

/// Scenario: A text pattern matches a malformed preserve-raw physical line.
/// Guarantees: The pattern sees a replacement scalar while the record retains exact invalid bytes.
#[test]
fn preserve_raw_pattern_matches_replacement_shadow() {
    let (mut f, mut m) = make(config(GroupingMode::End), "^a.b$", RecordStart::NewStream);
    let mut out = vec![];
    feed(&mut f, &mut m, b"prefix\na\xffb\n", &mut out).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].ending, RecordEnding::EndPattern);
    assert_eq!(out[0].body, LineBody::Bytes(b"prefix\na\xffb".to_vec()));
    assert_eq!(out[0].malformed_units, 1);
}

/// Scenario: A known-end split completed by idle or permanent EOF is recovered after its first fragment.
/// Guarantees: Body and coordinates are reproduced without inventing the unpersisted completion reason.
#[test]
fn recovered_completion_evidence() {
    let mut c = config(GroupingMode::End);
    c.line.max_record_bytes = 4;
    let source = b"ab\ncde";
    for reason in [PartialCompletion::Idle, PartialCompletion::PermanentEof] {
        let (mut f, mut m) = make(c, "END", RecordStart::NewStream);
        let mut original = vec![];
        feed(&mut f, &mut m, source, &mut original).unwrap();
        complete(&mut f, &mut m, reason, &mut original).unwrap();
        assert_eq!(original.len(), 2);
        assert_eq!(
            original[1].ending,
            if reason == PartialCompletion::Idle {
                RecordEnding::Idle
            } else {
                RecordEnding::PermanentEof
            }
        );
        let continuation = original[0].continuation.unwrap();
        let offset = original[0].frame_range.end;
        let (mut f, mut m) = make(
            c,
            "END",
            RecordStart::Continuation {
                offset,
                continuation,
            },
        );
        let mut recovered = vec![];
        feed(&mut f, &mut m, &source[offset as usize..], &mut recovered).unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].body, original[1].body);
        assert_eq!(recovered[0].frame_range, original[1].frame_range);
        assert_eq!(recovered[0].body_range, original[1].body_range);
        assert_eq!(recovered[0].fragment, original[1].fragment);
        assert_eq!(recovered[0].ending, RecordEnding::Continuation);
    }
}

/// Scenario: An oversized physical line resumes from an acknowledged fragment and reaches LF.
/// Guarantees: Recovery preserves the oversized-line ending rather than replacing it with a generic reason.
#[test]
fn recovered_oversized_line_reason() {
    let mut c = config(GroupingMode::End);
    c.line.max_line_bytes = 4;
    let source = b"abcdef\n";
    let (mut f, mut m) = make(c, "END", RecordStart::NewStream);
    let mut original = vec![];
    feed(&mut f, &mut m, source, &mut original).unwrap();
    let offset = original[0].frame_range.end;
    let (mut f, mut m) = make(
        c,
        "END",
        RecordStart::Continuation {
            offset,
            continuation: original[0].continuation.unwrap(),
        },
    );
    let mut recovered = vec![];
    feed(&mut f, &mut m, &source[offset as usize..], &mut recovered).unwrap();
    assert_eq!(recovered, original[1..]);
    assert_eq!(recovered[0].ending, RecordEnding::OversizeLine);
}

fn feed_scheduler(
    framer: &mut MultilineFramer,
    matcher: &mut BoundaryMatcher,
    input: &[u8],
    output: &mut Vec<RecordFrame>,
) -> Result<(), MultilineFailure> {
    let mut pos = 0;
    for _ in 0..100_000 {
        let step = framer.scheduler_step(&input[pos..], matcher)?;
        pos += step.consumed;
        if let Some(frame) = step.frame {
            if framer.next_expected_input_offset() > frame.frame_range.end {
                assert_eq!(framer.pending_source_start(), Some(frame.frame_range.end));
            }
            output.push(frame);
        }
        if !step.advanced {
            assert_eq!(pos, input.len());
            return Ok(());
        }
    }
    panic!("scheduler step loop did not stop");
}

/// Scenario: UTF-8 multiline input mixes BOM, empty, CRLF, NUL, stack traces, non-ASCII, malformed,
/// over-512-byte, oversized, and unterminated lines across chunk sizes, modes, policies, and limits.
/// Guarantees: `scheduler_step` produces frames, offsets, and pending state byte-for-byte identical to `next`.
#[test]
fn short_ascii_scheduler_step_matches_scalar_frames() {
    let mut data = Vec::new();
    data.extend_from_slice(b"\xef\xbb\xbfnoise before start\n");
    data.extend_from_slice(b"START first line\n  at stack_a\r\n  at stack_b\n");
    data.extend_from_slice(b"START single\r\n");
    data.extend_from_slice(b"START \0nul\n\nEND\n");
    data.extend_from_slice(b"START utf8-\xc3\xa9\n  ascii-cont\n");
    data.extend_from_slice(b"START bad-\xff\n  after-bad\n");
    data.extend_from_slice(b"START clean-after-bad\n");
    data.extend_from_slice(b"START ok\n  bad-cont-\xff\n");
    for len in [32, 33, 34, 64, 65, 511, 512, 513] {
        data.extend_from_slice(b"START ");
        data.extend(std::iter::repeat_n(b'x', len - 7));
        data.push(b'\n');
    }
    data.extend_from_slice(b"START last\n  END\npartial tail");

    for mode in [GroupingMode::Start, GroupingMode::End] {
        let pattern = if mode == GroupingMode::Start {
            "^START"
        } else {
            "END$"
        };
        for policy in [OnDecodeError::PreserveRaw, OnDecodeError::Replace] {
            for oversize in [OversizeBehavior::Split, OversizeBehavior::Truncate] {
                for (max_line_bytes, max_record_bytes, max_lines) in [
                    (64, 128, 10),
                    (64, 32, 10),
                    (1024, 1024, 1),
                    (1024, 2048, 3),
                ] {
                    let cfg = MultilineConfig {
                        line: LineConfig {
                            encoding: Encoding::Utf8,
                            on_decode_error: policy,
                            max_line_bytes,
                            max_record_bytes,
                            oversize,
                        },
                        max_lines,
                        mode,
                    };
                    let (mut scalar, mut scalar_m) = make(cfg, pattern, RecordStart::NewStream);
                    let mut expected = vec![];
                    feed(&mut scalar, &mut scalar_m, &data, &mut expected).unwrap();
                    complete(
                        &mut scalar,
                        &mut scalar_m,
                        PartialCompletion::PermanentEof,
                        &mut expected,
                    )
                    .unwrap();

                    for chunk in [1, 7, 127, 512, data.len()] {
                        let (mut fast, mut fast_m) = make(cfg, pattern, RecordStart::NewStream);
                        let mut actual = vec![];
                        for slice in data.chunks(chunk) {
                            feed_scheduler(&mut fast, &mut fast_m, slice, &mut actual).unwrap();
                        }
                        complete(
                            &mut fast,
                            &mut fast_m,
                            PartialCompletion::PermanentEof,
                            &mut actual,
                        )
                        .unwrap();
                        assert_eq!(actual, expected, "{cfg:?}, chunk {chunk}");
                        assert_eq!(fast.next_expected_input_offset(), data.len() as u64);
                        assert_eq!(fast.pending_source_start(), None);
                    }
                }
            }
        }
    }
}

/// Scenario: Complete ASCII lines hit the 512-byte lookahead and `max_line_bytes` boundaries in Start and End modes.
/// Guarantees: Eligible lines consume the whole line in one step; exceeding either bound or non-ASCII uses scalar steps.
#[test]
fn short_ascii_step_bounds_and_single_step_progress() {
    for (len, max_line_bytes, eligible) in [
        (511, 1024, true),
        (512, 1024, true),
        (513, 1024, false),
        (33, 32, true),
        (34, 32, false),
    ] {
        for mode in [GroupingMode::Start, GroupingMode::End] {
            let mut cfg = config(mode);
            cfg.line.max_line_bytes = max_line_bytes;
            cfg.line.max_record_bytes = 2048;
            let pattern = if mode == GroupingMode::Start {
                "^S"
            } else {
                "E$"
            };
            let (mut f, mut m) = make(cfg, pattern, RecordStart::ResumeAt(17));
            let mut data = vec![b'S'];
            data.extend(std::iter::repeat_n(b'x', len - 3));
            data.extend_from_slice(b"E\nSnextE\n");
            let step = f.scheduler_step(&data, &mut m).unwrap();
            assert_eq!(
                step.consumed,
                if eligible { len } else { 1 },
                "{mode:?} len={len} limit={max_line_bytes}"
            );
            assert_eq!(step.frame.is_some(), eligible && mode == GroupingMode::End);
        }
    }

    // Start mode emits the previous record and stages the next short header in a single step.
    let mut cfg = config(GroupingMode::Start);
    cfg.line.max_line_bytes = 512;
    cfg.line.max_record_bytes = 1024;
    let (mut f, mut m) = make(cfg, "^START", RecordStart::ResumeAt(0));
    let input = b"START one\nSTART two\n  cont\nSTART three\n";
    let s1 = f.scheduler_step(input, &mut m).unwrap();
    assert_eq!(s1.consumed, 10);
    assert!(s1.frame.is_none());
    let s2 = f.scheduler_step(&input[10..], &mut m).unwrap();
    assert_eq!(s2.consumed, 10);
    assert_eq!(bytes(&s2.frame.unwrap()), b"START one");
    let s3 = f.scheduler_step(&input[20..], &mut m).unwrap();
    assert_eq!(s3.consumed, 7);
    assert!(s3.frame.is_none());
    let s4 = f.scheduler_step(&input[27..], &mut m).unwrap();
    assert_eq!(s4.consumed, 12);
    assert_eq!(bytes(&s4.frame.unwrap()), b"START two\n  cont");
    assert_eq!(f.pending_source_start(), Some(27));
}

/// Scenario: Eligible ASCII lines precede malformed UTF-8 under `Fail`, wrong matcher, or non-UTF8 encoding.
/// Guarantees: Fast path preserves scalar failure semantics, nonterminal contract errors, and non-UTF8 fallback.
#[test]
fn short_ascii_errors_and_non_utf8_fallback() {
    let mut cfg = config(GroupingMode::End);
    cfg.line.on_decode_error = OnDecodeError::Fail;
    let (mut fast, mut fast_m) = make(cfg, "END$", RecordStart::ResumeAt(10));
    let (mut scalar, mut scalar_m) = make(cfg, "END$", RecordStart::ResumeAt(10));
    let input = b"ok END\n\xffbad\n";

    let first = fast.scheduler_step(input, &mut fast_m).unwrap();
    assert_eq!(first.consumed, 7);
    let mut expected = vec![];
    feed(&mut scalar, &mut scalar_m, &input[..7], &mut expected).unwrap();
    assert_eq!(expected, [first.frame.unwrap()]);

    // Wrong matcher must not consume input or latch a terminal error.
    let other_pattern = BoundaryPattern::compile("^OTHER", PatternMode::Text).unwrap();
    let mut wrong_m = other_pattern.matcher();
    let wrong = fast
        .scheduler_step(b"next END\n", &mut wrong_m)
        .unwrap_err();
    assert_eq!(wrong.consumed, 0);
    assert!(matches!(wrong.error, MultilineError::WrongMatcher));
    assert!(fast.terminal_error().is_none());

    // Malformed byte under Fail matches scalar failure and latches.
    let remaining = &input[7..];
    let scalar_err = scalar
        .next(
            scalar.next_expected_input_offset(),
            remaining,
            &mut scalar_m,
        )
        .unwrap_err();
    let fast_err = fast.scheduler_step(remaining, &mut fast_m).unwrap_err();
    assert_eq!(fast_err.consumed, scalar_err.consumed);
    assert!(matches!(
        fast_err.error,
        MultilineError::Decode(DecodeError::FatalMalformed {
            range: SourceRange { start: 17, end: 18 },
            ..
        })
    ));
    let repeated = fast
        .scheduler_step(&remaining[fast_err.consumed..], &mut fast_m)
        .unwrap_err();
    assert_eq!(repeated.consumed, 0);

    // Non-UTF8 encoding falls back to scalar stepping (1 byte per call for ASCII/Raw).
    for encoding in [Encoding::Ascii, Encoding::Raw] {
        let mut c = config(GroupingMode::End);
        c.line.encoding = encoding;
        let (mut f, mut m) = make(c, "END$", RecordStart::ResumeAt(0));
        let step = f.scheduler_step(b"hello END\n", &mut m).unwrap();
        assert_eq!(step.consumed, 1);
        assert!(step.frame.is_none());
    }
}
