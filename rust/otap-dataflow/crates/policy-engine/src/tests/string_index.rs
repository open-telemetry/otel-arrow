// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use regex_syntax::hir::Hir;

use crate::model::{compile_matcher_regex, parse_re2_hir};
use crate::string_index::{
    FieldStringIndexBuilder, StringScanScratch, extract_glob_ngrams, extract_required_ngrams,
};

fn parse_hir(pat: &str) -> Hir {
    parse_re2_hir(pat).expect("valid test RE2 regex")
}

fn eval_sorted(
    index: &crate::string_index::FieldStringIndex,
    haystack: &str,
    scratch: &mut StringScanScratch,
) -> Vec<usize> {
    let mut matched = Vec::new();
    index.evaluate_str(haystack, scratch, |pred_id| matched.push(pred_id));
    matched.sort_unstable();
    matched
}

/// Scenario: Run `extract_required_ngrams` on parsed RE2 regex HIR nodes covering literals,
/// captures, concats, duplicates, character classes, case-insensitive flags, RE2 escapes,
/// anchors, bounded/unbounded/large repetitions, and alternations.
/// Guarantees: Mandatory contiguous byte substrings (`len >= 2`, bounded for repeated literals)
/// are extracted and deduplicated, optional or case-folded branches yield no unsound n-grams,
/// and alternations retain only n-grams common to every branch.
#[test]
fn test_extract_required_ngrams_all_hir_kinds() {
    // Pure literal >= 2 bytes and < 2 bytes
    assert_eq!(
        extract_required_ngrams(&parse_hir("hello")),
        vec![b"hello".to_vec()]
    );
    assert!(extract_required_ngrams(&parse_hir("a")).is_empty());

    // Multi-byte UTF-8 single character (>= 2 UTF-8 bytes)
    assert_eq!(
        extract_required_ngrams(&parse_hir("\u{03b1}")),
        vec!["\u{03b1}".as_bytes().to_vec()]
    );

    // Pure literal inside Capture and Concat of pure literals
    assert_eq!(
        extract_required_ngrams(&parse_hir("(abcd)")),
        vec![b"abcd".to_vec()]
    );
    assert_eq!(
        extract_required_ngrams(&parse_hir("(ab)(cd)")),
        vec![b"abcd".to_vec()]
    );

    // Duplicate n-grams are deduplicated
    assert_eq!(
        extract_required_ngrams(&parse_hir("tok.*tok")),
        vec![b"tok".to_vec()]
    );

    // Empty, Class, Look, and case-insensitive alphabetic patterns produce no n-grams
    assert!(extract_required_ngrams(&parse_hir("")).is_empty());
    assert!(extract_required_ngrams(&parse_hir("[a-z0-9]+")).is_empty());
    assert!(extract_required_ngrams(&parse_hir("^$")).is_empty());
    assert!(extract_required_ngrams(&parse_hir(r"\b")).is_empty());
    assert!(extract_required_ngrams(&parse_hir("(?i)error")).is_empty());

    // RE2 normalized forms (\Q...\E, octal escapes, spaced literal braces) extract literal n-grams
    assert_eq!(
        extract_required_ngrams(&parse_hir(r"\Qservice.name\E")),
        vec![b"service.name".to_vec()]
    );
    assert_eq!(
        extract_required_ngrams(&parse_hir(r"\141\142")),
        vec![b"ab".to_vec()]
    );
    assert_eq!(
        extract_required_ngrams(&parse_hir("a{2, 3}")),
        vec![b"a{2, 3}".to_vec()]
    );

    // Capture wrapping non-pure HIR
    assert_eq!(
        extract_required_ngrams(&parse_hir("(alpha.*beta)")),
        vec![b"alpha".to_vec(), b"beta".to_vec()]
    );

    // Repetition: min == 0, min >= 1 pure literal (short, normal, clamped > 16, byte-capped), non-pure
    assert!(extract_required_ngrams(&parse_hir("(abc)*")).is_empty());
    assert!(extract_required_ngrams(&parse_hir("(abc)?")).is_empty());
    assert!(extract_required_ngrams(&parse_hir("x{1,3}")).is_empty());
    assert_eq!(
        extract_required_ngrams(&parse_hir("a{2,5}")),
        vec![b"aa".to_vec()]
    );
    assert_eq!(
        extract_required_ngrams(&parse_hir("(ab){2,}")),
        vec![b"abab".to_vec()]
    );
    assert_eq!(
        extract_required_ngrams(&parse_hir("a{20,30}")),
        vec![vec![b'a'; 16]]
    );
    assert_eq!(
        extract_required_ngrams(&parse_hir("(ab){20,}")),
        vec![b"ab".repeat(16)]
    );
    // Long repeated literal is capped at 1 copy once a single copy reaches 64 bytes
    let long_lit = "abcdefgh".repeat(10); // 80 bytes
    let long_pat = format!("({long_lit}){{5}}");
    assert_eq!(
        extract_required_ngrams(&parse_hir(&long_pat)),
        vec![long_lit.into_bytes()]
    );
    assert_eq!(
        extract_required_ngrams(&parse_hir(r"(err\d+)+")),
        vec![b"err".to_vec()]
    );

    // Concat: short literal cleared before wildcard, trailing literal >= 2 and < 2
    assert_eq!(
        extract_required_ngrams(&parse_hir("x.*tail")),
        vec![b"tail".to_vec()]
    );
    assert_eq!(
        extract_required_ngrams(&parse_hir("head.*x")),
        vec![b"head".to_vec()]
    );

    // Alternation: common n-gram across non-prefix-factorable branches, literal common suffix,
    // and disjoint 3-branch break.
    assert_eq!(
        extract_required_ngrams(&parse_hir("(a.*tok|b.*tok)")),
        vec![b"tok".to_vec()]
    );
    assert_eq!(
        extract_required_ngrams(&parse_hir("api_error|rpc_error")),
        vec![b"_error".to_vec()]
    );
    assert!(extract_required_ngrams(&parse_hir("apix|rpcx")).is_empty());
    assert!(extract_required_ngrams(&parse_hir("(foo|)")).is_empty());
    assert!(extract_required_ngrams(&parse_hir("(aaa.*1|bbb.*2|ccc.*3)")).is_empty());
    assert!(extract_required_ngrams(&Hir::alternation(vec![])).is_empty());
}

/// Scenario: Run `extract_glob_ngrams` on globs containing `*` and `?` wildcards, duplicates,
/// short literal fragments, multi-byte UTF-8 characters, and > 16 unique segments (triggering
/// `AHashSet` deduplication).
/// Guarantees: Only deduplicated mandatory literal byte segments of length `>= 2` are extracted
/// in deterministic first-seen order.
#[test]
fn test_extract_glob_ngrams() {
    assert_eq!(
        extract_glob_ngrams("http.*.v?.*status"),
        vec![b"http.".to_vec(), b".v".to_vec(), b"status".to_vec()]
    );
    assert_eq!(extract_glob_ngrams("tok*tok?tok"), vec![b"tok".to_vec()]);
    assert_eq!(
        extract_glob_ngrams("*\u{03b1}*"),
        vec!["\u{03b1}".as_bytes().to_vec()]
    );
    assert!(extract_glob_ngrams("*?a?b*").is_empty());
    assert!(extract_glob_ngrams("").is_empty());

    // Spills past the small-glob threshold (> 16 unique segments) while deduplicating in order.
    let mut parts: Vec<String> = (0..32).map(|i| format!("s{i:02}")).collect();
    parts.push("s00".into());
    parts.push("s16".into());
    parts.push("s31".into());
    let large_glob = parts.join("*");
    let expected: Vec<Vec<u8>> = (0..32).map(|i| format!("s{i:02}").into_bytes()).collect();
    assert_eq!(extract_glob_ngrams(&large_glob), expected);
}

/// Scenario: Build a `FieldStringIndex` combining multi-ngram regexes, overlapping n-grams,
/// shared n-gram postings across `contains`/`glob`/`regex`, indexed `contains` (`>= 2` bytes),
/// 0/1-byte fallback `contains`, fallback-only indices (`ac: None`), fallback globs, > `u16::MAX`
/// n-gram fallback globs, and zero-ngram fallback regexes.
/// Guarantees: Overlapping n-grams are all discovered, repeated occurrences in a haystack do not
/// double-fire `on_match`, multi-ngram patterns verify order/full-match semantics before firing,
/// and fallback patterns (including fallback-only indices and `> u16::MAX` n-gram globs) evaluate
/// accurately without dropping matches.
#[test]
fn test_field_string_index_multigram_overlapping_glob_and_fallback() {
    let empty_index = FieldStringIndexBuilder::default().build().unwrap();
    assert!(empty_index.is_empty());
    let mut scratch = StringScanScratch::default();
    assert!(eval_sorted(&empty_index, "anything", &mut scratch).is_empty());

    // Fallback-only index (`ac: None`) with 0-byte and 1-byte contains.
    let mut fb_builder = FieldStringIndexBuilder::default();
    fb_builder.add_contains(0, "");
    fb_builder.add_contains(1, "z");
    let fb_only = fb_builder.build().unwrap();
    assert!(!fb_only.is_empty());
    assert_eq!(fb_only.dimensions_for_test(), (0, 0));
    assert_eq!(eval_sorted(&fb_only, "", &mut scratch), vec![0]);
    assert_eq!(eval_sorted(&fb_only, "z", &mut scratch), vec![0, 1]);

    // Glob exceeding `u16::MAX` unique n-grams falls back cleanly instead of truncating `u16`.
    let many_segments: Vec<String> = (0..=usize::from(u16::MAX))
        .map(|i| format!("g{i:05x}"))
        .collect();
    let giant_glob = many_segments.join("*");
    let mut giant_builder = FieldStringIndexBuilder::default();
    giant_builder.add_glob(99, &giant_glob);
    let giant_index = giant_builder.build().unwrap();
    assert!(!giant_index.is_empty());
    assert_eq!(giant_index.dimensions_for_test(), (0, 0));
    assert_eq!(
        eval_sorted(&giant_index, &many_segments.join("-"), &mut scratch),
        vec![99]
    );
    assert!(eval_sorted(&giant_index, "g00000", &mut scratch).is_empty());

    let mut builder = FieldStringIndexBuilder::default();
    // 0: multi-ngram regex with shared "err"
    let (h0, r0) = compile_matcher_regex("err.*timeout").unwrap();
    builder.add_compiled_regex(0, &h0, r0);
    // 1: 3-ngram order-sensitive regex
    let (h1, r1) = compile_matcher_regex("alpha.*beta.*gamma").unwrap();
    builder.add_compiled_regex(1, &h1, r1);
    // 2: indexed contains (>= 2 bytes) sharing "timeout"
    builder.add_contains(2, "timeout");
    // 3: indexed contains overlapping with "err" -> "error"
    builder.add_contains(3, "error");
    // 4: shared "err" regex
    let (h4, r4) = compile_matcher_regex("err.*refused").unwrap();
    builder.add_compiled_regex(4, &h4, r4);
    // 5: zero-ngram fallback regex
    let (h5, r5) = compile_matcher_regex(r"^\d+$").unwrap();
    builder.add_compiled_regex(5, &h5, r5);
    // 6: case-insensitive fallback regex
    let (h6, r6) = compile_matcher_regex("(?i)fatal").unwrap();
    builder.add_compiled_regex(6, &h6, r6);
    // 7: 1-byte fallback contains
    builder.add_contains(7, "z");
    // 8: indexed glob requiring two n-grams in order
    builder.add_glob(8, "http.*.ok");
    // 9: fallback single-char wildcard glob
    builder.add_glob(9, "a?c");
    // 10 & 11: overlapping n-grams ("ab" and "bc") inside "abc"
    builder.add_contains(10, "ab");
    builder.add_contains(11, "bc");
    // 12: literal alternation sharing a common suffix ("_error")
    let (h12, r12) = compile_matcher_regex("api_error|rpc_error").unwrap();
    builder.add_compiled_regex(12, &h12, r12);

    let index = builder.build().unwrap();
    assert!(!index.is_empty());

    // First call intentionally omits prepare_scratch to verify panic-free auto-preparation.
    let mut fresh_scratch = StringScanScratch::default();
    let mut raw_hits = Vec::new();
    index.evaluate_str("err err timeout here", &mut fresh_scratch, |id| {
        raw_hits.push(id)
    });
    // Repeated n-gram "err" must not fire pred_id 0 twice.
    raw_hits.sort_unstable();
    assert_eq!(raw_hits, vec![0, 2]);

    index.prepare_scratch(&mut scratch);

    // Partial n-grams (1/3 and 2/3) and wrong-order 3/3 must not match pred 1.
    assert!(eval_sorted(&index, "alpha only", &mut scratch).is_empty());
    assert!(eval_sorted(&index, "alpha beta", &mut scratch).is_empty());
    assert!(eval_sorted(&index, "gamma beta alpha", &mut scratch).is_empty());
    assert_eq!(
        eval_sorted(&index, "alpha 1 beta 2 gamma", &mut scratch),
        vec![1]
    );

    // Overlapping n-grams: "error" contains "err" (shares posting with 0 & 4) and "error" (3).
    assert_eq!(
        eval_sorted(&index, "error: connection refused", &mut scratch),
        vec![3, 4]
    );
    // Overlapping "ab" and "bc" inside "abc" (plus fallback glob "a?c").
    assert_eq!(eval_sorted(&index, "abc", &mut scratch), vec![9, 10, 11]);

    // Indexed glob verifies full-string order even when both n-grams appear.
    assert_eq!(eval_sorted(&index, "http.req.ok", &mut scratch), vec![8]);
    assert!(eval_sorted(&index, ".ok.http.", &mut scratch).is_empty());
    assert!(eval_sorted(&index, "HTTP.req.ok", &mut scratch).is_empty());

    // Fallback patterns: regex, case-insensitive regex, 1-byte contains, Unicode ? glob.
    assert_eq!(eval_sorted(&index, "98765", &mut scratch), vec![5]);
    assert_eq!(eval_sorted(&index, "FATAL crash", &mut scratch), vec![6]);
    assert_eq!(eval_sorted(&index, "has z char", &mut scratch), vec![7]);
    assert_eq!(eval_sorted(&index, "a\u{03b1}c", &mut scratch), vec![9]);
    // Literal alternation indexed via common suffix ("_error") matches in-middle and rejects
    // non-matching prefixes via the verifier.
    assert_eq!(
        eval_sorted(&index, "api_error: retrying", &mut scratch),
        vec![3, 12]
    );
    assert_eq!(eval_sorted(&index, "db_error", &mut scratch), vec![3]);
    assert!(eval_sorted(&index, "clean log", &mut scratch).is_empty());
}

/// Scenario: Reuse one `StringScanScratch` across indices where only `num_patterns` changes (same
/// `num_ngrams`), where only `num_ngrams` changes (same `num_patterns`), and across `u32::MAX`
/// generation wraparound on the same multi-ngram index.
/// Guarantees: `StringScanScratch` never collides with stale generation stamps (falsifying both
/// `cur_gen` monotonicity in `prepare_slow` and both `.fill(0)` resets on `u32::MAX` wraparound)
/// and never produces false negatives.
#[test]
fn test_string_scan_scratch_monotonic_generation_and_wraparound() {
    // Index A: (2 n-grams: "alpha", "beta"; 1 pattern: `alpha.*beta`).
    let mut b_a = FieldStringIndexBuilder::default();
    let (ha, ra) = compile_matcher_regex("alpha.*beta").unwrap();
    b_a.add_compiled_regex(10, &ha, ra);
    let idx_a = b_a.build().unwrap();
    assert_eq!(idx_a.dimensions_for_test(), (2, 1));

    // Index B: (2 n-grams: "alpha", "beta"; 2 patterns: `contains("alpha")`, `contains("beta")`).
    let mut b_b = FieldStringIndexBuilder::default();
    b_b.add_contains(20, "alpha");
    b_b.add_contains(21, "beta");
    let idx_b = b_b.build().unwrap();
    assert_eq!(idx_b.dimensions_for_test(), (2, 2));

    // Index C: (1 n-gram: "alpha"; 2 patterns: `alpha.*\d+`, `^alpha`).
    let mut b_c = FieldStringIndexBuilder::default();
    let (hc1, rc1) = compile_matcher_regex(r"alpha.*\d+").unwrap();
    let (hc2, rc2) = compile_matcher_regex("^alpha").unwrap();
    b_c.add_compiled_regex(30, &hc1, rc1);
    b_c.add_compiled_regex(31, &hc2, rc2);
    let idx_c = b_c.build().unwrap();
    assert_eq!(idx_c.dimensions_for_test(), (1, 2));

    // 1. Same num_ngrams (2), changed num_patterns (1 -> 2):
    //    One eval on idx_a stamps `ngram_seen_gen = [1, 1]`. Transitioning to idx_b must NOT
    //    rewind `cur_gen` to 0 (which would produce generation 1 and skip both n-grams).
    let mut scratch_ab = StringScanScratch::default();
    idx_a.prepare_scratch(&mut scratch_ab);
    assert_eq!(
        eval_sorted(&idx_a, "alpha and beta", &mut scratch_ab),
        vec![10]
    );
    idx_b.prepare_scratch(&mut scratch_ab);
    assert_eq!(
        eval_sorted(&idx_b, "alpha and beta", &mut scratch_ab),
        vec![20, 21]
    );
    assert_eq!(eval_sorted(&idx_b, "alpha only", &mut scratch_ab), vec![20]);
    assert_eq!(eval_sorted(&idx_b, "beta only", &mut scratch_ab), vec![21]);

    // 2. Changed num_ngrams (2 -> 1), same num_patterns (2):
    //    One eval on idx_b stamps `pat_seen_gen = [1, 1]` with `pat_matched_count = [1, 1]`.
    //    Transitioning to idx_c must NOT rewind `cur_gen` to 0 (which would produce generation 1,
    //    increment counts from 1 to 2 != required_ngrams=1, and miss both patterns).
    let mut scratch_bc = StringScanScratch::default();
    idx_b.prepare_scratch(&mut scratch_bc);
    assert_eq!(
        eval_sorted(&idx_b, "alpha and beta", &mut scratch_bc),
        vec![20, 21]
    );
    idx_c.prepare_scratch(&mut scratch_bc);
    // Switching to a smaller index keeps existing high-water scratch lengths without clearing.
    assert_eq!(scratch_bc.lengths_for_test(), (2, 2));
    assert_eq!(
        eval_sorted(&idx_c, "alpha 123", &mut scratch_bc),
        vec![30, 31]
    );
    assert_eq!(eval_sorted(&idx_c, "alpha only", &mut scratch_bc), vec![31]);
    assert!(eval_sorted(&idx_c, "beta only", &mut scratch_bc).is_empty());
    // Wrapping cur_gen while scanning a smaller index must still clear tail slots before
    // alternating back to the larger index.
    scratch_bc.set_cur_gen_for_test(u32::MAX);
    assert_eq!(
        eval_sorted(&idx_c, "alpha 123", &mut scratch_bc),
        vec![30, 31]
    );
    assert_eq!(
        eval_sorted(&idx_b, "alpha and beta", &mut scratch_bc),
        vec![20, 21]
    );
    assert_eq!(scratch_bc.lengths_for_test(), (2, 2));

    // 3. u32::MAX wraparound on the same multi-ngram index (idx_a, required_ngrams = 2):
    //    One eval stamps `ngram_seen_gen = [1, 1]`, `pat_seen_gen = [1]`, `pat_matched_count = [2]`.
    //    Wrapping u32::MAX -> 0 -> 1 must zero BOTH seen_gen arrays; omitting either fill(0)
    //    causes generation 1 to collide and fail to match pred 10.
    let mut scratch_wrap = StringScanScratch::default();
    idx_a.prepare_scratch(&mut scratch_wrap);
    assert_eq!(
        eval_sorted(&idx_a, "alpha and beta", &mut scratch_wrap),
        vec![10]
    );
    scratch_wrap.set_cur_gen_for_test(u32::MAX);
    assert_eq!(
        eval_sorted(&idx_a, "alpha and beta", &mut scratch_wrap),
        vec![10]
    );
}

/// Scenario: Evaluate overlapping nested `contains` n-grams (`"aa"`..=`"a"*65`) alongside a
/// 1-byte fallback `contains("z")` on a 64 KiB repetitive `"a"` haystack (with and without a
/// trailing `"z"`).
/// Guarantees: Stopping the Aho-Corasick scan once all distinct n-grams are seen still emits
/// every indexed predicate exactly once and continues evaluating fallback patterns on the full
/// haystack.
#[test]
fn test_field_string_index_early_stop_on_repetitive_input_preserves_fallbacks() {
    let mut builder = FieldStringIndexBuilder::default();
    for len in 2..=65usize {
        builder.add_contains(len - 2, &"a".repeat(len));
    }
    builder.add_contains(100, "z");
    let index = builder.build().unwrap();
    assert_eq!(index.dimensions_for_test(), (64, 64));

    let mut scratch = StringScanScratch::default();
    index.prepare_scratch(&mut scratch);

    let repeated = "a".repeat(64 * 1024);
    let mut expected_indexed: Vec<usize> = (0..64).collect();
    assert_eq!(
        eval_sorted(&index, &repeated, &mut scratch),
        expected_indexed
    );

    let mut with_tail_fallback = repeated;
    with_tail_fallback.push('z');
    expected_indexed.push(100);
    assert_eq!(
        eval_sorted(&index, &with_tail_fallback, &mut scratch),
        expected_indexed
    );
}
