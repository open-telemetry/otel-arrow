// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::super::{
    config::Config,
    framer::{LineContinuation, LineFragment, OversizeBehavior},
};
use super::*;
use otel_arrow_dfe_pdata::{
    otlp::{ProtoBuffer, ProtoBytesEncoder, logs::LogsProtoBytesEncoder},
    proto::opentelemetry::collector::logs::v1::ExportLogsServiceRequest,
};
use prost::Message;
use std::{path::Path, time::Duration};

fn config(records: u64, bytes: u64) -> Config {
    let mut config = Config {
        include: vec![
            if cfg!(windows) {
                "C:\\logs\\*.log"
            } else {
                "/logs/*.log"
            }
            .into(),
        ],
        ..Config::default()
    };
    config.framing.max_line_bytes = 64;
    config.framing.max_record_bytes = 64;
    config.framing.max_log_size_behavior = OversizeBehavior::Truncate;
    config.batch.max_records = records;
    config.batch.max_bytes = bytes;
    config
}

fn inputs(records: u64, bytes: u64) -> ValidatedInputs {
    config(records, bytes)
        .compile(
            "g",
            "p",
            "filelog",
            Path::new(if cfg!(windows) { "C:\\" } else { "/" }),
        )
        .unwrap()
        .into_parts()
        .0
}

fn record(file: u128, start: u64, body: &str) -> Record {
    let end = start + body.len() as u64 + 1;
    Record {
        file_id: cp::FileId::from_bytes(file.to_be_bytes()),
        epoch: 7,
        frame: Frame::Line(LineFrame {
            body: LineBody::Text(body.into()),
            source_body: None,
            body_range: SourceRange {
                start,
                end: end - 1,
            },
            frame_range: SourceRange { start, end },
            ending: LineEnding::Lf,
            fragment: None,
            continuation: None,
            truncated: false,
            discarded_source_bytes: 0,
            malformed_units: 0,
        }),
        frontier: cp::CommittedFrontierWindow::new(end, &vec![0; end.min(64) as usize]).unwrap(),
        observed_time_unix_nano: 123,
        metadata: Rc::new(FileMetadataAttributes::default()),
    }
}

fn reset_frontier_to_frame_end(record: &mut Record) {
    let end = record.frame.range().end;
    record.frontier =
        cp::CommittedFrontierWindow::new(end, &vec![0; end.min(64) as usize]).unwrap();
}

fn decode(batch: &Batch) -> ExportLogsServiceRequest {
    let mut records = batch.records.clone();
    let mut bytes = ProtoBuffer::default();
    LogsProtoBytesEncoder::new()
        .encode(&mut records, &mut bytes)
        .unwrap();
    ExportLogsServiceRequest::decode(bytes.as_ref()).unwrap()
}

/// Scenario: Interleaved files emit text, exact byte bodies and an empty line.
/// Guarantees: OTAP preserves types and observed times, leaves semantic fields unset, and coalesces only each file's contiguous source progress.
#[test]
fn projection_and_internal_progress_are_independent() {
    let mut builder = BatchBuilder::new(&inputs(10, 1024));
    let now = Instant::now();
    let mut first = record(1, 0, "abc");
    let first_id = first.file_id;
    first.frontier = cp::CommittedFrontierWindow::new(4, b"file").unwrap();
    assert_eq!(builder.offer(first, now).unwrap(), Flow::Continue);
    let mut binary = record(2, 0, "xyz");
    binary.frontier = cp::CommittedFrontierWindow::new(4, b"data").unwrap();
    let Frame::Line(frame) = &mut binary.frame else {
        unreachable!()
    };
    frame.body = LineBody::Bytes(vec![0xff]);
    binary.observed_time_unix_nano = 456;
    assert_eq!(builder.offer(binary, now).unwrap(), Flow::Continue);
    let mut last = record(1, 4, "");
    last.frontier = cp::CommittedFrontierWindow::new(5, b"first").unwrap();
    let guard = last.frontier.guard().unwrap();
    let _ = builder.offer(last, now).unwrap();
    let mut other_last = record(2, 4, "");
    other_last.frontier = cp::CommittedFrontierWindow::new(5, b"other").unwrap();
    let other_guard = other_last.frontier.guard().unwrap();
    let _ = builder.offer(other_last, now).unwrap();
    assert_eq!(builder.guard_computations, 0);
    assert!(builder.unresolved(first_id, 7));
    builder.seal().unwrap();
    assert_eq!(builder.guard_computations, 2);
    let batch = builder.retained().unwrap();
    assert_eq!(batch.progress.len(), 2);
    assert_eq!(batch.provenance.len(), 4);
    assert_eq!(batch.provenance[2].file_id, first_id);
    assert_eq!(
        batch.provenance[3].file_id,
        cp::FileId::from_bytes(2u128.to_be_bytes())
    );
    assert_eq!(
        batch.provenance[2].frame_range,
        SourceRange { start: 4, end: 5 }
    );
    let p = &batch.progress[0];
    assert_eq!(p.expected_committed_offset, 0);
    assert_eq!(p.new_committed_offset, 5);
    assert_eq!(p.new_committed_frontier_guard, guard);
    let other = &batch.progress[1];
    assert_eq!(other.expected_committed_offset, 0);
    assert_eq!(other.new_committed_offset, 5);
    assert_eq!(other.new_committed_frontier_guard, other_guard);
    assert_ne!(
        p.new_committed_frontier_guard,
        other.new_committed_frontier_guard
    );
    assert_eq!(p.new_framing_resume, cp::FramingResume::Clean);
    let request = decode(batch);
    let logs = &request.resource_logs[0].scope_logs[0].log_records;
    assert_eq!(logs.len(), 4);
    assert_eq!(
        logs[0].body.as_ref().unwrap().value,
        Some(Value::StringValue("abc".into()))
    );
    assert_eq!(
        logs[1].body.as_ref().unwrap().value,
        Some(Value::BytesValue(vec![0xff]))
    );
    assert_eq!(
        logs[2].body.as_ref().unwrap().value,
        Some(Value::StringValue(String::new()))
    );
    assert_eq!(
        logs[3].body.as_ref().unwrap().value,
        Some(Value::StringValue(String::new()))
    );
    assert_eq!(logs[0].observed_time_unix_nano, 123);
    assert_eq!(logs[1].observed_time_unix_nano, 456);
    for log in logs {
        assert_eq!(log.time_unix_nano, 0);
        assert_eq!(log.severity_number, 0);
        assert!(log.severity_text.is_empty() && log.trace_id.is_empty() && log.span_id.is_empty());
        assert!(log.attributes.is_empty());
    }
}

/// Scenario: A variable-size record cannot fit after a smaller record.
/// Guarantees: Exactly one owned carry-over survives the wait, a mismatched release changes nothing, and promotion preserves its original body and observed time.
#[test]
fn carry_over_waits_for_matching_application_and_seeds_first() {
    let mut builder = BatchBuilder::new(&inputs(10, 300));
    let now = Instant::now();
    let _ = builder.offer(record(1, 0, "0123456789"), now).unwrap();
    let carry = record(1, 11, &"x".repeat(60));
    let id = carry.file_id;
    assert_eq!(
        builder.preflight(id, 7, RECORD_OVERHEAD, now).unwrap(),
        Flow::Continue
    );
    assert_eq!(builder.offer(carry, now).unwrap(), Flow::Stop);
    assert!(builder.carry.is_some());
    assert!(builder.unresolved(id, 7));
    assert_eq!(builder.poll(now).unwrap(), Flow::Stop);
    let applied = builder.retained().unwrap().progress.clone();
    let mut wrong = applied.clone();
    wrong[0].new_committed_offset += 1;
    assert_eq!(
        builder.release_applied(&wrong, now),
        Err(BatchError::Release)
    );
    assert_eq!(builder.retained().unwrap().record_count, 1);
    builder
        .release_applied(&applied, now + Duration::from_secs(10))
        .unwrap();
    assert!(builder.retained().is_none() && builder.carry.is_none());
    assert_eq!(builder.count, 1);
    assert_eq!(builder.progress[0].expected_committed_offset, 11);
    builder.seal().unwrap();
    let request = decode(builder.retained().unwrap());
    let log = &request.resource_logs[0].scope_logs[0].log_records[0];
    assert_eq!(
        log.body.as_ref().unwrap().value,
        Some(Value::StringValue("x".repeat(60)))
    );
    assert_eq!(log.observed_time_unix_nano, 123);
}

/// Scenario: A sparse batch receives another record just before its original deadline.
/// Guarantees: Later records do not extend the deadline and an idle poll seals exactly at expiry.
#[test]
fn first_record_deadline_is_not_extended() {
    let mut builder = BatchBuilder::new(&inputs(10, 1024));
    let now = Instant::now();
    let _ = builder.offer(record(1, 0, "a"), now).unwrap();
    let at = builder.next_deadline().unwrap();
    let _ = builder
        .offer(record(1, 2, "b"), at - Duration::from_nanos(1))
        .unwrap();
    assert_eq!(builder.next_deadline(), Some(at));
    assert_eq!(
        builder.poll(at - Duration::from_nanos(1)).unwrap(),
        Flow::Continue
    );
    assert_eq!(builder.poll(at).unwrap(), Flow::Stop);
    assert_eq!(builder.next_deadline(), None);
    assert_eq!(builder.retained().unwrap().record_count, 2);
}

/// Scenario: Released batches repeatedly switch body and file-metadata value types.
/// Guarantees: Each batch decodes independently without replaying omitted-column prefixes from earlier batches.
#[test]
fn successive_batches_reset_adaptive_columns() {
    let mut config = config(10, 32 * 1024);
    config.include_file_metadata = super::super::config::FileMetadata::Native;
    let inputs = config
        .compile(
            "g",
            "p",
            "filelog",
            Path::new(if cfg!(windows) { "C:\\" } else { "/" }),
        )
        .unwrap()
        .into_parts()
        .0;
    let mut builder = BatchBuilder::new(&inputs);
    let now = Instant::now();
    let path = cp::AdvisoryPath::from_unix_bytes(b"/logs/app").unwrap();
    for batch in 0..64 {
        let mut next = record(1, batch * 2, "x");
        if batch % 2 != 0 {
            let Frame::Line(frame) = &mut next.frame else {
                unreachable!()
            };
            frame.body = LineBody::Bytes(vec![0xff]);
        }
        let policy = match batch % 3 {
            0 => super::super::config::FileMetadata::None,
            1 => super::super::config::FileMetadata::Name,
            _ => super::super::config::FileMetadata::Native,
        };
        next.metadata = Rc::new(FileMetadataAttributes::project(policy, &path));
        let expected_metadata = Rc::clone(&next.metadata);
        assert_eq!(builder.offer(next, now).unwrap(), Flow::Continue);
        builder.seal().unwrap();
        let sealed = builder.retained().unwrap();
        let request = decode(sealed);
        let logs = &request.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(logs.len(), 1);
        assert_eq!(
            logs[0].body.as_ref().unwrap().value,
            Some(if batch % 2 == 0 {
                Value::StringValue("x".into())
            } else {
                Value::BytesValue(vec![0xff])
            })
        );
        assert_eq!(logs[0].attributes.len(), expected_metadata.as_slice().len());
        for (key, value) in expected_metadata.as_slice() {
            assert!(logs[0].attributes.iter().any(|attribute| {
                attribute.key == *key
                    && attribute.value.as_ref().unwrap().value.as_ref() == Some(value)
            }));
        }
        let applied = sealed.progress.clone();
        builder.release_applied(&applied, now).unwrap();
    }
}

/// Scenario: A source's known minimum exceeds the Arrow-compatible batch ceiling.
/// Guarantees: Admission fails before appending or retaining any record.
#[test]
fn arrow_oversized_minimum_is_rejected_before_append() {
    let mut builder = BatchBuilder::new(&inputs(10, MAX_ARROW_BATCH_BYTES));
    assert_eq!(
        builder.preflight(
            cp::FileId::from_bytes([1; 16]),
            7,
            MAX_ARROW_BATCH_BYTES + 1,
            Instant::now(),
        ),
        Err(BatchError::RecordSize)
    );
    assert_eq!(builder.abort().records, 0);
}

/// Scenario: A source attempts an offset gap, overlap, regression or epoch change.
/// Guarantees: Rejection returns the exact frame, leaves prior progress untouched and makes admission terminal.
#[test]
fn invalid_progress_is_terminal_without_silent_merge() {
    for (offset, epoch) in [(0, 7), (1, 7), (3, 7), (2, 8)] {
        let mut builder = BatchBuilder::new(&inputs(10, 1024));
        let now = Instant::now();
        let _ = builder.offer(record(1, 0, "a"), now).unwrap();
        let mut bad = record(1, offset, "b");
        bad.epoch = epoch;
        let rejected = builder.offer(bad, now).unwrap_err();
        assert_eq!(rejected.error, BatchError::Progress);
        assert_eq!(rejected.record.frame.range().start, offset);
        assert_eq!(builder.count, 1);
        assert_eq!(builder.progress[0].new_committed_offset, 2);
        assert_eq!(builder.poll(now), Err(BatchError::Progress));
    }
}

/// Scenario: An oversized record or a second offered carry-over violates admission.
/// Guarantees: Neither output is discarded or accepted into unbounded storage.
#[test]
fn impossible_record_and_second_carry_over_are_rejected() {
    let now = Instant::now();
    let mut builder = BatchBuilder::new(&inputs(10, 300));
    let bad = builder
        .offer(record(1, 0, &"x".repeat(301)), now)
        .unwrap_err();
    assert_eq!(bad.error, BatchError::RecordSize);
    assert_eq!(builder.count, 0);
    let mut builder = BatchBuilder::new(&inputs(10, 300));
    let _ = builder.offer(record(1, 0, "0123456789"), now).unwrap();
    let _ = builder.offer(record(1, 11, &"x".repeat(60)), now).unwrap();
    let rejected = builder.offer(record(1, 72, "later"), now).unwrap_err();
    assert_eq!(rejected.error, BatchError::Stopped);
    assert_eq!(builder.carry.as_ref().unwrap().frame.range().start, 11);
    assert_eq!(builder.retained().unwrap().record_count, 1);
}

/// Scenario: A configuration allows more records than one WAL transaction's distinct-file limit.
/// Guarantees: Preflight seals at 4,096 files before any record from the next file is needed.
#[test]
fn distinct_file_limit_preflights_before_the_next_source_turn() {
    let mut builder = BatchBuilder::new(&inputs(5000, 1024 * 1024));
    let now = Instant::now();
    for file in 1..=MAX_DISTINCT_FILES {
        let _ = builder.offer(record(file as u128, 0, ""), now).unwrap();
    }
    let next = cp::FileId::from_bytes((MAX_DISTINCT_FILES as u128 + 1).to_be_bytes());
    assert_eq!(
        builder.preflight(next, 7, RECORD_OVERHEAD, now).unwrap(),
        Flow::Stop
    );
    let batch = builder.retained().unwrap();
    assert_eq!(batch.progress.len(), MAX_DISTINCT_FILES);
    assert_eq!(batch.record_count, MAX_DISTINCT_FILES);
    assert!(builder.carry.is_none());
}

/// Scenario: A configured batch reaches the maximum 65,535 records from one file.
/// Guarantees: The final ID is 65,534, the batch seals, and IDs never wrap.
#[test]
fn maximum_record_count_seals_without_id_wrap() {
    use arrow::array::UInt16Array;
    let mut builder = BatchBuilder::new(&inputs(65535, 16 * 1024 * 1024));
    let now = Instant::now();
    for offset in 0..65535 {
        let flow = builder.offer(record(1, offset, ""), now).unwrap();
        assert_eq!(
            flow,
            if offset == 65534 {
                Flow::Stop
            } else {
                Flow::Continue
            }
        );
    }
    let batch = builder.retained().unwrap();
    let logs = batch.records.get(ArrowPayloadType::Logs).unwrap();
    let ids = logs
        .column_by_name("id")
        .unwrap()
        .as_any()
        .downcast_ref::<UInt16Array>()
        .unwrap();
    assert_eq!(ids.value(65534), 65534);
    assert_eq!(batch.progress.len(), 1);
    assert_eq!(batch.progress[0].new_committed_offset, 65535);
}

/// Scenario: A nonfinal fragment is followed by its final terminal-unterminated fragment.
/// Guarantees: Fragment identity is stable, continuation follows the last included frame, and terminal evidence is exported only on the terminal frame.
#[test]
fn fragment_projection_and_resume_follow_owned_frames() {
    let mut config = config(10, 1024);
    config.framing.max_log_size_behavior = OversizeBehavior::Split;
    let inputs = config
        .compile(
            "g",
            "p",
            "filelog",
            Path::new(if cfg!(windows) { "C:\\" } else { "/" }),
        )
        .unwrap()
        .into_parts()
        .0;
    let mut builder = BatchBuilder::new(&inputs);
    let now = Instant::now();
    let mut first = record(1, 0, "abcd");
    let Frame::Line(f) = &mut first.frame else {
        unreachable!()
    };
    f.frame_range.end = 4;
    f.fragment = Some(LineFragment {
        record_start_offset: 0,
        index: 0,
        is_last: false,
    });
    f.continuation = Some(LineContinuation {
        record_start_offset: 0,
        next_fragment_index: 1,
    });
    f.ending = LineEnding::Split;
    reset_frontier_to_frame_end(&mut first);
    let _ = builder.offer(first, now).unwrap();
    assert!(matches!(
        builder.progress[0].new_framing_resume,
        cp::FramingResume::Continuation {
            record_start_offset: 0,
            record_end_offset: 0,
            next_fragment_index: 1,
        }
    ));
    let mut last = record(1, 4, "ef");
    let Frame::Line(f) = &mut last.frame else {
        unreachable!()
    };
    f.fragment = Some(LineFragment {
        record_start_offset: 0,
        index: 1,
        is_last: true,
    });
    f.ending = LineEnding::PermanentEof;
    let _ = builder.offer(last, now).unwrap();
    builder.seal().unwrap();
    let batch = builder.retained().unwrap();
    assert_eq!(
        batch.progress[0].new_framing_resume,
        cp::FramingResume::Clean
    );
    let request = decode(batch);
    let logs = &request.resource_logs[0].scope_logs[0].log_records;
    let attr = |index: usize, key: &str| {
        logs[index]
            .attributes
            .iter()
            .find(|kv| kv.key == key)
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| v.value.as_ref())
    };
    assert_eq!(attr(0, FRAGMENT_KEYS[0]), attr(1, FRAGMENT_KEYS[0]));
    assert_eq!(
        attr(0, FRAGMENT_KEYS[0]),
        Some(&Value::StringValue(
            "0426593a0a8e0e63bb7f6a8259836c5e240eeb3205fa9a8daefe644bfa37b402".into()
        ))
    );
    assert_eq!(attr(0, TERMINAL_KEY), None);
    assert_eq!(attr(1, TERMINAL_KEY), Some(&Value::BoolValue(true)));
}

/// Scenario: Shutdown abandons a retained batch and its one unsent carry-over.
/// Guarantees: The explicit report accounts for both records without releasing or inventing applied progress.
#[test]
fn shutdown_reports_uncommitted_carry_over() {
    let mut builder = BatchBuilder::new(&inputs(10, 300));
    let now = Instant::now();
    let _ = builder.offer(record(1, 0, "0123456789"), now).unwrap();
    let _ = builder.offer(record(1, 11, &"x".repeat(60)), now).unwrap();
    assert_eq!(
        builder.abort(),
        PendingCapture {
            records: 2,
            logical_bytes: 138 + 188
        }
    );
}

/// Scenario: A batch reaches its exact logical byte limit, or the next known minimum cannot fit.
/// Guarantees: Exact fits seal without a carry-over, and known overflow seals before source work.
#[test]
fn logical_byte_bound_uses_shared_sizing_at_both_admission_points() {
    let now = Instant::now();
    let mut builder = BatchBuilder::new(&inputs(10, 276));
    let a = record(1, 0, "0123456789");
    assert_eq!(a.logical_size().unwrap(), logical_size(10, 0).unwrap());
    assert_eq!(builder.offer(a, now).unwrap(), Flow::Continue);
    assert_eq!(
        builder.offer(record(1, 11, "0123456789"), now).unwrap(),
        Flow::Stop
    );
    assert!(builder.carry.is_none());
    assert_eq!(builder.retained().unwrap().logical_bytes, 276);
    let mut builder = BatchBuilder::new(&inputs(10, 276));
    let _ = builder.offer(record(1, 0, &"x".repeat(60)), now).unwrap();
    let next = cp::FileId::from_bytes(1u128.to_be_bytes());
    assert_eq!(
        builder.preflight(next, 7, RECORD_OVERHEAD, now).unwrap(),
        Flow::Stop
    );
    assert!(builder.carry.is_none());
}

/// Scenario: A multiline known-end continuation proposes an early final frame.
/// Guarantees: Internal fallback/decoding evidence survives projection, and a clean resume cannot be coalesced before the stored record end.
#[test]
fn multiline_known_end_rejects_early_clean_resume() {
    use super::super::multiline::{RecordContinuation, RecordFragment};
    let mut config = config(10, 1024);
    config.framing.max_log_size_behavior = OversizeBehavior::Split;
    let inputs = config
        .compile(
            "g",
            "p",
            "filelog",
            Path::new(if cfg!(windows) { "C:\\" } else { "/" }),
        )
        .unwrap()
        .into_parts()
        .0;
    let mut builder = BatchBuilder::new(&inputs);
    let now = Instant::now();
    let mut first = record(1, 0, "abcd");
    first.frame = Frame::Multiline(RecordFrame {
        body: LineBody::Text("abcd".into()),
        body_range: SourceRange { start: 0, end: 4 },
        frame_range: SourceRange { start: 0, end: 4 },
        ending: RecordEnding::ByteLimit,
        pattern_not_matched: true,
        fragment: Some(RecordFragment {
            record_start_offset: 0,
            index: 0,
            is_last: false,
        }),
        continuation: Some(RecordContinuation {
            record_start_offset: 0,
            record_end_offset: 10,
            next_fragment_index: 1,
        }),
        truncated: false,
        discarded_source_bytes: 0,
        malformed_units: 2,
    });
    reset_frontier_to_frame_end(&mut first);
    let _ = builder.offer(first, now).unwrap();
    assert_eq!(builder.provenance[0].malformed_units, 2);
    assert!(builder.provenance[0].pattern_not_matched);
    let mut last = record(1, 4, "ef");
    let Frame::Line(f) = &mut last.frame else {
        unreachable!()
    };
    f.fragment = Some(LineFragment {
        record_start_offset: 0,
        index: 1,
        is_last: true,
    });
    assert_eq!(
        builder.offer(last, now).unwrap_err().error,
        BatchError::Progress
    );
    assert!(matches!(
        builder.progress[0].new_framing_resume,
        cp::FramingResume::Continuation {
            record_end_offset: 10,
            ..
        }
    ));
}

/// Scenario: A multi-in-flight builder seals multiple batches from one file, drops payload on the second, and releases in order.
/// Guarantees: Eviction vetoes persist across all retained batches for the matching epoch, payload release drops records and provenance while keeping progress intact, and non-contiguous offers against the latest retained batch are rejected.
#[test]
fn multi_in_flight_retains_ordered_window_and_tracks_unresolved() {
    let mut cfg = config(1, 300);
    cfg.batch.max_in_flight = 3;
    let inputs = cfg
        .compile(
            "g",
            "p",
            "filelog",
            Path::new(if cfg!(windows) { "C:\\" } else { "/" }),
        )
        .unwrap()
        .into_parts()
        .0;
    let mut builder = BatchBuilder::new(&inputs);
    let now = Instant::now();
    let file_id = cp::FileId::from_bytes(1u128.to_be_bytes());

    assert_eq!(
        builder.offer(record(1, 0, "aaa"), now).unwrap(),
        Flow::Continue
    );
    assert_eq!(builder.retained_len(), 1);
    assert_eq!(
        builder.offer(record(1, 4, "bbb"), now).unwrap(),
        Flow::Continue
    );
    assert_eq!(builder.retained_len(), 2);
    assert_eq!(builder.offer(record(1, 8, "ccc"), now).unwrap(), Flow::Stop);
    assert_eq!(builder.retained_len(), 3);
    assert!(builder.is_full());
    assert!(builder.unresolved(file_id, 7));
    assert!(!builder.unresolved(file_id, 8));

    // Releasing Arrow records for an out-of-order Acked slot drops payload and provenance but keeps progress.
    builder.release_records(1);
    assert!(
        builder
            .retained_at(1)
            .unwrap()
            .records
            .get(ArrowPayloadType::Logs)
            .is_none()
    );
    assert!(builder.retained_at(1).unwrap().provenance.is_empty());
    assert_eq!(
        builder.retained_at(1).unwrap().progress[0].new_committed_offset,
        8
    );
    assert!(builder.unresolved(file_id, 7));

    // Release batch 0 -> batches 1 and 2 remain unresolved and window opens for a new batch.
    let p0 = builder.retained_at(0).unwrap().progress.clone();
    builder.release_applied(&p0, now).unwrap();
    assert_eq!(builder.retained_len(), 2);
    assert!(!builder.is_full());
    assert!(builder.unresolved(file_id, 7));

    // Non-contiguous offer against the latest retained batch is rejected.
    let bad = builder.offer(record(1, 10, "gap"), now).unwrap_err();
    assert_eq!(bad.error, BatchError::Progress);

    // Separate builder verifies full release clears unresolved only after the final batch.
    let mut builder = BatchBuilder::new(&inputs);
    assert_eq!(
        builder.offer(record(1, 0, "aaa"), now).unwrap(),
        Flow::Continue
    );
    assert_eq!(
        builder.offer(record(1, 4, "bbb"), now).unwrap(),
        Flow::Continue
    );
    let p0 = builder.retained_at(0).unwrap().progress.clone();
    let p1 = builder.retained_at(1).unwrap().progress.clone();
    builder.release_applied(&p0, now).unwrap();
    assert!(builder.unresolved(file_id, 7));
    builder.release_applied(&p1, now).unwrap();
    assert!(!builder.unresolved(file_id, 7));
}

/// Scenario: A multi-in-flight builder overflows `max_bytes` both while window capacity remains and when sealing fills the window, releases while an open batch is populated, and aborts with multiple retained batches plus carry-over.
/// Guarantees: Carry-over immediately seeds the next open batch while `!is_full()`, waits only when full and promotes on `release_applied`, releasing head does not clobber an active open batch, and `abort()` sums all retained batches plus carry-over.
#[test]
fn multi_in_flight_carry_over_open_release_and_abort() {
    let mut cfg = config(10, 300);
    cfg.batch.max_in_flight = 2;
    let inputs = cfg
        .compile(
            "g",
            "p",
            "filelog",
            Path::new(if cfg!(windows) { "C:\\" } else { "/" }),
        )
        .unwrap()
        .into_parts()
        .0;
    let mut builder = BatchBuilder::new(&inputs);
    let now = Instant::now();
    let file_id = cp::FileId::from_bytes(1u128.to_be_bytes());
    let big = "x".repeat(60);

    // Record 1 enters open batch; record 2 overflows max_bytes, sealing batch 0 and seeding
    // the next open batch immediately because window capacity (1 < 2) remains.
    assert_eq!(
        builder.offer(record(1, 0, "0123456789"), now).unwrap(),
        Flow::Continue
    );
    assert_eq!(
        builder.offer(record(1, 11, &big), now).unwrap(),
        Flow::Continue
    );
    assert_eq!(builder.retained_len(), 1);
    assert!(builder.carry.is_none());
    assert_eq!(builder.count, 1);
    assert_eq!(builder.progress[0].expected_committed_offset, 11);
    assert_eq!(builder.provenance.len(), 1);

    // Releasing batch 0 while count == 1 must preserve the active open batch's progress and provenance.
    let p0 = builder.retained_at(0).unwrap().progress.clone();
    builder.release_applied(&p0, now).unwrap();
    assert_eq!(builder.retained_len(), 0);
    assert_eq!(builder.count, 1);
    assert_eq!(builder.progress[0].expected_committed_offset, 11);
    assert_eq!(builder.provenance.len(), 1);

    // Seal batch 1 via preflight overflow while !is_full() -> returns Flow::Continue.
    let end1 = 11 + 61;
    assert_eq!(
        builder.preflight(file_id, 7, 250, now).unwrap(),
        Flow::Continue
    );
    assert_eq!(builder.retained_len(), 1);
    assert_eq!(builder.count, 0);

    // Populate open batch, then overflow into batch 2 which fills the 2-slot window so carry waits.
    assert_eq!(
        builder.offer(record(1, end1, "0123456789"), now).unwrap(),
        Flow::Continue
    );
    let end2 = end1 + 11;
    assert_eq!(
        builder.offer(record(1, end2, &big), now).unwrap(),
        Flow::Stop
    );
    assert_eq!(builder.retained_len(), 2);
    assert!(builder.is_full());
    assert!(builder.carry.is_some());

    // Release batch 1 -> waiting carry-over promotes into the next open batch.
    let p1 = builder.retained_at(0).unwrap().progress.clone();
    builder.release_applied(&p1, now).unwrap();
    assert_eq!(builder.retained_len(), 1);
    assert!(builder.carry.is_none());
    assert_eq!(builder.count, 1);
    assert_eq!(builder.progress[0].expected_committed_offset, end2);

    // Separate builder verifies abort() sums across all retained batches plus carry-over.
    let mut aborted = BatchBuilder::new(&inputs);
    let r0 = record(1, 0, "0123456789");
    let r1 = record(1, 11, &big);
    let r2 = record(1, 72, &big);
    let expected_bytes =
        r0.logical_size().unwrap() + r1.logical_size().unwrap() + r2.logical_size().unwrap();
    assert_eq!(aborted.offer(r0, now).unwrap(), Flow::Continue);
    assert_eq!(aborted.offer(r1, now).unwrap(), Flow::Continue);
    assert_eq!(aborted.offer(r2, now).unwrap(), Flow::Stop);
    assert_eq!(aborted.retained_len(), 2);
    assert!(aborted.carry.is_some());
    let pending = aborted.abort();
    assert_eq!(pending.records, 3);
    assert_eq!(pending.logical_bytes, expected_bytes);
}

/// Scenario: A retained batch exists for a file, and a later preflight or offer arrives with a mismatched epoch or framing continuation.
/// Guarantees: `retained_files` rejects epoch mismatches in both `preflight` and `offer` and rejects framing-resume mismatches in `offer` with `BatchError::Progress`.
#[test]
fn multi_in_flight_retained_files_rejects_epoch_and_resume_mismatches() {
    let mut cfg = config(1, 2048);
    cfg.framing.max_log_size_behavior = OversizeBehavior::Split;
    cfg.batch.max_in_flight = 3;
    let inputs = cfg
        .compile(
            "g",
            "p",
            "filelog",
            Path::new(if cfg!(windows) { "C:\\" } else { "/" }),
        )
        .unwrap()
        .into_parts()
        .0;
    let now = Instant::now();
    let file_id = cp::FileId::from_bytes(1u128.to_be_bytes());

    // Preflight rejects mismatched epoch against retained_files.
    let mut builder = BatchBuilder::new(&inputs);
    assert_eq!(
        builder.offer(record(1, 0, "aaa"), now).unwrap(),
        Flow::Continue
    );
    assert_eq!(
        builder.preflight(file_id, 8, RECORD_OVERHEAD, now),
        Err(BatchError::Progress)
    );

    // Offer rejects mismatched epoch against retained_files.
    let mut builder = BatchBuilder::new(&inputs);
    assert_eq!(
        builder.offer(record(1, 0, "aaa"), now).unwrap(),
        Flow::Continue
    );
    let mut wrong_epoch = record(1, 4, "bbb");
    wrong_epoch.epoch = 8;
    assert_eq!(
        builder.offer(wrong_epoch, now).unwrap_err().error,
        BatchError::Progress
    );

    // Offer rejects mismatched framing continuation against retained_files.
    let mut builder = BatchBuilder::new(&inputs);
    assert_eq!(
        builder.offer(record(1, 0, "aaa"), now).unwrap(),
        Flow::Continue
    );
    let mut wrong_resume = record(1, 4, "bbb");
    let Frame::Line(frame) = &mut wrong_resume.frame else {
        unreachable!()
    };
    frame.fragment = Some(LineFragment {
        record_start_offset: 0,
        index: 1,
        is_last: true,
    });
    assert_eq!(
        builder.offer(wrong_resume, now).unwrap_err().error,
        BatchError::Progress
    );
}

/// Scenario: A pluggable FormatReassembler emits a logical record longer than max_line_bytes without framing.multiline.
/// Guarantees: BatchBuilder admits records up to the reassembler's validated max_body_bytes rather than capping them at max_line_bytes.
#[test]
fn reassembler_without_multiline_admits_bodies_up_to_max_body_bytes() {
    use super::super::{
        multiline::{RecordCompletion, RecordStart, RecordStep},
        reassembly::{
            FormatReassembler, FormatReassemblerFactory, ReassemblyError, ReassemblyFailure,
        },
    };
    use std::sync::Arc;

    #[derive(Debug)]
    struct BoundFactory(usize);
    struct NoopReassembler;
    impl FormatReassembler for NoopReassembler {
        fn next(&mut self, _offset: u64, _input: &[u8]) -> Result<RecordStep, ReassemblyFailure> {
            Ok(RecordStep {
                consumed: 0,
                frame: None,
                advanced: false,
            })
        }
        fn complete_partial(
            &mut self,
            _reason: super::super::framer::PartialCompletion,
        ) -> Result<RecordCompletion, ReassemblyFailure> {
            Ok(RecordCompletion {
                frame: None,
                complete: true,
            })
        }
        fn pending_source_start(&self) -> Option<u64> {
            None
        }
        fn retained_capacity(&self) -> usize {
            0
        }
    }
    impl FormatReassemblerFactory for BoundFactory {
        fn profile(&self) -> cp::ReassemblerProfile {
            cp::ReassemblerProfile {
                id: "test-v1".into(),
                config_bytes: Vec::new(),
            }
        }
        fn payload_peak_bytes(&self) -> Result<usize, ReassemblyError> {
            Ok(1024)
        }
        fn max_body_bytes(&self) -> usize {
            self.0
        }
        fn create(
            &self,
            _start: RecordStart,
        ) -> Result<Box<dyn FormatReassembler>, ReassemblyError> {
            Ok(Box::new(NoopReassembler))
        }
    }

    let mut cfg = Config {
        include: vec!["logs/*.log".into()],
        ..Config::default()
    };
    cfg.framing.max_line_bytes = 64;
    cfg.framing.max_record_bytes = 256;
    let inputs = cfg
        .compile_with_reassembler(
            "g",
            "p",
            "filelog",
            Path::new(if cfg!(windows) { "C:\\" } else { "/" }),
            Some(Arc::new(BoundFactory(256))),
        )
        .unwrap()
        .into_parts()
        .0;
    let mut builder = BatchBuilder::new(&inputs);
    let body = "x".repeat(160);
    let len = body.len() as u64;
    let mut rec = record(1, 0, &body);
    rec.frame = Frame::Multiline(RecordFrame {
        body: LineBody::Text(body),
        body_range: SourceRange { start: 0, end: len },
        frame_range: SourceRange {
            start: 0,
            end: len + 1,
        },
        ending: RecordEnding::FormatComplete,
        pattern_not_matched: false,
        fragment: None,
        continuation: None,
        truncated: false,
        discarded_source_bytes: 0,
        malformed_units: 0,
    });
    assert_eq!(builder.offer(rec, Instant::now()).unwrap(), Flow::Continue);
}
