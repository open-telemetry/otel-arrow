// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::super::super::identity::{decision::Decision, lease::LeaseRegistry};
use super::*;

fn lifecycle_sink(
    s: &Scheduler<FakeIo>,
    now: Instant,
) -> batch::Batcher<impl Fn() -> Instant + use<>> {
    let mut config = super::super::super::config::Config {
        include: vec!["/logs/*.log".into()],
        ..Default::default()
    };
    config.limits.max_tracked_files = s.limits.readers as u64;
    config.limits.max_open_files = s.limits.descriptors as u64;
    config.framing.max_line_bytes = 128;
    config.framing.max_record_bytes = 128;
    config.framing.max_log_size_behavior = OversizeBehavior::Truncate;
    config.batch.max_bytes = 300;
    batcher_with_config(s, Rc::new(Cell::new(now)), config)
}

fn register(
    s: &Scheduler<FakeIo>,
    sink: &mut batch::Batcher<impl Fn() -> Instant>,
    key: ReaderKey,
) {
    let r = s.readers[key.0 as usize].as_ref().unwrap();
    sink.register(
        key,
        r.file_id,
        r.epoch,
        r.evidence.applied_offset,
        r.resume,
        &cp::AdvisoryPath::unavailable(),
    )
    .unwrap();
}

fn seed(lease: LeaseGuard, serial: u128) -> ReaderSeed {
    let file_id = cp::FileId::from_bytes(serial.to_le_bytes());
    ReaderSeed {
        decision: Decision::Resume(file_id),
        file_id,
        epoch: 7,
        offset: 0,
        resume: cp::FramingResume::Clean,
        frontier: cp::CommittedFrontierWindow::empty(),
        fingerprint: Vec::new(),
        lease,
    }
}

fn record(s: &Scheduler<FakeIo>, key: ReaderKey) -> cp::SnapshotRecord {
    let r = s.readers[key.0 as usize].as_ref().unwrap();
    cp::SnapshotRecord {
        file_id: r.file_id,
        file_epoch: r.epoch,
        committed_offset: r.window.end,
        committed_frontier_guard: r.window.guard(),
        fingerprint: Vec::new(),
        ignored_header_bytes: 0,
        locator: cp::Locator::PosixDevIno {
            dev: r.evidence.locator.device,
            ino: r.evidence.locator.inode,
        },
        framing_profile_version: 1,
        framing_profile_digest: [0; 32],
        framing_resume: cp::FramingResume::Clean,
        lifecycle_state: cp::LifecycleState::Active,
        quarantine_evidence: None,
        last_seen_time_unix_nano: 0,
        advisory_path: cp::AdvisoryPath::unavailable(),
    }
}

/// Scenario: A one-reader population repeatedly retires and admits different identities.
/// Guarantees: Scheduler and batch registration capacity are reusable, and the lease remains held until composition releases it.
#[test]
fn sequential_retirement_reuses_capacity_and_preserves_lease() {
    let now = Instant::now();
    let mut s = scheduler(&[b""], 8, 32, 1, 1, FramingConfig::Line(line()));
    let mut sink = lifecycle_sink(&s, now);
    s.retire(ReaderKey(0, 0), &mut sink)
        .unwrap()
        .release()
        .unwrap();
    let registry = Arc::new(LeaseRegistry::default());
    let owner = registry.owner("lifecycle", 1).unwrap();
    let locator = s.io.files[0].locator;
    for serial in 2..34 {
        let key = s
            .admit(seed(owner.acquire(locator).unwrap(), serial))
            .unwrap();
        register(&s, &mut sink, key);
        let turn = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
        assert!(matches!(turn.reason, Reason::Eof), "{turn:?}");
        let lease = s.retire(key, &mut sink).unwrap();
        assert_eq!(s.io.opens.get(), 0);
        assert_eq!(s.slots, 0);
        assert_eq!(s.next_deadline(permission(), &sink), None);
        assert!(owner.acquire(locator).is_err());
        lease.release().unwrap();
        assert!(registry.is_empty().unwrap());
        assert_eq!(s.readers.len(), 1);
        assert_eq!(s.free.len(), 1);
        assert!(matches!(
            s.turn(now, permission(), &mut sink, Waker::noop(), || false)
                .reason,
            Reason::Idle
        ));
    }
}

/// Scenario: Old controls and output arrive after a slot is reused by another identity.
/// Guarantees: Stale controls, metadata updates and late output cannot mutate, unregister or poison the replacement reader.
#[test]
fn stale_keys_cannot_affect_reused_reader() {
    let now = Instant::now();
    let mut s = scheduler(&[b""], 8, 32, 1, 1, FramingConfig::Line(line()));
    let mut sink = lifecycle_sink(&s, now);
    let old = ReaderKey(0, 0);
    let lease = s.retire(old, &mut sink).unwrap();
    let new = s.admit(seed(lease, 42)).unwrap();
    assert_ne!(new, old);
    register(&s, &mut sink, new);
    let current = record(&s, new);
    assert_eq!(s.pin(old), Err(LifecycleRefusal::UnknownReader));
    assert_eq!(s.unpin(old), Err(LifecycleRefusal::UnknownReader));
    assert_eq!(
        s.retire(old, &mut sink).unwrap_err(),
        LifecycleRefusal::UnknownReader
    );
    assert_eq!(s.observe_applied(old, &current), Err(Fault::SourceContract));
    assert!(
        sink.update_metadata(old, &cp::AdvisoryPath::unavailable())
            .is_err()
    );
    assert!(
        sink.unregister(old, current.file_id, 7, 0, cp::FramingResume::Clean)
            .is_err()
    );
    let mut other = scheduler(&[b"old\n"], 8, 32, 1, 1, FramingConfig::Line(line()));
    let mut collector = Sink::default();
    frames(&mut other, &mut collector, 1, now);
    let rejected = sink.offer(collector.frames.remove(0)).err().unwrap();
    assert_eq!(rejected.output.key, old);
    assert_eq!(body(&rejected.output), b"old");
    assert!(sink.failure().is_none());
    s.io.files[0].bytes.extend_from_slice(b"new\n");
    let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    sink.builder.seal().unwrap();
    assert_eq!(
        sink.builder.retained().unwrap().progress[0].file_id,
        current.file_id
    );
    assert_eq!(sink.builder.retained().unwrap().record_count, 1);
}

/// Scenario: A reader has clean framing but open or retained batch progress, followed by applied release.
/// Guarantees: Either component's veto leaves both registrations retryable, and retirement succeeds only after both are resolved.
#[test]
fn retirement_waits_for_open_retained_and_applied_progress() {
    let now = Instant::now();
    let mut s = scheduler(&[b"a\n"], 8, 32, 1, 1, FramingConfig::Line(line()));
    let mut sink = lifecycle_sink(&s, now);
    let key = ReaderKey(0, 0);
    for _ in 0..2 {
        let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    }
    let applied = record(&s, key);
    assert!(s.retire(key, &mut sink).is_err());
    assert!(
        sink.unregister(key, applied.file_id, 7, 2, cp::FramingResume::Clean)
            .is_err()
    );
    assert!(sink.unresolved(key, 7));
    // Simulate authority notification arriving before the batch's release.
    s.observe_applied(key, &applied).unwrap();
    assert_eq!(
        s.retire(key, &mut sink).unwrap_err(),
        LifecycleRefusal::Batch(super::super::super::batch::BatchError::Stopped)
    );
    sink.builder.seal().unwrap();
    assert!(s.retire(key, &mut sink).is_err());
    let progress = sink.builder.retained().unwrap().progress.clone();
    assert_eq!(sink.builder.retained().unwrap().record_count, 1);
    sink.builder.release_applied(&progress, now).unwrap();
    s.retire(key, &mut sink).unwrap().release().unwrap();
    assert_eq!(s.io.opens.get(), 0);
}

/// Scenario: One file fills a batch and a second file exists only in carry-over.
/// Guarantees: Retirement reaches the carry-over veto even with early applied evidence, and promotion keeps the veto until release.
#[test]
fn retirement_rejects_carry_over_through_promotion() {
    let now = Instant::now();
    let second_source = [vec![b'x'; 128], b"\n".to_vec()].concat();
    let mut s = scheduler(
        &[b"0123456789\n", &second_source],
        256,
        1024,
        2,
        2,
        FramingConfig::Line(line()),
    );
    let mut sink = lifecycle_sink(&s, now);
    let key = ReaderKey(1, 0);
    for _ in 0..2 {
        let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    }
    let applied = record(&s, key);
    let first = sink.builder.retained().unwrap().progress.clone();
    assert_eq!(first.len(), 1);
    assert_ne!(first[0].file_id, applied.file_id);
    assert_eq!(first[0].new_committed_offset, 11);
    assert_eq!(applied.committed_offset, 129);
    assert_eq!(
        s.retire(key, &mut sink).unwrap_err(),
        LifecycleRefusal::UnappliedProgress
    );
    // Inject early authority notification to isolate the batcher's independent veto.
    // This reader has no open/retained progress: only carry-over can block it.
    s.observe_applied(key, &applied).unwrap();
    assert_eq!(
        s.retire(key, &mut sink).unwrap_err(),
        LifecycleRefusal::Batch(super::super::super::batch::BatchError::Stopped)
    );
    sink.builder.release_applied(&first, now).unwrap();
    assert_eq!(
        s.retire(key, &mut sink).unwrap_err(),
        LifecycleRefusal::Batch(super::super::super::batch::BatchError::Stopped)
    );
    sink.builder.seal().unwrap();
    let second = sink.builder.retained().unwrap().progress.clone();
    assert_eq!(second[0].file_id, applied.file_id);
    assert_eq!(second[0].new_committed_offset, 129);
    assert_eq!(
        s.retire(key, &mut sink).unwrap_err(),
        LifecycleRefusal::Batch(super::super::super::batch::BatchError::Stopped)
    );
    sink.builder.release_applied(&second, now).unwrap();
    s.retire(key, &mut sink).unwrap().release().unwrap();
}

/// Scenario: Composition admits a reader but omits its batch registration.
/// Guarantees: The next source turn fails terminally before I/O instead of silently pausing forever.
#[test]
fn missing_batch_registration_fails_closed() {
    let now = Instant::now();
    let mut s = scheduler(&[b"new\n"], 32, 64, 1, 1, FramingConfig::Line(line()));
    let mut sink = lifecycle_sink(&s, now);
    let lease = s.retire(ReaderKey(0, 0), &mut sink).unwrap();
    let key = s.admit(seed(lease, 99)).unwrap();
    // Deliberately omit register for this live key.
    let turn = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert_eq!(turn.key, Some(key));
    assert!(matches!(turn.reason, Reason::Terminal(Fault::SinkRejected)));
    assert_eq!(
        sink.failure(),
        Some(&super::super::super::batch::BatchError::Progress)
    );
    assert_eq!(s.io.opens.get(), 0);
    assert_eq!(s.io.reads, 0);
    s.resume_sink();
    assert!(matches!(
        s.turn(now, permission(), &mut sink, Waker::noop(), || false)
            .reason,
        Reason::Terminal(Fault::SinkRejected)
    ));
}

/// Scenario: A reader reaches EOF holding an incomplete line or multiline record.
/// Guarantees: Retirement preserves input ownership and reservations, and completing the record remains possible.
#[test]
fn retirement_preserves_unfinished_framing() {
    for framing in [
        FramingConfig::Line(line()),
        FramingConfig::Multiline(
            MultilineConfig {
                line: line(),
                max_lines: 10,
                mode: GroupingMode::End,
            },
            BoundaryPattern::compile("END$", PatternMode::Text).unwrap(),
        ),
    ] {
        let now = Instant::now();
        let mut s = scheduler(&[b"unfinished"], 32, 64, 1, 1, framing);
        let mut sink = lifecycle_sink(&s, now);
        for _ in 0..2 {
            let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
        }
        assert_eq!(
            s.retire(ReaderKey(0, 0), &mut sink).unwrap_err(),
            LifecycleRefusal::Unfinished
        );
        assert_eq!(s.slots, 1);
        assert_eq!(s.io.opens.get(), 1);
        s.io.files[0].bytes.extend_from_slice(b"END\n");
        let at = s.next_deadline(permission(), &sink).unwrap();
        let _ = s.turn(at, permission(), &mut sink, Waker::noop(), || false);
        sink.builder.seal().unwrap();
        assert_eq!(sink.builder.retained().unwrap().record_count, 1);
        assert_eq!(
            sink.builder.retained().unwrap().progress[0].new_committed_offset,
            14
        );
    }
}

/// Scenario: A sink rejects an owned frame and the scheduler stops.
/// Guarantees: Retirement cannot discard the rejected body, its reservation or the matching batch registration.
#[test]
fn retirement_preserves_rejected_output() {
    let now = Instant::now();
    let mut s = scheduler(&[b"owned\n"], 32, 64, 1, 1, FramingConfig::Line(line()));
    let mut sink = lifecycle_sink(&s, now);
    let mut rejecting = Sink {
        reject: true,
        ..Default::default()
    };
    let turn = s.turn(now, permission(), &mut rejecting, Waker::noop(), || false);
    assert!(matches!(turn.reason, Reason::Terminal(Fault::SinkRejected)));
    assert_eq!(
        s.retire(ReaderKey(0, 0), &mut sink).unwrap_err(),
        LifecycleRefusal::RejectedOutput
    );
    assert_eq!(body(s.rejected.as_ref().unwrap()), b"owned");
    assert_eq!(s.slots, 1);
    assert_eq!(s.io.opens.get(), 1);
    assert!(
        sink.update_metadata(ReaderKey(0, 0), &cp::AdvisoryPath::unavailable())
            .is_ok()
    );
}

/// Scenario: An idle resident is pinned while a second file needs its descriptor.
/// Guarantees: Pinning vetoes eviction and retirement, and unpinning lets the waiting reader progress.
#[test]
fn pin_unpin_preserves_eviction_behavior() {
    let now = Instant::now();
    let mut s = scheduler(&[b"", b"peer\n"], 32, 64, 2, 1, FramingConfig::Line(line()));
    let mut sink = lifecycle_sink(&s, now);
    assert_eq!(s.pin(ReaderKey(0, 0)), Err(LifecycleRefusal::NotResident));
    let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    s.pin(ReaderKey(0, 0)).unwrap();
    assert_eq!(
        s.retire(ReaderKey(0, 0), &mut sink).unwrap_err(),
        LifecycleRefusal::Pinned
    );
    let turn = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert!(matches!(turn.reason, Reason::Descriptors), "{turn:?}");
    assert!(s.readers[0].as_ref().unwrap().handle.is_some());
    s.unpin(ReaderKey(0, 0)).unwrap();
    for _ in 0..8 {
        let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    }
    assert!(s.readers[0].as_ref().unwrap().handle.is_none());
    assert!(sink.unresolved(ReaderKey(1, 0), 7));
}

/// Scenario: An evicted reader reopens its path and exhausts its turn budget before checking the handle.
/// Guarantees: Pinning is refused while the handle is provisional; validation allows a pin on the original file and drops a replacement without granting a pin.
#[test]
fn pin_waits_for_reopened_handle_validation() {
    for replaced in [false, true] {
        let now = Instant::now();
        let mut s = scheduler(
            &[b"partial", b""],
            32,
            32,
            2,
            1,
            FramingConfig::Line(line()),
        );
        let mut sink = Sink::default();
        let key = ReaderKey(0, 0);
        let _ = tick(&mut s, &mut sink, now);
        let _ = tick(&mut s, &mut sink, now);
        assert_eq!(s.pin(key), Err(LifecycleRefusal::NotResident));
        if replaced {
            s.io.files[0].locator.inode += 10;
        }
        let at = s.next_deadline(permission(), &sink).unwrap();
        s.limits.steps = 2;
        for _ in 0..8 {
            let _ = tick(&mut s, &mut sink, at);
            if s.readers[0].as_ref().unwrap().handle.is_some() {
                break;
            }
        }
        assert_eq!(s.pin(key), Err(LifecycleRefusal::UnvalidatedHandle));
        s.limits.steps = 32;
        let turn = tick(&mut s, &mut sink, at);
        assert_eq!(turn.key, Some(key));
        if replaced {
            assert!(matches!(
                turn.reason,
                Reason::Transition(Transition::Replaced)
            ));
            assert_eq!(s.pin(key), Err(LifecycleRefusal::NotResident));
        } else {
            assert!(matches!(turn.reason, Reason::Eof));
            s.pin(key).unwrap();
        }
    }
}

/// Scenario: Source validation halts a clean reader before any source bytes are consumed.
/// Guarantees: Retirement releases its descriptor while preserving the lease for composition and allowing a peer to progress.
#[test]
fn clean_halted_reader_can_retire() {
    let now = Instant::now();
    let mut s = scheduler(&[b"", b"peer\n"], 32, 64, 1, 1, FramingConfig::Line(line()));
    let mut sink = lifecycle_sink(&s, now);
    s.io.files[0].locator.inode += 10;
    let turn = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert!(matches!(
        turn.reason,
        Reason::Transition(Transition::Replaced)
    ));
    let lease = s.retire(ReaderKey(0, 0), &mut sink).unwrap();
    assert_eq!(lease.locator().inode, 1);
    assert_eq!(s.io.opens.get(), 0);
    let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert!(sink.unresolved(ReaderKey(1, 0), 7));
    lease.release().unwrap();
}

/// Scenario: A slot reaches its final representable generation and retires.
/// Guarantees: Admission fails with the intact seed instead of wrapping to a stale key.
#[test]
fn generation_exhaustion_fails_closed() {
    let now = Instant::now();
    let mut s = scheduler(&[b""], 8, 32, 1, 1, FramingConfig::Line(line()));
    // Fault injection at the otherwise unreachable counter boundary.
    let key = ReaderKey(0, u64::MAX);
    s.readers[0].as_mut().unwrap().key = key;
    let mut sink = lifecycle_sink(&s, now);
    let lease = s.retire(key, &mut sink).unwrap();
    let refused = s.admit(seed(lease, 42)).unwrap_err();
    assert_eq!(refused.reason, SeedRefusal::Capacity);
    assert_eq!(
        refused.seed.file_id,
        cp::FileId::from_bytes(42u128.to_le_bytes())
    );
    assert!(s.free.is_empty());
    refused.seed.lease.release().unwrap();
}

/// Scenario: A pending or notified probe owner, or a deferred peer, retires and its slot is reused.
/// Guarantees: The old request never opens the new reader, discovery priority is released when appropriate, and remaining readers progress.
#[test]
fn retirement_cancels_probe_references_before_reuse() {
    for owner in [true, false] {
        for notified in [true, false] {
            let now = Instant::now();
            let mut s = scheduler(&[b"", b"peer\n"], 32, 32, 2, 2, FramingConfig::Line(line()));
            let mut sink = lifecycle_sink(&s, now);
            let budget = Arc::clone(&s.probe_budget);
            let mut held = Some(budget.try_reserve().unwrap());
            for _ in 0..2 {
                assert!(matches!(
                    s.turn(now, permission(), &mut sink, Waker::noop(), || false)
                        .reason,
                    Reason::Probe
                ));
            }
            if notified {
                drop(held.take());
                s.probe_available();
            }
            let old = ReaderKey(u64::from(!owner), 0);
            let lease = s.retire(old, &mut sink).unwrap();
            drop(held.take());
            if owner {
                assert!(budget.try_reserve().is_some());
            } else {
                assert!(budget.try_reserve().is_none());
            }
            let new = s.admit(seed(lease, 99)).unwrap();
            s.io.files[new.0 as usize].bytes = b"new\n".to_vec();
            register(&s, &mut sink, new);
            s.probe_available();
            for _ in 0..12 {
                let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
            }
            assert!(sink.unresolved(new, 7));
            if owner {
                assert!(sink.unresolved(ReaderKey(1, 0), 7));
            }
            assert!(budget.try_reserve().is_some());
            sink.builder.seal().unwrap();
            assert_eq!(
                sink.builder.retained().unwrap().record_count,
                if owner { 2 } else { 1 }
            );
        }
    }
}

/// Scenario: A clean reader retires during a yielded descriptor-selection walk with a partial-slot grant.
/// Guarantees: Its grant and selection are removed before reuse, without evicting the pinned peer or starving the replacement.
#[test]
fn retirement_cancels_selection_and_releases_grant() {
    let now = Instant::now();
    let mut s = scheduler(&[b"", b"new\n"], 32, 32, 2, 1, FramingConfig::Line(line()));
    let mut sink = lifecycle_sink(&s, now);
    let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    s.pin(ReaderKey(0, 0)).unwrap();
    s.limits.steps = 2;
    let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert!(s.selecting.is_some());
    assert_eq!(s.slots, 1);
    let lease = s.retire(ReaderKey(1, 0), &mut sink).unwrap();
    assert_eq!(s.slots, 0);
    let new = s.admit(seed(lease, 99)).unwrap();
    register(&s, &mut sink, new);
    s.unpin(ReaderKey(0, 0)).unwrap();
    for _ in 0..16 {
        let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    }
    assert!(sink.unresolved(new, 7));
    assert_eq!(s.io.opens.get(), 1);
}

/// Scenario: A reader awaiting partial capacity retires while a peer retains an unfinished line.
/// Guarantees: Reuse cannot leave duplicate FIFO entries or steal the peer's reservation, and both readers subsequently produce output.
#[test]
fn retirement_removes_capacity_waiter_before_reuse() {
    let now = Instant::now();
    let mut s = scheduler(
        &[b"unfinished", b"new\n"],
        32,
        32,
        1,
        1,
        FramingConfig::Line(line()),
    );
    let mut sink = lifecycle_sink(&s, now);
    let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert!(matches!(
        s.turn(now, permission(), &mut sink, Waker::noop(), || false)
            .reason,
        Reason::Capacity
    ));
    let lease = s.retire(ReaderKey(1, 0), &mut sink).unwrap();
    assert_eq!(s.slots, 1);
    let new = s.admit(seed(lease, 99)).unwrap();
    register(&s, &mut sink, new);
    s.io.files[0].bytes.extend_from_slice(b"\n");
    for _ in 0..24 {
        let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    }
    // Descriptor pressure may have sealed the peer's batch. Apply it before resuming.
    if let Some(batch) = sink.builder.retained() {
        let progress = batch.progress.clone();
        sink.builder.release_applied(&progress, now).unwrap();
        s.resume_sink();
    }
    for _ in 0..24 {
        let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    }
    assert!(sink.unresolved(new, 7));
    assert!(sink.failure().is_none());
}

/// Scenario: Batcher registration disagrees with an otherwise eligible scheduler reader.
/// Guarantees: Failed retirement retains the descriptor, deadline and lease, and succeeds after the registration is corrected.
#[test]
fn retirement_batch_refusal_is_atomic_and_retryable() {
    let now = Instant::now();
    let mut s = scheduler(&[b""], 8, 32, 1, 1, FramingConfig::Line(line()));
    let mut sink = lifecycle_sink(&s, now);
    let key = ReaderKey(0, 0);
    let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    let original = s.readers[0].as_ref().unwrap().file_id;
    // Inject a composition registration mismatch without changing resource state.
    s.readers[0].as_mut().unwrap().file_id = cp::FileId::from_bytes([42; 16]);
    let deadline = s.next_deadline(permission(), &sink);
    assert!(matches!(
        s.retire(key, &mut sink),
        Err(LifecycleRefusal::Batch(_))
    ));
    assert_eq!(s.io.opens.get(), 1);
    assert_eq!(s.next_deadline(permission(), &sink), deadline);
    assert!(s.free.is_empty());
    assert!(
        sink.update_metadata(key, &cp::AdvisoryPath::unavailable())
            .is_ok()
    );
    s.readers[0].as_mut().unwrap().file_id = original;
    s.retire(key, &mut sink).unwrap().release().unwrap();
    assert_eq!(s.io.opens.get(), 0);
    assert_eq!(s.next_deadline(permission(), &sink), None);
}

/// Scenario: Recovery admits a continuation before any partial framer is allocated.
/// Guarantees: Empty allocation state is not mistaken for completed input, and retirement preserves both registrations.
#[test]
fn retirement_rejects_unstarted_continuation_recovery() {
    let now = Instant::now();
    let mut s = scheduler(&[b"abcdef\n"], 8, 32, 1, 1, FramingConfig::Line(line()));
    let mut sink = lifecycle_sink(&s, now);
    let lease = s.retire(ReaderKey(0, 0), &mut sink).unwrap();
    let mut recovery = seed(lease, 99);
    recovery.offset = 4;
    recovery.frontier = cp::CommittedFrontierWindow::new(4, b"abcd").unwrap();
    recovery.resume = cp::FramingResume::Continuation {
        record_start_offset: 0,
        record_end_offset: 0,
        next_fragment_index: 1,
    };
    let key = s.admit(recovery).unwrap();
    register(&s, &mut sink, key);
    assert_eq!(s.slots, 0);
    assert_eq!(
        s.retire(key, &mut sink).unwrap_err(),
        LifecycleRefusal::Unfinished
    );
    assert!(
        sink.update_metadata(key, &cp::AdvisoryPath::unavailable())
            .is_ok()
    );
    assert!(s.free.is_empty());
}

/// Scenario: A descriptor-blocked reader retires while its peer remains pinned.
/// Guarantees: Resource notifications cannot resurrect the old key, and the replacement progresses after unpinning.
#[test]
fn retirement_removes_descriptor_blocked_reader() {
    let now = Instant::now();
    let mut s = scheduler(&[b"", b"new\n"], 32, 32, 2, 1, FramingConfig::Line(line()));
    let mut sink = lifecycle_sink(&s, now);
    let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    s.pin(ReaderKey(0, 0)).unwrap();
    assert!(matches!(
        s.turn(now, permission(), &mut sink, Waker::noop(), || false)
            .reason,
        Reason::Descriptors
    ));
    let lease = s.retire(ReaderKey(1, 0), &mut sink).unwrap();
    let new = s.admit(seed(lease, 99)).unwrap();
    register(&s, &mut sink, new);
    s.unpin(ReaderKey(0, 0)).unwrap();
    for _ in 0..8 {
        let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    }
    sink.builder.seal().unwrap();
    assert_eq!(sink.builder.retained().unwrap().record_count, 1);
    assert_eq!(
        sink.builder.retained().unwrap().progress[0].file_id,
        cp::FileId::from_bytes(99u128.to_le_bytes())
    );
    assert!(sink.failure().is_none());
}

/// Scenario: Repeated unpin calls target an already-unpinned resident while eviction yields behind pinned readers.
/// Guarantees: Redundant calls preserve the scan cursor so the waiting reader reaches an eligible victim and emits output.
#[test]
fn redundant_unpin_preserves_yielded_eviction_progress() {
    let now = Instant::now();
    let mut s = scheduler(
        &[b"", b"", b"", b"new\n"],
        32,
        64,
        4,
        3,
        FramingConfig::Line(line()),
    );
    let mut sink = Sink::default();
    for _ in 0..3 {
        assert!(matches!(tick(&mut s, &mut sink, now).reason, Reason::Eof));
    }
    s.pin(ReaderKey(0, 0)).unwrap();
    s.pin(ReaderKey(1, 0)).unwrap();
    s.limits.steps = 2;
    let turn = tick(&mut s, &mut sink, now);
    assert!(matches!(turn.reason, Reason::Progress));
    let selection = s.selecting.expect("eviction walk yielded");
    assert_eq!(selection.0, 3);
    assert!(selection.1.is_some());
    s.unpin(ReaderKey(2, 0)).unwrap();
    assert_eq!(s.selecting, Some(selection));
    for _ in 0..32 {
        s.unpin(ReaderKey(2, 0)).unwrap();
        let _ = tick(&mut s, &mut sink, now);
        if !sink.frames.is_empty() {
            break;
        }
    }
    assert_eq!(sink.frames.len(), 1);
    assert_eq!(sink.frames[0].key, ReaderKey(3, 0));
    assert_eq!(body(&sink.frames[0]), b"new");
    assert!(s.readers[0].as_ref().unwrap().handle.is_some());
    assert!(s.readers[1].as_ref().unwrap().handle.is_some());
    assert!(s.readers[2].as_ref().unwrap().handle.is_none());
}

/// Scenario: A descriptor scan yields after the oldest pinned resident, then a resident is unpinned.
/// Guarantees: Pin changes ahead of the cursor cannot starve the waiter, and the resident at the cursor is reconsidered if unpinned.
#[test]
fn unpin_during_eviction_reaches_the_newly_eligible_resident() {
    for victim in [2, 0] {
        let now = Instant::now();
        let mut s = scheduler(
            &[b"", b"", b"", b"new\n"],
            32,
            64,
            4,
            3,
            FramingConfig::Line(line()),
        );
        let mut sink = Sink::default();
        for id in 0..3 {
            assert!(matches!(tick(&mut s, &mut sink, now).reason, Reason::Eof));
            s.pin(ReaderKey(id, 0)).unwrap();
        }
        s.limits.steps = 2;
        let _ = tick(&mut s, &mut sink, now);
        assert!(matches!(s.selecting, Some((3, Some((_, 0))))));
        let key = ReaderKey(victim as u64, 0);
        s.unpin(key).unwrap();
        for _ in 0..32 {
            let _ = tick(&mut s, &mut sink, now);
            if !sink.frames.is_empty() {
                break;
            }
            if victim == 2 && s.readers[victim].as_ref().unwrap().handle.is_some() {
                s.pin(key).unwrap();
                s.unpin(key).unwrap();
            }
        }
        assert_eq!(sink.frames.len(), 1);
        assert_eq!(sink.frames[0].key, ReaderKey(3, 0));
        assert_eq!(body(&sink.frames[0]), b"new");
        for id in 0..3 {
            assert_eq!(
                s.readers[id].as_ref().unwrap().handle.is_some(),
                id != victim
            );
        }
    }
}

/// Scenario: A rotated reader hits EOF with an unterminated trailing line.
/// Guarantees: `complete_permanent_eof` flushes the trailing line, and after applied progress `retire` frees the slot and handle.
#[test]
fn complete_permanent_eof_flushes_unterminated_line_and_allows_retire() {
    let now = Instant::now();
    let mut s = scheduler(
        &[b"first\ntrailing"],
        64,
        64,
        1,
        1,
        FramingConfig::Line(line()),
    );
    let mut sink = lifecycle_sink(&s, now);
    let key = ReaderKey(0, 0);
    let mut reached_eof = false;
    for _ in 0..16 {
        let turn = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
        assert!(
            matches!(turn.reason, Reason::Progress | Reason::Eof),
            "unexpected turn before EOF: {:?}",
            turn.reason
        );
        if matches!(turn.reason, Reason::Eof) {
            reached_eof = true;
            break;
        }
    }
    assert!(reached_eof, "reader should reach EOF within bounded turns");
    assert!(s.complete_permanent_eof(key, &mut sink).unwrap());
    // With `lifecycle_sink`'s 300-byte batch cap, the flushed unterminated line
    // triggers carry-over after `"first\n"` (offset 6). Release both batches.
    sink.builder.seal().unwrap();
    let first = sink.builder.retained().unwrap().progress.clone();
    assert_eq!(sink.builder.retained().unwrap().record_count, 1);
    assert_eq!(first[0].new_committed_offset, 6);
    sink.builder.release_applied(&first, now).unwrap();

    sink.builder.seal().unwrap();
    let second = sink.builder.retained().unwrap().progress.clone();
    assert_eq!(sink.builder.retained().unwrap().record_count, 1);
    assert_eq!(second[0].new_committed_offset, 14);
    sink.builder.release_applied(&second, now).unwrap();

    let applied = record(&s, key);
    s.observe_applied(key, &applied).unwrap();
    s.retire(key, &mut sink).unwrap().release().unwrap();
    assert_eq!(s.slots, 0);
    assert_eq!(s.io.opens.get(), 0);
}

/// Scenario: A reader parked on its EOF reprobe timer is woken explicitly when rotation begins.
/// Guarantees: `wake_reader` moves the reader back to `ready` immediately and delivers newly appended bytes before the timer expires.
#[test]
fn wake_reader_moves_parked_reader_to_ready_immediately() {
    let now = Instant::now();
    let mut s = scheduler(&[b"one\n"], 64, 64, 1, 1, FramingConfig::Line(line()));
    let mut sink = Sink::default();
    park_at_eof(&mut s, &mut sink, 1, now);
    assert_eq!(sink.frames.len(), 1);
    s.io.files[0].bytes.extend_from_slice(b"trailing\n");
    // Without waking, the reader would remain idle until `eof_interval`.
    assert!(matches!(
        s.turn(now, permission(), &mut sink, Waker::noop(), || false)
            .reason,
        Reason::Idle
    ));
    s.wake_reader(ReaderKey(0, 0));
    frames(&mut s, &mut sink, 2, now);
    assert_eq!(body(&sink.frames[1]), b"trailing");
}

/// Scenario: A file shrinks while speculative unterminated bytes remain buffered after an applied line.
/// Guarantees: `discard_for_reset` drops speculative partial state, returns the lease and resident handle, and allows re-admission on the next generation.
#[test]
fn discard_for_reset_discards_speculative_partial_and_returns_handle() {
    let now = Instant::now();
    let mut s = scheduler(
        &[b"ok\nspeculative"],
        64,
        64,
        1,
        1,
        FramingConfig::Line(line()),
    );
    let mut sink = lifecycle_sink(&s, now);
    let key = ReaderKey(0, 0);
    let mut reached_eof = false;
    for _ in 0..16 {
        let turn = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
        assert!(
            matches!(turn.reason, Reason::Progress | Reason::Eof),
            "unexpected turn before EOF: {:?}",
            turn.reason
        );
        if matches!(turn.reason, Reason::Eof) {
            reached_eof = true;
            break;
        }
    }
    assert!(reached_eof, "reader should reach EOF within bounded turns");
    sink.builder.seal().unwrap();
    let progress = sink.builder.retained().unwrap().progress.clone();
    assert_eq!(progress[0].new_committed_offset, 3);
    sink.builder.release_applied(&progress, now).unwrap();
    let mut applied = record(&s, key);
    applied.committed_offset = 3;
    applied.committed_frontier_guard =
        CommittedFrontierGuard::compute(3, b"ok\n").expect("frontier guard");
    s.observe_applied(key, &applied).unwrap();

    // Truncate below the uncommitted frontier so the next reprobe halts with `Shrunk`.
    s.io.files[0].bytes.clear();
    let next = s.next_deadline(permission(), &sink).unwrap();
    let turn = s.turn(next, permission(), &mut sink, Waker::noop(), || false);
    assert!(matches!(
        turn.reason,
        Reason::Transition(Transition::Shrunk)
    ));

    // `retire` refuses because speculative bytes exist, whereas `discard_for_reset` succeeds.
    assert_eq!(
        s.retire(key, &mut sink).unwrap_err(),
        LifecycleRefusal::Unfinished
    );
    let discarded = s
        .discard_for_reset(key, &mut sink, cp::FramingResume::Clean)
        .unwrap();
    assert!(discarded.handle.is_some());
    drop(discarded.handle);
    assert_eq!(s.slots, 0);
    let next_key = s.admit(seed(discarded.lease, 99)).unwrap();
    assert_ne!(next_key, key);
}

/// Scenario: Multiline start-pattern and end-pattern readers reach permanent EOF while the sink returns `Flow::Stop`.
/// Guarantees: `complete_permanent_eof` pauses and resumes cleanly across `Flow::Stop`, latches `sink_stopped` even when `complete` is true on the final frame, and releases partial slots once complete.
#[test]
fn complete_permanent_eof_flushes_multiline_and_handles_flow_stop() {
    let now = Instant::now();
    let start_cfg = FramingConfig::Multiline(
        MultilineConfig {
            line: line(),
            max_lines: 16,
            mode: GroupingMode::Start,
        },
        BoundaryPattern::compile("^START", PatternMode::Text).unwrap(),
    );
    let mut s = scheduler(&[b"START one\ncont\nSTART two"], 64, 64, 1, 1, start_cfg);
    let mut sink = Sink::default();
    let key = ReaderKey(0, 0);
    park_at_eof(&mut s, &mut sink, 1, now);
    assert!(sink.frames.is_empty());

    // Stop the sink on the first frame so `complete_permanent_eof` yields `Ok(false)`.
    sink.stop_at = Some(1);
    assert!(!s.complete_permanent_eof(key, &mut sink).unwrap());
    assert!(s.sink_stopped);
    assert_eq!(sink.frames.len(), 1);
    assert_eq!(body(&sink.frames[0]), b"START one\ncont");

    // Calling again while still blocked stays paused without re-emitting.
    assert!(!s.complete_permanent_eof(key, &mut sink).unwrap());
    assert_eq!(sink.frames.len(), 1);

    // Resuming emits the unterminated second record and yields `Ok(false)` on the next `Flow::Stop`.
    sink.blocked = false;
    sink.stop_at = Some(2);
    s.resume_sink();
    assert!(!s.complete_permanent_eof(key, &mut sink).unwrap());
    assert!(s.sink_stopped);
    assert_eq!(sink.frames.len(), 2);
    assert_eq!(body(&sink.frames[1]), b"START two");

    // Resuming once more observes completion and releases the partial slot.
    sink.blocked = false;
    sink.stop_at = None;
    s.resume_sink();
    assert!(s.complete_permanent_eof(key, &mut sink).unwrap());
    assert_eq!(s.slots, 0);

    // End-pattern buffered complete lines flush in one step (`complete == true`); `Flow::Stop` must still latch `sink_stopped`.
    let end_cfg = FramingConfig::Multiline(
        MultilineConfig {
            line: line(),
            max_lines: 16,
            mode: GroupingMode::End,
        },
        BoundaryPattern::compile("END$", PatternMode::Text).unwrap(),
    );
    let mut s_end = scheduler(&[b"part1\npart2\n"], 64, 64, 1, 1, end_cfg);
    let mut sink_end = Sink {
        stop_at: Some(1),
        ..Sink::default()
    };
    park_at_eof(&mut s_end, &mut sink_end, 1, now);
    assert!(sink_end.frames.is_empty());
    assert!(s_end.complete_permanent_eof(key, &mut sink_end).unwrap());
    assert!(s_end.sink_stopped);
    assert_eq!(s_end.slots, 0);
    assert_eq!(sink_end.frames.len(), 1);
    assert_eq!(body(&sink_end.frames[0]), b"part1\npart2");
}

/// Scenario: `complete_permanent_eof` encounters decode errors, sink rejection, failed sinks, terminal state, or unknown keys.
/// Guarantees: every error path reports the right `Reason`, halts or marks terminal state as required, and refuses further terminal framing.
#[test]
fn complete_permanent_eof_guards_errors_and_terminal_state() {
    let now = Instant::now();
    let key = ReaderKey(0, 0);

    // Incomplete UTF-8 sequence at EOF fails under `OnDecodeError::Fail` and halts the reader.
    let mut strict = line();
    strict.on_decode_error = OnDecodeError::Fail;
    let mut s_decode = scheduler(
        &[b"ok\n\xe2\x82"],
        64,
        64,
        1,
        1,
        FramingConfig::Line(strict),
    );
    let mut sink_decode = Sink::default();
    park_at_eof(&mut s_decode, &mut sink_decode, 1, now);
    assert_eq!(sink_decode.frames.len(), 1);
    assert!(matches!(
        s_decode.complete_permanent_eof(key, &mut sink_decode),
        Err(Reason::Framing(_))
    ));
    assert!(matches!(
        s_decode.readers[0].as_ref().unwrap().read_state,
        ReadState::Halted
    ));

    // Unknown reader key reports `SourceContract` without mutating valid readers.
    assert!(matches!(
        s_decode.complete_permanent_eof(ReaderKey(99, 0), &mut sink_decode),
        Err(Reason::Terminal(Fault::SourceContract))
    ));

    // Sink rejection retains the rejected output, stops the sink, and latches terminal fault.
    let mut s_reject = scheduler(&[b"tail"], 64, 64, 1, 1, FramingConfig::Line(line()));
    let mut sink_reject = Sink::default();
    park_at_eof(&mut s_reject, &mut sink_reject, 1, now);
    sink_reject.reject = true;
    assert!(matches!(
        s_reject.complete_permanent_eof(key, &mut sink_reject),
        Err(Reason::Terminal(Fault::SinkRejected))
    ));
    assert!(s_reject.rejected.is_some());
    assert!(s_reject.sink_stopped);
    assert!(matches!(
        s_reject.complete_permanent_eof(key, &mut sink_reject),
        Err(Reason::Terminal(Fault::SinkRejected))
    ));

    // A sink reporting `failed()` on `preflight` latches `Fault::SinkRejected`.
    let mut s_preflight_fail = scheduler(&[b"tail"], 64, 64, 1, 1, FramingConfig::Line(line()));
    let mut sink_preflight_fail = Sink::default();
    park_at_eof(&mut s_preflight_fail, &mut sink_preflight_fail, 1, now);
    sink_preflight_fail.failed = true;
    assert!(matches!(
        s_preflight_fail.complete_permanent_eof(key, &mut sink_preflight_fail),
        Err(Reason::Terminal(Fault::SinkRejected))
    ));

    // A sink reporting `failed()` after `offer` also latches `Fault::SinkRejected`.
    let mut s_offer_fail = scheduler(&[b"tail"], 64, 64, 1, 1, FramingConfig::Line(line()));
    let mut sink_offer_fail = Sink::default();
    park_at_eof(&mut s_offer_fail, &mut sink_offer_fail, 1, now);
    sink_offer_fail.fail_on_offer = true;
    assert!(matches!(
        s_offer_fail.complete_permanent_eof(key, &mut sink_offer_fail),
        Err(Reason::Terminal(Fault::SinkRejected))
    ));
}

/// Scenario: `wake_reader` is invoked for an already-ready reader, a stale/unknown key, and a halted reader.
/// Guarantees: `wake_reader` never duplicates ready entries or wakes halted/unknown readers.
#[test]
fn wake_reader_ignores_ready_halted_and_stale_keys() {
    let now = Instant::now();
    let mut s = scheduler(&[b"one\n"], 64, 64, 1, 1, FramingConfig::Line(line()));
    let key = ReaderKey(0, 0);
    assert_eq!(s.ready.len(), 1);
    s.wake_reader(key);
    assert_eq!(s.ready.len(), 1);

    s.wake_reader(ReaderKey(0, 99));
    s.wake_reader(ReaderKey(99, 0));
    assert_eq!(s.ready.len(), 1);

    let mut sink = Sink::default();
    park_at_eof(&mut s, &mut sink, 1, now);
    s.io.files[0].bytes.clear();
    let next = s.next_deadline(permission(), &sink).unwrap();
    let turn = s.turn(next, permission(), &mut sink, Waker::noop(), || false);
    assert!(matches!(
        turn.reason,
        Reason::Transition(Transition::Shrunk)
    ));
    assert!(matches!(
        s.readers[0].as_ref().unwrap().read_state,
        ReadState::Halted
    ));
    s.wake_reader(key);
    assert!(s.ready.is_empty());
    assert!(matches!(
        s.turn(next, permission(), &mut sink, Waker::noop(), || false)
            .reason,
        Reason::Idle
    ));
}

/// Scenario: `halt_for_finalization` freezes a validated resident reader at permanent EOF while retaining its handle and partial state for terminal framing.
/// Guarantees: subsequent turns do not read newly appended post-cutoff bytes, `complete_permanent_eof` still flushes the buffered partial line, and unvalidated/non-resident keys are refused.
#[test]
fn halt_for_finalization_freezes_reader_and_allows_terminal_framing() {
    let now = Instant::now();
    let mut s = scheduler(&[b"tail"], 64, 64, 1, 1, FramingConfig::Line(line()));
    let mut sink = lifecycle_sink(&s, now);
    let key = ReaderKey(0, 0);
    assert_eq!(
        s.halt_for_finalization(key),
        Err(LifecycleRefusal::NotResident)
    );
    let mut reached_eof = false;
    for _ in 0..16 {
        let turn = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
        if matches!(turn.reason, Reason::Eof) {
            reached_eof = true;
            break;
        }
    }
    assert!(reached_eof);
    s.pin(key).unwrap();
    s.halt_for_finalization(key).unwrap();
    assert!(s.deadlines.is_empty());
    assert!(s.ready.is_empty());
    s.io.files[0].bytes.extend_from_slice(b"-post-cutoff\n");
    let later = now + Duration::from_secs(60);
    assert!(matches!(
        s.turn(later, permission(), &mut sink, Waker::noop(), || false)
            .reason,
        Reason::Idle
    ));
    assert!(s.complete_permanent_eof(key, &mut sink).unwrap());
    sink.builder.seal().unwrap();
    let batch = sink.builder.retained().unwrap();
    assert_eq!(batch.record_count, 1);
    assert_eq!(batch.progress[0].new_committed_offset, 4);
    let progress = batch.progress.clone();
    sink.builder.release_applied(&progress, later).unwrap();
    let applied = record(&s, key);
    s.observe_applied(key, &applied).unwrap();
    s.unpin(key).unwrap();
    s.retire(key, &mut sink).unwrap().release().unwrap();
}

/// Scenario: A reader in `Continuation` split framing is truncated, and `discard_for_reset` is also tested against pinned, unknown, unresolved, and stopped/rejected states.
/// Guarantees: `discard_for_reset` drops continuation state for the matching applied resume and refuses pinned, unknown, unresolved, or stopped readers.
#[test]
fn discard_for_reset_supports_continuation_and_enforces_refusals() {
    let now = Instant::now();
    let mut split_line = line();
    split_line.max_line_bytes = 8;
    split_line.max_record_bytes = 8;
    split_line.oversize = OversizeBehavior::Split;
    let mut s = scheduler(
        &[b"0123456789abcdef"],
        64,
        64,
        1,
        1,
        FramingConfig::Line(split_line),
    );
    let mut config = super::super::super::config::Config {
        include: vec!["/logs/*.log".into()],
        ..Default::default()
    };
    config.limits.max_tracked_files = 1;
    config.limits.max_open_files = 1;
    config.framing.max_line_bytes = 8;
    config.framing.max_record_bytes = 8;
    config.framing.max_log_size_behavior = OversizeBehavior::Split;
    config.batch.max_bytes = 4096;
    let mut sink = batcher_with_config(&s, Rc::new(Cell::new(now)), config);
    let key = ReaderKey(0, 0);

    let mut reached_eof = false;
    for _ in 0..16 {
        let turn = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
        if matches!(turn.reason, Reason::Eof) {
            reached_eof = true;
            break;
        }
    }
    assert!(reached_eof);
    // Unresolved progress in the batch must refuse `discard_for_reset`.
    assert!(matches!(
        s.discard_for_reset(key, &mut sink, cp::FramingResume::Clean),
        Err(LifecycleRefusal::Batch(_))
    ));

    // Seal and release the split fragments so applied resume is `Continuation`.
    sink.builder.seal().unwrap();
    let progress = sink.builder.retained().unwrap().progress.clone();
    let applied_resume = progress[0].new_framing_resume;
    assert!(matches!(
        applied_resume,
        cp::FramingResume::Continuation { .. }
    ));
    let committed_offset = progress[0].new_committed_offset;
    sink.builder.release_applied(&progress, now).unwrap();
    let mut applied = record(&s, key);
    applied.committed_offset = committed_offset;
    applied.committed_frontier_guard = CommittedFrontierGuard::compute(
        committed_offset,
        &b"0123456789abcdef"[..committed_offset as usize],
    )
    .expect("frontier guard");
    applied.framing_resume = applied_resume;
    s.observe_applied(key, &applied).unwrap();

    // Unknown key and pinned reader must both be refused.
    assert!(matches!(
        s.discard_for_reset(ReaderKey(9, 0), &mut sink, applied_resume),
        Err(LifecycleRefusal::UnknownReader)
    ));
    s.pin(key).unwrap();
    assert!(matches!(
        s.discard_for_reset(key, &mut sink, applied_resume),
        Err(LifecycleRefusal::Pinned)
    ));
    s.unpin(key).unwrap();

    // Unpinned with resolved progress succeeds even with `Continuation` and releases slot/handle.
    let discarded = s.discard_for_reset(key, &mut sink, applied_resume).unwrap();
    assert!(discarded.handle.is_some());
    drop(discarded.handle);
    discarded.lease.release().unwrap();
    assert_eq!(s.slots, 0);

    // Terminal / rejected scheduler refuses `discard_for_reset`.
    let mut s_term = scheduler(&[b"tail"], 64, 64, 1, 1, FramingConfig::Line(line()));
    let mut rej_sink = Sink::default();
    park_at_eof(&mut s_term, &mut rej_sink, 1, now);
    rej_sink.reject = true;
    assert!(matches!(
        s_term.complete_permanent_eof(key, &mut rej_sink),
        Err(Reason::Terminal(Fault::SinkRejected))
    ));
    let mut term_batcher = lifecycle_sink(&s_term, now);
    assert!(matches!(
        s_term.discard_for_reset(key, &mut term_batcher, cp::FramingResume::Clean),
        Err(LifecycleRefusal::RejectedOutput)
    ));
}
