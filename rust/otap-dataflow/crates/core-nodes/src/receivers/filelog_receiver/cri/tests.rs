// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::receivers::filelog_receiver::decoder::OnDecodeError;

fn line_cfg(
    max_line_bytes: usize,
    max_record_bytes: usize,
    oversize: OversizeBehavior,
) -> LineConfig {
    LineConfig {
        encoding: Encoding::Utf8,
        on_decode_error: OnDecodeError::PreserveRaw,
        max_line_bytes,
        max_record_bytes,
        oversize,
    }
}

fn verify_emitted(framer: &CriFramer, frame: &RecordFrame, data: &[u8], peak: usize) {
    assert!(
        framer.retained_capacity() <= peak,
        "retained {} > peak {}",
        framer.retained_capacity(),
        peak
    );
    let f_end = frame.frame_range.end as usize;
    let (w_end, w_data) = framer
        .emitted_window(frame.frame_range.end)
        .expect("emitted window");
    assert_eq!(w_end, frame.frame_range.end);
    let w_len = f_end.min(64);
    assert_eq!(&w_data[..w_len], &data[f_end - w_len..f_end]);
}

fn feed_all_with(
    framer: &mut CriFramer,
    data: &[u8],
    chunk_size: usize,
    peak: usize,
    mut matcher: Option<&mut BoundaryMatcher>,
) -> Vec<RecordFrame> {
    let mut frames = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let end = (pos + chunk_size).min(data.len());
        let mut slice = &data[pos..end];
        loop {
            let step = framer
                .next(
                    framer.next_expected_input_offset(),
                    slice,
                    matcher.as_deref_mut(),
                )
                .unwrap();
            assert!(framer.retained_capacity() <= peak);
            slice = &slice[step.consumed..];
            if let Some(frame) = step.frame {
                verify_emitted(framer, &frame, data, peak);
                frames.push(frame);
            }
            if !step.advanced && slice.is_empty() {
                break;
            }
        }
        pos = end;
    }
    loop {
        let step = framer
            .next(
                framer.next_expected_input_offset(),
                &[],
                matcher.as_deref_mut(),
            )
            .unwrap();
        assert!(framer.retained_capacity() <= peak);
        if let Some(frame) = step.frame {
            verify_emitted(framer, &frame, data, peak);
            frames.push(frame);
        }
        if !step.advanced {
            break;
        }
    }
    frames
}

fn feed_all(
    framer: &mut CriFramer,
    data: &[u8],
    chunk_size: usize,
    peak: usize,
) -> Vec<RecordFrame> {
    feed_all_with(framer, data, chunk_size, peak, None)
}

fn finish_partial_with(
    framer: &mut CriFramer,
    reason: PartialCompletion,
    data: &[u8],
    peak: usize,
    mut matcher: Option<&mut BoundaryMatcher>,
) -> Vec<RecordFrame> {
    let mut frames = Vec::new();
    loop {
        let step = framer
            .complete_partial(reason, matcher.as_deref_mut())
            .unwrap();
        assert!(framer.retained_capacity() <= peak);
        if let Some(frame) = step.frame {
            verify_emitted(framer, &frame, data, peak);
            frames.push(frame);
        }
        if step.complete {
            break;
        }
    }
    frames
}

fn finish_partial(
    framer: &mut CriFramer,
    reason: PartialCompletion,
    data: &[u8],
    peak: usize,
) -> Vec<RecordFrame> {
    finish_partial_with(framer, reason, data, peak, None)
}

fn run_ml(
    line: LineConfig,
    mode: GroupingMode,
    max_lines: u32,
    expr: &str,
    input: &[u8],
    chunk_size: usize,
    reason: PartialCompletion,
) -> Vec<RecordFrame> {
    let pat = BoundaryPattern::compile(expr, PatternMode::Text).unwrap();
    let cfg = CriConfig {
        line,
        multiline: Some(CriMultilineConfig { max_lines, mode }),
    };
    let peak = cfg.payload_peak_bytes().unwrap();
    let mut matcher = pat.matcher();
    let mut framer = CriFramer::new(cfg, Some(pat), RecordStart::NewStream, &[]).unwrap();
    let mut frames = feed_all_with(&mut framer, input, chunk_size, peak, Some(&mut matcher));
    frames.extend(finish_partial_with(
        &mut framer,
        reason,
        input,
        peak,
        Some(&mut matcher),
    ));
    frames
}

fn text_body(frame: &RecordFrame) -> &str {
    match &frame.body {
        LineBody::Text(s) => s.as_str(),
        LineBody::Bytes(_) => panic!("expected text body"),
    }
}

/// Scenario: valid and malformed CRI header prefixes are parsed.
/// Guarantees: RFC3339 timestamps with stdout/stderr, P/F tag extensions, and CRLF empty tags parse cleanly while invalid shapes and out-of-range fields return None.
#[test]
fn header_parser_variants() {
    let valid = [
        (
            &b"2026-01-02T03:04:05.123456789Z stdout F hello world"[..],
            CriStream::Stdout,
            false,
            38,
            40,
            true,
        ),
        (
            b"2026-01-02T03:04:05+02:00 stderr P:tag1 part",
            CriStream::Stderr,
            true,
            33,
            40,
            true,
        ),
        (
            b"2026-01-02T03:04:05Z stdout F ",
            CriStream::Stdout,
            false,
            28,
            30,
            true,
        ),
        (
            b"2026-01-02T03:04:05Z stdout F",
            CriStream::Stdout,
            false,
            28,
            29,
            false,
        ),
        (
            b"2026-01-02T03:04:05Z stdout F\r",
            CriStream::Stdout,
            false,
            28,
            30,
            false,
        ),
        (
            b"2026-01-02t03:04:05-05:30 stderr F:ext1\r",
            CriStream::Stderr,
            false,
            33,
            40,
            false,
        ),
        (
            b"2026-12-31t23:59:60z stdout F ok",
            CriStream::Stdout,
            false,
            28,
            30,
            true,
        ),
    ];
    for (input, stream, is_partial, flag_offset, payload_offset, has_space_after_tag) in valid {
        assert_eq!(
            parse_cri_header(input),
            Some(ParsedCriHeader {
                stream,
                is_partial,
                flag_offset,
                payload_offset,
                has_space_after_tag,
            }),
            "{input:?}"
        );
    }

    let too_long_ts = format!("2026-01-02T03:04:05.{}Z stdout F hi", "0".repeat(50));
    for bad in [
        &b"plain log line without header"[..],
        b"not-a-timestamp stdout F hello",
        b"2026-01-02T03:04:05Z stdlog F hello",
        b"2026-01-02T03:04:05Z stdout X hello",
        b"2026-01-02T03:04:05Z stdout P: hello",
        b"2026-01-02T03:04:05Z stdout P:\x01 hello",
        b"2026-01-02 03:04:05Z stdout F hello",
        b"2026-01-02T03:04:05.Z stdout F hello",
        b"9999-99-99T99:99:99+99:99 stdout F hello",
        b"2026-00-02T03:04:05Z stdout F hello",
        b"2026-13-02T03:04:05Z stdout F hello",
        b"2026-01-00T03:04:05Z stdout F hello",
        b"2026-01-32T03:04:05Z stdout F hello",
        b"2026-01-02T24:04:05Z stdout F hello",
        b"2026-01-02T03:60:05Z stdout F hello",
        b"2026-01-02T03:04:61Z stdout F hello",
        b"2026-01-02T03:04:05+24:00 stdout F hello",
        b"2026-01-02T03:04:05-05:60 stdout F hello",
        too_long_ts.as_bytes(),
    ] {
        assert_eq!(parse_cri_header(bad), None, "{bad:?}");
    }
}

/// Scenario: containerd splits a >32 KiB log line across two 16 KiB P chunks and one terminating F chunk.
/// Guarantees: all chunks reassemble into one CriComplete record with the first header flipped to F and contiguous source range across arbitrary read chunk sizes.
#[test]
fn reassembles_over_16kib_p_p_f_into_one_record() {
    let (p1, p2, f3) = (
        "A".repeat(16 * 1024),
        "B".repeat(16 * 1024),
        "C".repeat(512),
    );
    let input = format!(
        "2026-01-02T03:04:05.100000000Z stdout P {p1}\n\
         2026-01-02T03:04:05.100000001Z stdout P {p2}\n\
         2026-01-02T03:04:05.100000002Z stdout F {f3}\n"
    );
    let cfg = CriConfig {
        line: line_cfg(32 * 1024, 128 * 1024, OversizeBehavior::Split),
        multiline: None,
    };
    let peak = cfg.payload_peak_bytes().unwrap();
    for chunk_size in [17, 4096, input.len()] {
        let mut framer = CriFramer::new(cfg, None, RecordStart::NewStream, &[]).unwrap();
        let frames = feed_all(&mut framer, input.as_bytes(), chunk_size, peak);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].ending, RecordEnding::CriComplete);
        assert_eq!(
            text_body(&frames[0]),
            format!("2026-01-02T03:04:05.100000000Z stdout F {p1}{p2}{f3}")
        );
        assert_eq!(
            frames[0].frame_range,
            SourceRange {
                start: 0,
                end: input.len() as u64,
            }
        );
        assert!(framer.pending_source_start().is_none());
    }
}

/// Scenario: runaway P chunks exceed max_record_bytes under Split and Truncate policies.
/// Guarantees: Split emits bounded lossless chunks at line boundaries while Truncate caps body bytes, records discarded bytes, and flips P to F.
#[test]
fn runaway_p_chunks_enforce_max_record_bytes() {
    let chunk = "x".repeat(40);
    let line1 = format!("2026-01-02T03:04:05Z stdout P {chunk}\n");
    let line2 = format!("2026-01-02T03:04:06Z stdout P {chunk}\n");
    let input = format!("{line1}{line2}2026-01-02T03:04:07Z stdout F tail\n");

    let split_cfg = CriConfig {
        line: line_cfg(100, 100, OversizeBehavior::Split),
        multiline: None,
    };
    let mut sf = CriFramer::new(split_cfg, None, RecordStart::NewStream, &[]).unwrap();
    let sframes = feed_all(
        &mut sf,
        input.as_bytes(),
        input.len(),
        split_cfg.payload_peak_bytes().unwrap(),
    );
    assert_eq!(sframes.len(), 2);
    assert_eq!(
        text_body(&sframes[0]),
        format!("2026-01-02T03:04:05Z stdout P {chunk}")
    );
    assert_eq!(sframes[0].ending, RecordEnding::ByteLimit);
    assert_eq!(
        text_body(&sframes[1]),
        format!("2026-01-02T03:04:06Z stdout F {chunk}tail")
    );
    assert_eq!(sframes[0].frame_range.end, line1.len() as u64);
    assert_eq!(sframes[1].frame_range.end, input.len() as u64);

    let trunc_cfg = CriConfig {
        line: line_cfg(100, 100, OversizeBehavior::Truncate),
        multiline: None,
    };
    let mut tf = CriFramer::new(trunc_cfg, None, RecordStart::NewStream, &[]).unwrap();
    let tframes = feed_all(
        &mut tf,
        input.as_bytes(),
        input.len(),
        trunc_cfg.payload_peak_bytes().unwrap(),
    );
    assert_eq!(tframes.len(), 1);
    assert!(tframes[0].truncated);
    assert_eq!(text_body(&tframes[0]).len(), 100);
    assert!(text_body(&tframes[0]).starts_with("2026-01-02T03:04:05Z stdout F "));
    assert_eq!(tframes[0].discarded_source_bytes, 14);
    assert_eq!(tframes[0].frame_range.end, input.len() as u64);
}

/// Scenario: an oversized physical line arrives under Split while a CRI P chunk is buffered, and restart resumes from fragment 0's continuation.
/// Guarantees: buffered P flushes with OversizeLineBoundary, fragments carry exact ByteLimit/OversizeLine metadata, Continuation recovery matches, and unterminated fragments honor Idle/PermanentEof.
#[test]
fn oversized_physical_line_fragments_and_continuation_resume() {
    let input = format!(
        "2026-01-02T03:04:06Z stdout P partial\n2026-01-02T03:04:07Z stdout F {}\n",
        "z".repeat(70)
    );
    let cfg = CriConfig {
        line: line_cfg(60, 200, OversizeBehavior::Split),
        multiline: None,
    };
    let peak = cfg.payload_peak_bytes().unwrap();
    let mut framer = CriFramer::new(cfg, None, RecordStart::NewStream, &[]).unwrap();
    let frames = feed_all(&mut framer, input.as_bytes(), 19, peak);
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0].ending, RecordEnding::OversizeLineBoundary);
    assert_eq!(frames[1].ending, RecordEnding::ByteLimit);
    let cont = frames[1].continuation.expect("continuation");
    assert_eq!(cont.record_end_offset, 0);
    assert_eq!(frames[2].ending, RecordEnding::OversizeLine);
    assert!(frames[2].fragment.expect("final fragment").is_last);

    let resume_at = frames[1].frame_range.end as usize;
    let init_win = &input.as_bytes()[resume_at.saturating_sub(64)..resume_at];
    let mut resumed = CriFramer::new(
        cfg,
        None,
        RecordStart::Continuation {
            offset: resume_at as u64,
            continuation: cont,
        },
        init_win,
    )
    .unwrap();
    let mut rest = &input.as_bytes()[resume_at..];
    let mut out = Vec::new();
    while !rest.is_empty() {
        let step = resumed
            .next(resumed.next_expected_input_offset(), rest, None)
            .unwrap();
        rest = &rest[step.consumed..];
        if let Some(f) = step.frame {
            out.push(f);
        }
        if !step.advanced && rest.is_empty() {
            break;
        }
    }
    assert_eq!(out, vec![frames.into_iter().nth(2).unwrap()]);

    assert!(matches!(
        CriFramer::new(
            cfg,
            None,
            RecordStart::Continuation {
                offset: resume_at as u64,
                continuation: RecordContinuation {
                    record_end_offset: resume_at as u64 + 10,
                    ..cont
                },
            },
            init_win,
        ),
        Err(CriError::InvalidConfig)
    ));

    let unterm = format!("2026-01-02T03:04:07Z stdout F {}", "q".repeat(50));
    let ucfg = CriConfig {
        line: line_cfg(50, 200, OversizeBehavior::Split),
        multiline: None,
    };
    let upeak = ucfg.payload_peak_bytes().unwrap();
    for (reason, expected) in [
        (PartialCompletion::Idle, RecordEnding::Idle),
        (PartialCompletion::PermanentEof, RecordEnding::PermanentEof),
    ] {
        let mut f = CriFramer::new(ucfg, None, RecordStart::NewStream, &[]).unwrap();
        let mut fs = feed_all(&mut f, unterm.as_bytes(), 13, upeak);
        fs.extend(finish_partial(&mut f, reason, unterm.as_bytes(), upeak));
        assert_eq!(fs.len(), 2);
        assert_eq!(fs[1].ending, expected);
    }
}

/// Scenario: malformed UTF-8 passes through CRI under PreserveRaw, Replace, and Fail decode policies.
/// Guarantees: PreserveRaw promotes Text to Bytes without splitting valid multi-byte UTF-8 under Truncate, Replace emits U+FFFD, and Fail latches a sticky terminal error.
#[test]
fn decode_error_policies_and_utf8_safe_bytes_truncation() {
    let raw_input =
        b"2026-01-02T03:04:05Z stdout P head-\n2026-01-02T03:04:06Z stdout F tail\xffend\n";
    let cfg = CriConfig {
        line: line_cfg(128, 256, OversizeBehavior::Split),
        multiline: None,
    };
    let mut f = CriFramer::new(cfg, None, RecordStart::NewStream, &[]).unwrap();
    let fs = feed_all(&mut f, raw_input, 11, cfg.payload_peak_bytes().unwrap());
    assert_eq!(fs.len(), 1);
    assert_eq!(fs[0].malformed_units, 1);
    assert_eq!(
        fs[0].body,
        LineBody::Bytes(b"2026-01-02T03:04:05Z stdout F head-tail\xffend".to_vec())
    );

    // Both lines are 36B decoded (fitting LineFramer); 2B remain in record_accum so byte 2
    // splits valid UTF-8 "\xc3\xa9" inside PayloadBuf::Bytes and must back up to keep only "\xfe".
    let trunc_in =
        b"2026-01-02T03:04:05Z stdout P aab\xff\n2026-01-02T03:04:06Z stdout F \xfe\xc3\xa9Z\n";
    let tcfg = CriConfig {
        line: line_cfg(64, 36, OversizeBehavior::Truncate),
        multiline: None,
    };
    let mut tf = CriFramer::new(tcfg, None, RecordStart::NewStream, &[]).unwrap();
    let tfs = feed_all(&mut tf, trunc_in, 17, tcfg.payload_peak_bytes().unwrap());
    assert_eq!(tfs.len(), 1);
    assert!(tfs[0].truncated);
    assert_eq!(tfs[0].discarded_source_bytes, 3);
    assert_eq!(
        tfs[0].body,
        LineBody::Bytes(b"2026-01-02T03:04:05Z stdout F aab\xff\xfe".to_vec())
    );

    // UTF-8 char-boundary backup on PayloadBuf::Text.
    let text_trunc_in =
        "2026-01-02T03:04:05Z stdout P a\n2026-01-02T03:04:06Z stdout F \u{00E9}Z\n";
    let ttcfg = CriConfig {
        line: line_cfg(64, 32, OversizeBehavior::Truncate),
        multiline: None,
    };
    let mut ttf = CriFramer::new(ttcfg, None, RecordStart::NewStream, &[]).unwrap();
    let ttfs = feed_all(
        &mut ttf,
        text_trunc_in.as_bytes(),
        16,
        ttcfg.payload_peak_bytes().unwrap(),
    );
    assert_eq!(text_body(&ttfs[0]), "2026-01-02T03:04:05Z stdout F a");
    assert_eq!(ttfs[0].discarded_source_bytes, 3);

    let rep_cfg = CriConfig {
        line: LineConfig {
            on_decode_error: OnDecodeError::Replace,
            ..line_cfg(128, 256, OversizeBehavior::Split)
        },
        multiline: None,
    };
    let mut rf = CriFramer::new(rep_cfg, None, RecordStart::NewStream, &[]).unwrap();
    let rfs = feed_all(
        &mut rf,
        raw_input,
        16,
        rep_cfg.payload_peak_bytes().unwrap(),
    );
    assert_eq!(
        text_body(&rfs[0]),
        "2026-01-02T03:04:05Z stdout F head-tail\u{FFFD}end"
    );

    let fail_cfg = CriConfig {
        line: LineConfig {
            on_decode_error: OnDecodeError::Fail,
            ..line_cfg(128, 256, OversizeBehavior::Split)
        },
        multiline: None,
    };
    let mut ff = CriFramer::new(fail_cfg, None, RecordStart::NewStream, &[]).unwrap();
    let mut bad = &b"2026-01-02T03:04:05Z stdout F bad\xff\n"[..];
    let err = loop {
        match ff.next(ff.next_expected_input_offset(), bad, None) {
            Ok(step) => bad = &bad[step.consumed..],
            Err(e) => break e,
        }
    };
    assert!(matches!(err.error, CriError::Line(_)));
    assert!(ff.terminal_error().is_some());
    assert!(ff.next(ff.next_expected_input_offset(), b"", None).is_err());

    let mut ff_eof = CriFramer::new(fail_cfg, None, RecordStart::NewStream, &[]).unwrap();
    let mut tail = &b"2026-01-02T03:04:05Z stdout F \xe2\x82"[..];
    while !tail.is_empty() {
        let step = ff_eof
            .next(ff_eof.next_expected_input_offset(), tail, None)
            .unwrap();
        tail = &tail[step.consumed..];
    }
    assert!(
        ff_eof
            .complete_partial(PartialCompletion::Idle, None)
            .is_err()
    );
    assert!(ff_eof.terminal_error().is_some());
}

/// Scenario: non-CRI lines, stream switches, missing post-tag spaces, chunk limits, and physical-line truncation occur during P sequences.
/// Guarantees: boundaries flush with CriBoundary, missing spaces are inserted, chunk limits avoid false truncated flags when lossless, and line-truncated P retains through terminating F.
#[test]
fn cri_edge_transitions_and_line_truncation() {
    let cfg = CriConfig {
        line: line_cfg(128, 256, OversizeBehavior::Split),
        multiline: None,
    };
    let peak = cfg.payload_peak_bytes().unwrap();

    for (input, expected) in [
        (
            "plain\n2026-01-02T03:04:05Z stdout P orphan\nplain2\n",
            vec![
                ("plain", RecordEnding::CriComplete),
                (
                    "2026-01-02T03:04:05Z stdout P orphan",
                    RecordEnding::CriBoundary,
                ),
                ("plain2", RecordEnding::CriComplete),
            ],
        ),
        (
            "2026-01-02T03:04:05Z stdout P half\n2026-01-02T03:04:06Z stderr F err\n",
            vec![
                (
                    "2026-01-02T03:04:05Z stdout P half",
                    RecordEnding::CriBoundary,
                ),
                (
                    "2026-01-02T03:04:06Z stderr F err",
                    RecordEnding::CriComplete,
                ),
            ],
        ),
        (
            "2026-01-02T03:04:05Z stdout P\n2026-01-02T03:04:06Z stdout F hello\n",
            vec![(
                "2026-01-02T03:04:05Z stdout F hello",
                RecordEnding::CriComplete,
            )],
        ),
    ] {
        let mut f = CriFramer::new(cfg, None, RecordStart::NewStream, &[]).unwrap();
        let fs = feed_all(&mut f, input.as_bytes(), 15, peak);
        let got: Vec<_> = fs.iter().map(|r| (text_body(r), r.ending)).collect();
        assert_eq!(got, expected);
    }

    let no_space = "2026-01-02T03:04:05Z stdout P\n2026-01-02T03:04:06Z stdout F hello\n";
    let nst_cfg = CriConfig {
        line: line_cfg(64, 32, OversizeBehavior::Truncate),
        multiline: None,
    };
    let mut f = CriFramer::new(nst_cfg, None, RecordStart::NewStream, &[]).unwrap();
    let fs = feed_all(
        &mut f,
        no_space.as_bytes(),
        64,
        nst_cfg.payload_peak_bytes().unwrap(),
    );
    assert_eq!(text_body(&fs[0]), "2026-01-02T03:04:05Z stdout F he");
    assert_eq!(fs[0].discarded_source_bytes, 3);

    let mut many_p = "2026-01-02T03:04:05Z stdout P \n".repeat(1024);
    many_p.push_str("2026-01-02T03:04:06Z stdout F ok\n");
    for (oversize, expected_len, expect_truncated) in [
        (OversizeBehavior::Split, 2, false),
        (OversizeBehavior::Truncate, 1, false),
    ] {
        let ccfg = CriConfig {
            line: line_cfg(128, 128, oversize),
            multiline: None,
        };
        let mut cf = CriFramer::new(ccfg, None, RecordStart::NewStream, &[]).unwrap();
        let cfs = feed_all(
            &mut cf,
            many_p.as_bytes(),
            4096,
            ccfg.payload_peak_bytes().unwrap(),
        );
        assert_eq!(cfs.len(), expected_len);
        assert_eq!(cfs[0].ending, RecordEnding::ByteLimit);
        assert_eq!(cfs[0].truncated, expect_truncated);
    }

    let lt_cfg = CriConfig {
        line: line_cfg(40, 200, OversizeBehavior::Truncate),
        multiline: None,
    };
    let lt_peak = lt_cfg.payload_peak_bytes().unwrap();
    for (input, expected_body, expected_discarded) in [
        (
            format!(
                "2026-01-02T03:04:05Z stdout P {}\n2026-01-02T03:04:06Z stdout F tail\n",
                "x".repeat(40)
            ),
            "2026-01-02T03:04:05Z stdout F xxxxxxxxxx",
            34,
        ),
        (
            format!(
                "2026-01-02T03:04:05Z stdout P ab\n2026-01-02T03:04:06Z stdout P {}\n2026-01-02T03:04:07Z stdout F end\n",
                "y".repeat(30)
            ),
            "2026-01-02T03:04:05Z stdout F abyyyyyyyyyy",
            23,
        ),
    ] {
        let mut lf = CriFramer::new(lt_cfg, None, RecordStart::NewStream, &[]).unwrap();
        let lfs = feed_all(&mut lf, input.as_bytes(), 32, lt_peak);
        assert_eq!(lfs.len(), 1);
        assert!(lfs[0].truncated);
        assert_eq!(text_body(&lfs[0]), expected_body);
        assert_eq!(lfs[0].discarded_source_bytes, expected_discarded);
    }
}

/// Scenario: invalid configs, recoverable contract errors, idle flush of incomplete P, and PermanentEof on unterminated F occur.
/// Guarantees: invalid configs/windows fail cleanly, contract errors do not poison the framer, incomplete P keeps its P flag, and P + unterminated F flips to F.
#[test]
fn contract_errors_and_partial_completion() {
    for enc in [Encoding::Raw, Encoding::Utf16Le, Encoding::Utf16Be] {
        let bad = CriConfig {
            line: LineConfig {
                encoding: enc,
                ..line_cfg(64, 128, OversizeBehavior::Split)
            },
            multiline: None,
        };
        assert!(matches!(bad.validate(), Err(CriError::InvalidConfig)));
    }
    let overflow = CriConfig {
        line: line_cfg(64, usize::MAX / 2, OversizeBehavior::Split),
        multiline: None,
    };
    assert!(matches!(
        overflow.payload_peak_bytes(),
        Err(CriError::InvalidConfig)
    ));

    let cfg = CriConfig {
        line: line_cfg(128, 256, OversizeBehavior::Split),
        multiline: None,
    };
    let peak = cfg.payload_peak_bytes().unwrap();
    assert!(CriFramer::new(cfg, None, RecordStart::ResumeAt(10), b"short").is_err());

    let mut f = CriFramer::new(cfg, None, RecordStart::NewStream, &[]).unwrap();
    let disc = f.next(5, b"", None).unwrap_err();
    assert_eq!(disc.consumed, 0);
    assert!(f.terminal_error().is_none());
    let empty = f
        .complete_partial(PartialCompletion::PermanentEof, None)
        .unwrap();
    assert!(empty.frame.is_none() && empty.complete);

    let unterm = "2026-01-02T03:04:05Z stdout P incomplete-no-lf";
    assert!(feed_all(&mut f, unterm.as_bytes(), 64, peak).is_empty());
    assert_eq!(f.pending_source_start(), Some(0));
    let step1 = f.complete_partial(PartialCompletion::Idle, None).unwrap();
    assert!(!step1.complete);
    assert!(matches!(
        f.next(f.next_expected_input_offset(), b"", None)
            .unwrap_err()
            .error,
        CriError::CompletionInProgress
    ));
    assert!(matches!(
        f.complete_partial(PartialCompletion::PermanentEof, None)
            .unwrap_err()
            .error,
        CriError::CompletionInProgress
    ));
    assert!(f.terminal_error().is_none());
    let flushed = finish_partial(&mut f, PartialCompletion::Idle, unterm.as_bytes(), peak);
    assert_eq!(flushed.len(), 1);
    assert_eq!(text_body(&flushed[0]), unterm);
    assert_eq!(flushed[0].ending, RecordEnding::Idle);

    let p_plus_f = "2026-01-02T03:04:05Z stdout P hi-\n2026-01-02T03:04:06Z stdout F there";
    let mut pf = CriFramer::new(cfg, None, RecordStart::NewStream, &[]).unwrap();
    assert!(feed_all(&mut pf, p_plus_f.as_bytes(), 128, peak).is_empty());
    let done = finish_partial(
        &mut pf,
        PartialCompletion::PermanentEof,
        p_plus_f.as_bytes(),
        peak,
    );
    assert_eq!(done.len(), 1);
    assert_eq!(
        text_body(&done[0]),
        "2026-01-02T03:04:05Z stdout F hi-there"
    );
    assert_eq!(done[0].ending, RecordEnding::PermanentEof);
}

/// Scenario: Go, Java (with P+F split), and Python traces are wrapped in CRI headers and followed by an unmatched line on stdout.
/// Guarantees: headers are stripped on continuations, P+F reassembles before matching, stream switch emits CriBoundary, and the unmatched stdout line sets pattern_not_matched.
#[test]
fn post_cri_multiline_groups_stack_traces_and_stream_switch() {
    let input = concat!(
        "2026-01-02T03:04:05Z stderr F panic: boom\n",
        "2026-01-02T03:04:06Z stderr F goroutine 1:\n",
        "2026-01-02T03:04:07Z stderr P java.lang.\n",
        "2026-01-02T03:04:08Z stderr F RuntimeException: bad\n",
        "2026-01-02T03:04:09Z stderr F \tat App.main(App.java:9)\n",
        "2026-01-02T03:04:10Z stderr F Traceback (most recent):\n",
        "2026-01-02T03:04:11Z stderr F KeyError: 'k'\n",
        "2026-01-02T03:04:12Z stdout F orphan line\n",
    );
    let frames = run_ml(
        line_cfg(256, 1024, OversizeBehavior::Split),
        GroupingMode::Start,
        10,
        "^(panic:|java\\.lang\\.|Traceback )",
        input.as_bytes(),
        19,
        PartialCompletion::Idle,
    );
    let summary: Vec<_> = frames
        .iter()
        .map(|f| (text_body(f), f.ending, f.pattern_not_matched))
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                "2026-01-02T03:04:05Z stderr F panic: boom\ngoroutine 1:",
                RecordEnding::StartPattern,
                false,
            ),
            (
                "2026-01-02T03:04:07Z stderr F java.lang.RuntimeException: bad\n\tat App.main(App.java:9)",
                RecordEnding::StartPattern,
                false,
            ),
            (
                "2026-01-02T03:04:10Z stderr F Traceback (most recent):\nKeyError: 'k'",
                RecordEnding::CriBoundary,
                false,
            ),
            (
                "2026-01-02T03:04:12Z stdout F orphan line",
                RecordEnding::PatternNotMatched,
                true,
            ),
        ]
    );
}

/// Scenario: post-CRI GroupingMode::End runs across multi-line, single-line, max_lines=1, exact ByteLimit, stream switch, and idle tail cases.
/// Guarantees: each record closes with the matching EndPattern, LineLimit, ByteLimit, CriBoundary, or Idle ending.
#[test]
fn post_cri_multiline_end_mode_variants() {
    let input = concat!(
        "2026-01-02T03:04:05Z stdout F part1\n",
        "2026-01-02T03:04:06Z stdout F END\n",
        "2026-01-02T03:04:07Z stdout F solo END\n",
        "2026-01-02T03:04:08Z stdout F open\n",
        "2026-01-02T03:04:09Z stderr F trailing\n",
    );
    let frames = run_ml(
        line_cfg(128, 256, OversizeBehavior::Split),
        GroupingMode::End,
        10,
        "END$",
        input.as_bytes(),
        17,
        PartialCompletion::Idle,
    );
    let got: Vec<_> = frames.iter().map(|f| (text_body(f), f.ending)).collect();
    assert_eq!(
        got,
        vec![
            (
                "2026-01-02T03:04:05Z stdout F part1\nEND",
                RecordEnding::EndPattern
            ),
            (
                "2026-01-02T03:04:07Z stdout F solo END",
                RecordEnding::EndPattern
            ),
            (
                "2026-01-02T03:04:08Z stdout F open",
                RecordEnding::CriBoundary
            ),
            ("2026-01-02T03:04:09Z stderr F trailing", RecordEnding::Idle),
        ]
    );

    let single = b"2026-01-02T03:04:05Z stdout F abcd\n";
    let by_lines = run_ml(
        line_cfg(64, 64, OversizeBehavior::Split),
        GroupingMode::End,
        1,
        "END$",
        single,
        64,
        PartialCompletion::Idle,
    );
    assert_eq!(by_lines[0].ending, RecordEnding::LineLimit);
    let by_bytes = run_ml(
        line_cfg(64, single.len() - 1, OversizeBehavior::Split),
        GroupingMode::End,
        5,
        "END$",
        single,
        64,
        PartialCompletion::Idle,
    );
    assert_eq!(by_bytes[0].ending, RecordEnding::ByteLimit);
}

/// Scenario: Start-mode multiline hits Split overflow, Truncate (UTF-8 boundary and zero remaining space), max_lines, and exact ByteLimit.
/// Guarantees: Split overflow clears false pattern_not_matched on the carried line, Truncate respects UTF-8 boundaries without a dangling newline, and limits emit exact endings.
#[test]
fn post_cri_multiline_limits_split_and_truncate() {
    let split_in =
        b"2026-01-02T03:04:05Z stdout F START\n2026-01-02T03:04:06Z stdout F cont12345\n";
    let split = run_ml(
        line_cfg(64, 40, OversizeBehavior::Split),
        GroupingMode::Start,
        10,
        "^START",
        split_in,
        64,
        PartialCompletion::Idle,
    );
    assert_eq!(split.len(), 2);
    assert_eq!(split[0].ending, RecordEnding::ByteLimit);
    assert!(!split[1].pattern_not_matched);
    assert_eq!(split[1].ending, RecordEnding::Idle);

    // 35-byte header+START + '\n' + 'a' = 37; byte 38 would split two-byte U+00E9.
    let utf8_in = "2026-01-02T03:04:05Z stdout F START\n2026-01-02T03:04:06Z stdout F a\u{00E9}x\n";
    let utf8_t = run_ml(
        line_cfg(64, 38, OversizeBehavior::Truncate),
        GroupingMode::Start,
        10,
        "^START",
        utf8_in.as_bytes(),
        64,
        PartialCompletion::Idle,
    );
    assert_eq!(
        text_body(&utf8_t[0]),
        "2026-01-02T03:04:05Z stdout F START\na"
    );
    assert!(utf8_t[0].truncated);
    assert_eq!(utf8_t[0].discarded_source_bytes, 3);

    // max_record = 36 leaves room for '\n' only (avail = 0), so no dangling newline is appended.
    let no_room_t = run_ml(
        line_cfg(64, 36, OversizeBehavior::Truncate),
        GroupingMode::Start,
        10,
        "^START",
        b"2026-01-02T03:04:05Z stdout F START\n2026-01-02T03:04:06Z stdout F more\n",
        64,
        PartialCompletion::Idle,
    );
    assert_eq!(
        text_body(&no_room_t[0]),
        "2026-01-02T03:04:05Z stdout F START"
    );
    assert!(no_room_t[0].truncated);
    assert_eq!(no_room_t[0].discarded_source_bytes, 4);

    let two_lines = b"2026-01-02T03:04:05Z stdout F START\n2026-01-02T03:04:06Z stdout F c1\n";
    for (max_lines, max_rec, expected) in [
        (1, 64, RecordEnding::LineLimit),
        (2, 64, RecordEnding::LineLimit),
        (5, 38, RecordEnding::ByteLimit),
    ] {
        let out = run_ml(
            line_cfg(64, max_rec, OversizeBehavior::Split),
            GroupingMode::Start,
            max_lines,
            "^START",
            two_lines,
            64,
            PartialCompletion::Idle,
        );
        assert_eq!(out[0].ending, expected);
    }
}

/// Scenario: PreserveRaw invalid bytes (UTF-8 and ASCII), missing post-tag space, truncated ready_cri, oversized fragments, and dual-accumulator idle flush occur under multiline.
/// Guarantees: lossy decoding matches UTF-8 and per-byte ASCII replacements, body_offset tracks inserted space, and source ordering holds across all boundary flushes.
#[test]
fn post_cri_multiline_lossy_matching_and_boundary_order() {
    let utf8_raw = b"2026-01-02T03:04:05Z stdout F ERR \xff\n2026-01-02T03:04:06Z stdout F sub\n";
    let u = run_ml(
        line_cfg(128, 256, OversizeBehavior::Split),
        GroupingMode::Start,
        10,
        "^ERR \u{FFFD}$",
        utf8_raw,
        64,
        PartialCompletion::Idle,
    );
    assert_eq!(
        u[0].body,
        LineBody::Bytes(b"2026-01-02T03:04:05Z stdout F ERR \xff\nsub".to_vec())
    );

    let ascii_raw =
        b"2026-01-02T03:04:05Z stdout F caf\xc3\xa9\n2026-01-02T03:04:06Z stdout F sub\n";
    let a = run_ml(
        LineConfig {
            encoding: Encoding::Ascii,
            ..line_cfg(128, 256, OversizeBehavior::Split)
        },
        GroupingMode::Start,
        10,
        "^caf\u{FFFD}\u{FFFD}$",
        ascii_raw,
        64,
        PartialCompletion::Idle,
    );
    assert_eq!(
        a[0].body,
        LineBody::Bytes(b"2026-01-02T03:04:05Z stdout F caf\xc3\xa9\nsub".to_vec())
    );

    let no_space = concat!(
        "2026-01-02T03:04:05Z stdout P\n",
        "2026-01-02T03:04:06Z stdout F START\n",
        "2026-01-02T03:04:07Z stdout F detail\n",
    );
    let ns = run_ml(
        line_cfg(128, 256, OversizeBehavior::Split),
        GroupingMode::Start,
        10,
        "^START$",
        no_space.as_bytes(),
        64,
        PartialCompletion::Idle,
    );
    assert_eq!(ns.len(), 1);
    assert_eq!(
        text_body(&ns[0]),
        "2026-01-02T03:04:05Z stdout F START\ndetail"
    );

    let trunc_ready = format!(
        "2026-01-02T03:04:05Z stdout F START\n2026-01-02T03:04:06Z stdout F {}\n",
        "x".repeat(40)
    );
    let tr = run_ml(
        line_cfg(45, 200, OversizeBehavior::Truncate),
        GroupingMode::Start,
        10,
        "^START$",
        trunc_ready.as_bytes(),
        64,
        PartialCompletion::Idle,
    );
    assert_eq!(tr.len(), 2);
    assert_eq!(tr[0].ending, RecordEnding::OversizeLineBoundary);
    assert!(tr[1].truncated);

    let oversize = format!(
        "2026-01-02T03:04:05Z stdout F START\n2026-01-02T03:04:06Z stdout P part\n2026-01-02T03:04:07Z stdout F {}\n",
        "z".repeat(60)
    );
    let ov = run_ml(
        line_cfg(55, 200, OversizeBehavior::Split),
        GroupingMode::Start,
        10,
        "^START$",
        oversize.as_bytes(),
        23,
        PartialCompletion::Idle,
    );
    assert_eq!(ov.len(), 4);
    assert_eq!(text_body(&ov[0]), "2026-01-02T03:04:05Z stdout F START");
    assert_eq!(ov[0].ending, RecordEnding::OversizeLineBoundary);
    assert_eq!(text_body(&ov[1]), "2026-01-02T03:04:06Z stdout P part");
    assert_eq!(ov[1].ending, RecordEnding::OversizeLineBoundary);
    assert_eq!(ov[3].ending, RecordEnding::OversizeLine);

    let dual_idle = b"2026-01-02T03:04:05Z stdout F START\n2026-01-02T03:04:06Z stderr P half";
    let di = run_ml(
        line_cfg(128, 256, OversizeBehavior::Split),
        GroupingMode::Start,
        10,
        "^START$",
        dual_idle,
        64,
        PartialCompletion::Idle,
    );
    assert_eq!(di.len(), 2);
    assert_eq!(text_body(&di[0]), "2026-01-02T03:04:05Z stdout F START");
    assert_eq!(text_body(&di[1]), "2026-01-02T03:04:06Z stderr P half");
    assert_eq!(di[1].ending, RecordEnding::Idle);
}

/// Scenario: invalid multiline constructor wiring and missing or foreign matchers are passed to CriFramer.
/// Guarantees: constructor rejects mismatched pattern/config pairs, PatternMode::Raw, and max_lines=0; WrongMatcher is returned on next and complete_partial without latching a terminal error.
#[test]
fn post_cri_multiline_contract_errors() {
    let base = line_cfg(128, 256, OversizeBehavior::Split);
    let text_pat = BoundaryPattern::compile("^START", PatternMode::Text).unwrap();
    let other_pat = BoundaryPattern::compile("^OTHER", PatternMode::Text).unwrap();
    let raw_pat = BoundaryPattern::compile("^START", PatternMode::Raw).unwrap();
    let ml = CriMultilineConfig {
        max_lines: 4,
        mode: GroupingMode::Start,
    };
    let ml_cfg = CriConfig {
        line: base,
        multiline: Some(ml),
    };
    for (cfg, pat) in [
        (ml_cfg, None),
        (
            CriConfig {
                line: base,
                multiline: None,
            },
            Some(text_pat.clone()),
        ),
        (ml_cfg, Some(raw_pat)),
        (
            CriConfig {
                line: base,
                multiline: Some(CriMultilineConfig { max_lines: 0, ..ml }),
            },
            Some(text_pat.clone()),
        ),
    ] {
        assert!(matches!(
            CriFramer::new(cfg, pat, RecordStart::NewStream, &[]),
            Err(CriError::InvalidConfig)
        ));
    }

    let mut foreign = other_pat.matcher();
    let mut f = CriFramer::new(ml_cfg, Some(text_pat), RecordStart::NewStream, &[]).unwrap();
    for bad_matcher in [None, Some(&mut foreign)] {
        assert!(matches!(
            f.next(0, b"", bad_matcher).unwrap_err().error,
            CriError::WrongMatcher
        ));
    }
    assert!(matches!(
        f.complete_partial(PartialCompletion::Idle, None)
            .unwrap_err()
            .error,
        CriError::WrongMatcher
    ));
    assert!(matches!(
        f.complete_partial(PartialCompletion::Idle, Some(&mut foreign))
            .unwrap_err()
            .error,
        CriError::WrongMatcher
    ));
    assert!(f.terminal_error().is_none());
}
