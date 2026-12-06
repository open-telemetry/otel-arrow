// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

// These tests live under identity's fixtures to inject faults through the existing store hooks.
use super::*;
use crate::receivers::filelog_receiver::delivery::{
    Blocked, CheckpointOutcome, Delivery, DeliveryError, PendingOwner, RetainedBatch, SendOutcome,
    SyncOutcome as DeliverySyncOutcome, send_attempt,
    tests::{Builder, builder, handler},
};
use std::time::Instant;

fn batch(seed: &ReaderSeed) -> Builder {
    builder(vec![cp::UpdateProgress {
        file_id: seed.file_id,
        expected_committed_offset: seed.offset,
        expected_file_epoch: seed.epoch,
        new_committed_offset: 3,
        new_committed_frontier_guard: cp::CommittedFrontierGuard::compute(3, b"abc").unwrap(),
        new_framing_resume: cp::FramingResume::Clean,
        new_last_seen_time_unix_nano: 1,
        finalize: false,
    }])
}
fn ack(d: &mut Delivery<Builder>, now: Instant) -> otel_arrow_dfe_engine::control::CallData {
    let attempt = d.next_attempt(now).unwrap().unwrap();
    let id = attempt.correlation;
    d.sent(id, SendOutcome::Accepted, now).unwrap();
    let data = id.calldata();
    assert!(d.complete(&data, true, now).unwrap());
    data
}

async fn send_and_ack(
    d: &mut Delivery<impl RetainedBatch>,
    now: Instant,
) -> otel_arrow_dfe_engine::control::CallData {
    let (tx, rx) = otel_arrow_dfe_channel::mpsc::Channel::new(1);
    let handler = handler(tx);
    let attempt = d.next_attempt(now).unwrap().unwrap();
    let correlation = attempt.correlation;
    let outcome = tokio::time::timeout(
        Duration::from_secs(30),
        send_attempt(&handler, attempt, std::future::pending()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(outcome, SendOutcome::Accepted);
    d.sent(correlation, outcome, now).unwrap();
    let mut received = rx.try_recv().unwrap();
    let id = received.context_mut().pop_frame().unwrap().route.calldata;
    assert_eq!(id, correlation.calldata());
    assert!(d.complete(&id, true, now).unwrap());
    id
}

/// Scenario: A batch traverses the engine output, returns its matching Ack, and the checkpoint store is reopened afterward.
/// Guarantees: Durable application precedes release and exact carry promotion; recovered progress includes only authorized bytes.
#[tokio::test(flavor = "current_thread")]
async fn ack_commits_before_release_and_recovery() {
    let f = Fixture::new();
    let path = f.write("app", b"abcdef");
    let inputs = f.inputs(|_| {});
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    let now = Instant::now();
    let mut d = Delivery::new(batch(&seed), &inputs).unwrap();
    let id = send_and_ack(&mut d, now).await;
    assert_eq!(
        owner
            .state()
            .unwrap()
            .get(&seed.file_id)
            .unwrap()
            .committed_offset,
        0
    );
    assert!(d.builder_mut(now).is_none());
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::Applied(_)
    ));
    let b = d.builder_mut(now).unwrap();
    assert!(b.released);
    assert_eq!(b.promoted, Some(vec![0, 255, 13, 10, 42]));
    assert!(b.carry.is_none());
    assert_eq!(owner.synced_sequence(), 2);
    assert!(!d.complete(&id, true, now).unwrap());
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::NotReady
    ));
    assert_eq!(owner.synced_sequence(), 2);
    drop(owner);
    let recovered = f.owner(&inputs);
    assert_eq!(
        recovered
            .state()
            .unwrap()
            .get(&seed.file_id)
            .unwrap()
            .committed_offset,
        3
    );
}

/// Scenario: A short ASCII line larger than the history window is Acked with the preceding line, then the store reopens.
/// Guarantees: Both that guard and the next record's guard cover their exact 64-byte suffix, and recovery emits only the next record.
#[tokio::test(flavor = "current_thread")]
async fn short_ascii_checkpoint_resumes_at_next_record() {
    use crate::receivers::filelog_receiver::scheduler::{
        Permission, ReaderKey, Scheduler,
        batch::Batcher,
        io::{AccessFailure, LinuxIo},
    };
    use std::task::Waker;

    let f = Fixture::new();
    let mut bytes = b"first\n".to_vec();
    bytes.extend((0..255).map(|i| b'!' + (i % 90) as u8));
    bytes.push(b'\n');
    let boundary = bytes.len();
    bytes.extend_from_slice(b"next record\n");
    let path = f.write("app", &bytes);
    let inputs = f.inputs(|c| c.batch.max_records = 2);
    let now = Instant::now();
    let read_batch = |seed: ReaderSeed| {
        let io = LinuxIo(|_: ReaderKey, _: &mut dyn FnMut() -> bool| {
            open(&path).map_err(AccessFailure::from)
        });
        let mut scheduler = Scheduler::from_inputs(io, &inputs, 32, Arc::default(), now).unwrap();
        let (file_id, epoch, offset, resume) = (seed.file_id, seed.epoch, seed.offset, seed.resume);
        let key = scheduler.admit(seed).unwrap();
        let mut sink = Batcher::new(&inputs, move || now, || 123);
        sink.register(
            key,
            file_id,
            epoch,
            offset,
            resume,
            &cp::AdvisoryPath::from_unix_bytes(b"app").unwrap(),
        )
        .unwrap();
        let _ = scheduler.turn(
            now,
            Permission {
                read: true,
                process: true,
                memory: true,
            },
            &mut sink,
            Waker::noop(),
            || false,
        );
        if sink.builder.retained().is_none() {
            sink.builder.seal().unwrap();
        }
        sink
    };

    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    let file_id = seed.file_id;
    let sink = read_batch(seed);
    let batch = sink.builder.retained().unwrap();
    assert_eq!(batch.record_count, 2);
    let suffix = &bytes[boundary - 64..boundary];
    let guard = cp::CommittedFrontierGuard::compute(boundary as u64, suffix).unwrap();
    assert_eq!(batch.progress[0].new_committed_frontier_guard, guard);
    let mut delivery = Delivery::new(sink, &inputs).unwrap();
    let _ = send_and_ack(&mut delivery, now).await;
    assert!(matches!(
        delivery.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::Applied(_)
    ));
    assert_eq!(owner.synced_sequence(), 2);
    drop(delivery);
    drop(owner);

    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    assert_eq!(seed.file_id, file_id);
    assert_eq!(seed.offset, boundary as u64);
    assert_eq!(seed.frontier.bytes(), suffix);
    let sink = read_batch(seed);
    let batch = sink.builder.retained().unwrap();
    assert_eq!(batch.record_count, 1);
    let range = batch.provenance[0].frame_range;
    assert_eq!(
        (range.start, range.end),
        (boundary as u64, bytes.len() as u64)
    );
    assert_eq!(
        batch.progress[0].new_committed_frontier_guard,
        cp::CommittedFrontierGuard::compute(range.end, &bytes[bytes.len() - 64..]).unwrap()
    );
}

/// Scenario: An Acked append fails before bytes, after a partial frame, or after the complete frame.
/// Guarantees: Original transaction resolution applies exactly once, blocks resend and carry promotion, and never appends duplicate progress.
#[test]
fn checkpoint_failure_resolves_original_transaction_once() {
    for bytes in [0, 12, usize::MAX] {
        let f = Fixture::new();
        let path = f.write("app", b"abcdef");
        let inputs = f.inputs(|_| {});
        let mut owner = f.owner(&inputs);
        let seed = commit(&mut owner, &path, Context::Unrelated);
        let now = Instant::now();
        let mut d = Delivery::new(batch(&seed), &inputs).unwrap();
        let id = ack(&mut d, now);
        owner.store.inject_write_failure_after(bytes);
        assert!(matches!(
            d.checkpoint(&mut owner, now),
            Ok(CheckpointOutcome::Blocked(Blocked {
                owner: PendingOwner::Batch,
                cause: Some(_)
            }))
        ));
        assert!(d.builder_mut(now).is_none());
        assert!(d.next_attempt(now).unwrap().is_none());
        assert!(!d.complete(&id, true, now).unwrap());
        assert!(matches!(
            d.checkpoint(&mut owner, now).unwrap(),
            CheckpointOutcome::Blocked(Blocked {
                owner: PendingOwner::Batch,
                cause: None
            })
        ));
        assert!(!d.is_stopped());
        let at = d.next_deadline().unwrap();
        assert!(matches!(
            d.checkpoint(&mut owner, at).unwrap(),
            CheckpointOutcome::Applied(_)
        ));
        assert_eq!(owner.synced_sequence(), 2);
        assert!(d.builder_mut(at).unwrap().released);
        assert!(matches!(
            d.checkpoint(&mut owner, at).unwrap(),
            CheckpointOutcome::NotReady
        ));
        assert_eq!(
            owner
                .state()
                .unwrap()
                .get(&seed.file_id)
                .unwrap()
                .committed_offset,
            3
        );
    }
}

/// Scenario: The destination Acked a batch, but pre-append compaction failed while writing the snapshot.
/// Guarantees: The batch stays retained during backoff; recovery applies the original progress once without another send.
#[test]
fn interrupted_rollover_keeps_acked_batch_until_checkpoint() {
    let f = Fixture::new();
    let inputs = f.inputs(|c| c.checkpoint.compact_after_transactions = 1);
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &f.write("app", b"abc"), Context::Unrelated);
    let now = Instant::now();
    let mut delivery = Delivery::new(batch(&seed), &inputs).unwrap();
    let id = ack(&mut delivery, now);
    owner.store.inject_write_failure_after(12);
    assert!(matches!(
        delivery.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::Blocked(Blocked {
            owner: PendingOwner::Batch,
            cause: Some(_)
        })
    ));
    assert!(owner.store.has_unresolved_compaction());
    assert!(!delivery.builder().released);
    assert!(delivery.next_attempt(now).unwrap().is_none());
    let at = delivery.next_deadline().unwrap();
    assert!(matches!(
        delivery.checkpoint(&mut owner, at).unwrap(),
        CheckpointOutcome::Applied(_)
    ));
    assert!(delivery.builder().released);
    assert!(!delivery.complete(&id, true, at).unwrap());
    assert_eq!(owner.synced_sequence(), 1);
    drop(owner);
    assert_eq!(
        f.owner(&inputs)
            .state()
            .unwrap()
            .get(&seed.file_id)
            .unwrap()
            .committed_offset,
        3
    );
}

/// Scenario: Required file synchronization fails after an Acked append.
/// Guarantees: Neither retries nor later completions release the batch or certify progress; the authority stays stopped.
#[test]
fn failed_required_sync_is_terminal() {
    let f = Fixture::new();
    let path = f.write("app", b"abcdef");
    let inputs = f.inputs(|_| {});
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    let now = Instant::now();
    let b = batch(&seed);
    let drops = b.drops.clone();
    let mut d = Delivery::new(b, &inputs).unwrap();
    let id = ack(&mut d, now);
    owner.store.inject_sync_failure("append file sync");
    assert!(d.checkpoint(&mut owner, now).is_err());
    assert!(owner.is_stopped());
    assert!(d.builder_mut(now).is_none());
    assert!(d.next_deadline().is_none());
    assert!(!d.complete(&id, true, now).unwrap());
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::NotReady
    ));
    assert_eq!(drops.get(), 0);
    drop(d);
    assert_eq!(drops.get(), 1);
}

/// Scenario: Delivery is cancelled after publication but before a completion.
/// Guarantees: Store replay recovers the original offset and no unacknowledged progress survives.
#[test]
fn uncommitted_progress_is_not_recovered() {
    let f = Fixture::new();
    let path = f.write("app", b"abcdef");
    let inputs = f.inputs(|_| {});
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    let now = Instant::now();
    let mut d = Delivery::new(batch(&seed), &inputs).unwrap();
    let attempt = d.next_attempt(now).unwrap().unwrap();
    d.sent(attempt.correlation, SendOutcome::Accepted, now)
        .unwrap();
    d.cancel();
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::NotReady
    ));
    drop(d);
    drop(owner);
    let recovered = f.owner(&inputs);
    assert_eq!(
        recovered
            .state()
            .unwrap()
            .get(&seed.file_id)
            .unwrap()
            .committed_offset,
        0
    );
}

/// Scenario: Deferred durability releases an applied batch, then its deadline arrives with no source events.
/// Guarantees: Source admission pauses at the deadline until sync; the periodic barrier covers the applied transaction.
#[test]
fn delayed_sync_runs_without_new_source_work() {
    let f = Fixture::new();
    let path = f.write("app", b"abcdef");
    let inputs = f.inputs(|c| c.checkpoint.sync_interval = Duration::from_secs(2));
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    let now = Instant::now();
    let mut d = Delivery::new(batch(&seed), &inputs).unwrap();
    let _ = ack(&mut d, now);
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::Applied(_)
    ));
    assert_eq!(owner.synced_sequence(), 1);
    assert!(d.builder_mut(now).unwrap().released);
    let due = d.next_deadline().unwrap();
    assert_eq!(due.duration_since(now), Duration::from_secs(2));
    assert!(d.builder_mut(due).is_none());
    assert!(matches!(
        d.sync(&mut owner, due).unwrap(),
        DeliverySyncOutcome::Synced
    ));
    assert_eq!(owner.synced_sequence(), 2);
    assert!(d.builder_mut(due).is_some());
    assert!(d.next_deadline().is_none());
}

/// Scenario: One delta in a multi-file Ack has the wrong epoch.
/// Guarantees: Store preflight rejects the entire transaction, leaves valid-file progress unchanged and blocks release.
#[test]
fn mismatched_epoch_rejects_whole_batch() {
    let f = Fixture::new();
    let path = f.write("app", b"abcdef");
    let other = f.write("other", b"uvwxyz");
    let inputs = f.inputs(|_| {});
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    let second = commit(&mut owner, &other, Context::Unrelated);
    let mut b = batch(&seed);
    let mut invalid = batch(&second).progress[0].clone();
    invalid.expected_file_epoch += 1;
    b.progress.push(invalid);
    let now = Instant::now();
    let mut d = Delivery::new(b, &inputs).unwrap();
    let _ = ack(&mut d, now);
    assert!(d.checkpoint(&mut owner, now).is_err());
    assert!(d.builder_mut(now).is_none());
    for id in [seed.file_id, second.file_id] {
        assert_eq!(owner.state().unwrap().get(&id).unwrap().committed_offset, 0);
    }
}

/// Scenario: An idle periodic sync fails after deferred progress was applied and released.
/// Guarantees: The coordinator blocks future source intake and attempts and cannot retry the failed durability barrier.
#[test]
fn periodic_sync_failure_blocks_fresh_data() {
    let f = Fixture::new();
    let path = f.write("app", b"abcdef");
    let inputs = f.inputs(|c| c.checkpoint.sync_interval = Duration::from_secs(2));
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    let now = Instant::now();
    let mut d = Delivery::new(batch(&seed), &inputs).unwrap();
    let _ = ack(&mut d, now);
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::Applied(_)
    ));
    let due = d.next_deadline().unwrap();
    owner.store.inject_sync_failure("explicit file sync");
    assert!(d.sync(&mut owner, due).is_err());
    assert!(owner.is_stopped());
    assert!(d.builder_mut(due).is_none());
    assert!(d.next_attempt(due).unwrap().is_none());
    assert!(d.next_deadline().is_none());
}

/// Scenario: An admission or host-initiated fingerprint write is pending when an Ack needs persistence.
/// Guarantees: Delivery leaves resolution and admission results with the host, suppresses busy-loop deadlines, and applies the Ack only afterward.
#[test]
fn host_pending_write_blocks_without_taking_ownership() {
    for admission in [true, false] {
        let f = Fixture::new();
        let path = f.write("app", b"");
        let inputs = f.inputs(|_| {});
        let mut owner = f.owner(&inputs);
        let seed = commit(&mut owner, &path, Context::Unrelated);
        fs::write(&path, b"abcdef").unwrap();
        let now = Instant::now();
        let mut d = Delivery::new(batch(&seed), &inputs).unwrap();
        let _ = ack(&mut d, now);
        if admission {
            let other = f.write("other", b"different");
            let plan = ready(prepare(&mut owner, &other, Context::Unrelated).unwrap());
            owner.store.inject_write_failure_after(0);
            assert!(matches!(
                owner.commit(plan),
                Err(IdentityError::PendingWrite(_))
            ));
        } else {
            assert!(owner.queue_fingerprint(&seed, b"abc").unwrap());
            owner.store.inject_write_failure_after(0);
            assert!(matches!(
                owner.flush_fingerprints(),
                Err(IdentityError::PendingWrite(_))
            ));
        }
        assert!(matches!(
            d.checkpoint(&mut owner, now).unwrap(),
            CheckpointOutcome::Blocked(Blocked {
                owner: PendingOwner::Host,
                ..
            })
        ));
        assert!(matches!(
            d.sync(&mut owner, now).unwrap(),
            DeliverySyncOutcome::Blocked(Blocked {
                owner: PendingOwner::Host,
                ..
            })
        ));
        assert!(!d.is_stopped());
        assert!(d.next_deadline().is_none());
        assert!(d.next_attempt(now).unwrap().is_none());
        assert!(d.builder_mut(now).is_none());
        assert!(!d.builder().released);
        let resolved = owner.resolve_pending().unwrap();
        assert_eq!(resolved.admissions.len(), usize::from(admission));
        assert_eq!(
            owner
                .state()
                .unwrap()
                .get(&seed.file_id)
                .unwrap()
                .committed_offset,
            0
        );
        assert!(matches!(
            d.checkpoint(&mut owner, now).unwrap(),
            CheckpointOutcome::Applied(_)
        ));
        assert!(d.builder().released);
        assert_eq!(
            owner
                .state()
                .unwrap()
                .get(&seed.file_id)
                .unwrap()
                .committed_offset,
            3
        );
    }
}

fn next_progress(seed: &ReaderSeed) -> cp::UpdateProgress {
    let mut next = batch(seed).progress[0].clone();
    next.expected_committed_offset = 3;
    next.new_committed_offset = 6;
    next.new_committed_frontier_guard = cp::CommittedFrontierGuard::compute(6, b"abcdef").unwrap();
    next
}

/// Scenario: Required deferred sync succeeds, then its optional fingerprint append fails while another batch is retained.
/// Guarantees: Growth has a separate retry deadline and cannot release or authorize that batch; source work stays blocked until growth resolves.
#[test]
fn owned_growth_resolution_does_not_release_next_batch() {
    let f = Fixture::new();
    let path = f.write("app", b"");
    let inputs = f.inputs(|c| c.checkpoint.sync_interval = Duration::from_secs(2));
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    fs::write(&path, b"abcdef").unwrap();
    assert!(owner.queue_fingerprint(&seed, b"abcdef").unwrap());
    let now = Instant::now();
    let mut b = batch(&seed);
    b.reseal = Some(next_progress(&seed));
    let mut d = Delivery::new(b, &inputs).unwrap();
    let _ = ack(&mut d, now);
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::Applied(_)
    ));
    let due = d.next_deadline().unwrap();
    owner.store.inject_write_failure_after(0);
    assert!(matches!(
        d.sync(&mut owner, due).unwrap(),
        DeliverySyncOutcome::Blocked(Blocked {
            owner: PendingOwner::Growth,
            cause: Some(_)
        })
    ));
    assert_eq!(
        owner.synced_sequence(),
        2,
        "required barrier already succeeded"
    );
    let retry = d.next_deadline().unwrap();
    assert_eq!(
        retry.duration_since(due),
        inputs.settings().retry.max_backoff
    );
    assert!(matches!(
        d.checkpoint(&mut owner, due).unwrap(),
        CheckpointOutcome::Blocked(Blocked {
            owner: PendingOwner::Growth,
            ..
        })
    ));
    assert!(matches!(
        d.sync(&mut owner, due).unwrap(),
        DeliverySyncOutcome::Blocked(Blocked {
            owner: PendingOwner::Growth,
            cause: None
        })
    ));
    assert!(!d.is_stopped());
    assert!(d.builder_mut(retry).is_none());
    assert!(d.next_attempt(retry).unwrap().is_none());
    assert!(matches!(
        d.sync(&mut owner, retry).unwrap(),
        DeliverySyncOutcome::Synced
    ));
    assert!(
        d.next_deadline().is_none(),
        "completed sync deadline was cleared"
    );
    assert!(
        !d.builder().released,
        "growth did not resolve the next batch"
    );
    assert_eq!(
        owner
            .state()
            .unwrap()
            .get(&seed.file_id)
            .unwrap()
            .committed_offset,
        3
    );
    let _ = ack(&mut d, retry);
    assert!(matches!(
        d.checkpoint(&mut owner, retry).unwrap(),
        CheckpointOutcome::Applied(_)
    ));
    assert_eq!(
        owner
            .state()
            .unwrap()
            .get(&seed.file_id)
            .unwrap()
            .committed_offset,
        6
    );
}

/// Scenario: A host write blocks an overdue deferred-sync deadline.
/// Guarantees: Delivery stays live without repeated expired wakeups, never consumes the host result, and services the barrier after the host wakes it.
#[test]
fn host_pending_write_blocks_periodic_sync() {
    let f = Fixture::new();
    let path = f.write("app", b"");
    let inputs = f.inputs(|c| c.checkpoint.sync_interval = Duration::from_secs(2));
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    fs::write(&path, b"abc").unwrap();
    let now = Instant::now();
    let mut d = Delivery::new(batch(&seed), &inputs).unwrap();
    let _ = ack(&mut d, now);
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::Applied(_)
    ));
    let due = d.next_deadline().unwrap();
    assert!(owner.queue_fingerprint(&seed, b"abc").unwrap());
    owner.store.inject_write_failure_after(0);
    assert!(owner.flush_fingerprints().is_err());
    assert!(matches!(
        d.sync(&mut owner, due).unwrap(),
        DeliverySyncOutcome::Blocked(Blocked {
            owner: PendingOwner::Host,
            ..
        })
    ));
    assert!(d.next_deadline().is_none());
    assert!(d.builder_mut(due).is_none());
    assert!(!d.is_stopped());
    let resolved = owner.resolve_pending().unwrap();
    assert!(resolved.admissions.is_empty());
    assert!(matches!(
        d.sync(&mut owner, due).unwrap(),
        DeliverySyncOutcome::Synced
    ));
    assert!(d.builder_mut(due).is_some());
}

/// Scenario: Optional growth fails its own required sync after the ordinary progress barrier succeeded.
/// Guarantees: The completed barrier is not undone, but terminal authority failure stops all future delivery and source intake.
#[test]
fn growth_sync_failure_remains_terminal() {
    let f = Fixture::new();
    let path = f.write("app", b"");
    let inputs = f.inputs(|c| c.checkpoint.sync_interval = Duration::from_secs(2));
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    fs::write(&path, b"abc").unwrap();
    assert!(owner.queue_fingerprint(&seed, b"abc").unwrap());
    let now = Instant::now();
    let mut d = Delivery::new(batch(&seed), &inputs).unwrap();
    let _ = ack(&mut d, now);
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::Applied(_)
    ));
    let due = d.next_deadline().unwrap();
    owner.store.inject_sync_failure("append file sync");
    assert!(d.sync(&mut owner, due).is_err());
    assert_eq!(owner.synced_sequence(), 2);
    assert!(owner.is_stopped());
    assert!(d.is_stopped());
    assert!(d.builder_mut(due).is_none());
    assert!(d.next_attempt(due).unwrap().is_none());
    assert!(d.next_deadline().is_none());
}

/// Scenario: An invalid optional growth proposal is rejected before any write after required synchronization.
/// Guarantees: The error is observable without stopping delivery or leaving an expired sync deadline.
#[test]
fn rejected_growth_is_reported_without_stopping() {
    let f = Fixture::new();
    let path = f.write("app", b"");
    let inputs = f.inputs(|c| c.checkpoint.sync_interval = Duration::from_secs(2));
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    fs::write(&path, b"abc").unwrap();
    assert!(owner.queue_fingerprint(&seed, b"abc").unwrap());
    // Inject an invalid optional proposal beyond the public queue's validated boundary.
    owner.growth[0].new_fingerprint.resize(17, b'x');
    let now = Instant::now();
    let mut d = Delivery::new(batch(&seed), &inputs).unwrap();
    let _ = ack(&mut d, now);
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::Applied(_)
    ));
    let due = d.next_deadline().unwrap();
    assert!(matches!(
        d.sync(&mut owner, due).unwrap(),
        DeliverySyncOutcome::MaintenanceRejected(_)
    ));
    assert!(!owner.is_stopped());
    assert!(!owner.has_pending_write());
    assert!(!d.is_stopped());
    assert!(d.next_deadline().is_none());
    assert!(d.builder_mut(due).is_some());
    assert_eq!(owner.synced_sequence(), 2);
}

/// Scenario: Resolving a batch append or a delivery-initiated growth write reaches the authority's failure limit.
/// Guarantees: Recoverable outcomes become terminal only at the configured limit, with no unauthorized release or further retry deadline.
#[test]
fn resolution_failure_budget_is_terminal() {
    for growth in [false, true] {
        let f = Fixture::new();
        let path = f.write("app", b"");
        let inputs = f.inputs(|c| {
            c.checkpoint.max_consecutive_failures = 2;
            if growth {
                c.checkpoint.sync_interval = Duration::from_secs(2);
            }
        });
        let mut owner = f.owner(&inputs);
        let seed = commit(&mut owner, &path, Context::Unrelated);
        fs::write(&path, b"abc").unwrap();
        let now = Instant::now();
        let mut d = Delivery::new(batch(&seed), &inputs).unwrap();
        let _ = ack(&mut d, now);
        if growth {
            assert!(owner.queue_fingerprint(&seed, b"abc").unwrap());
            assert!(matches!(
                d.checkpoint(&mut owner, now).unwrap(),
                CheckpointOutcome::Applied(_)
            ));
            let due = d.next_deadline().unwrap();
            owner.store.inject_write_failure_after(0);
            assert!(matches!(
                d.sync(&mut owner, due).unwrap(),
                DeliverySyncOutcome::Blocked(_)
            ));
        } else {
            owner.store.inject_write_failure_after(0);
            assert!(matches!(
                d.checkpoint(&mut owner, now).unwrap(),
                CheckpointOutcome::Blocked(_)
            ));
        }
        assert!(!d.is_stopped());
        let retry = d.next_deadline().unwrap();
        owner.store.inject_write_failure_after(0);
        if growth {
            assert!(d.sync(&mut owner, retry).is_err());
        } else {
            assert!(d.checkpoint(&mut owner, retry).is_err());
        }
        assert!(owner.is_stopped());
        assert!(d.is_stopped());
        assert_eq!(d.builder().released, growth);
        assert!(d.next_deadline().is_none());
    }
}

/// Scenario: A builder rejects release after its batch has already been applied durably.
/// Guarantees: The original builder error survives and no retry or duplicate completion can append the progress again.
#[test]
fn release_failure_preserves_error_and_prevents_reapplication() {
    let f = Fixture::new();
    let path = f.write("app", b"abcdef");
    let inputs = f.inputs(|_| {});
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    let now = Instant::now();
    let mut b = batch(&seed);
    b.fail_release = true;
    let mut d = Delivery::new(b, &inputs).unwrap();
    let id = ack(&mut d, now);
    let Err(DeliveryError::Batch(error)) = d.checkpoint(&mut owner, now) else {
        panic!("expected release failure")
    };
    assert!(
        error
            .downcast_ref::<crate::receivers::filelog_receiver::delivery::tests::BuilderError>()
            .is_some()
    );
    assert!(d.is_stopped());
    assert!(!d.builder().released);
    assert_eq!(owner.synced_sequence(), 2);
    assert!(!d.complete(&id, true, now).unwrap());
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::NotReady
    ));
    assert_eq!(owner.synced_sequence(), 2);
}

/// Scenario: A deferred-durability batch suffers a partial append and is resolved under the original authority.
/// Guarantees: The matching Ack remains the sole authorization, resolution applies once and release follows its receipt.
#[test]
fn deferred_pending_batch_resolves_once() {
    let f = Fixture::new();
    let path = f.write("app", b"abcdef");
    let inputs = f.inputs(|c| c.checkpoint.sync_interval = Duration::from_secs(2));
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    let now = Instant::now();
    let mut d = Delivery::new(batch(&seed), &inputs).unwrap();
    let id = ack(&mut d, now);
    owner.store.inject_write_failure_after(12);
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::Blocked(_)
    ));
    assert!(!d.complete(&id, true, now).unwrap());
    assert!(!d.builder().released);
    let at = d.next_deadline().unwrap();
    assert!(matches!(
        d.checkpoint(&mut owner, at).unwrap(),
        CheckpointOutcome::Applied(_)
    ));
    assert!(d.builder().released);
    assert_eq!(owner.synced_sequence(), 2);
    assert!(matches!(
        d.checkpoint(&mut owner, at).unwrap(),
        CheckpointOutcome::NotReady
    ));
    drop(owner);
    let recovered = f.owner(&inputs);
    assert_eq!(
        recovered
            .state()
            .unwrap()
            .get(&seed.file_id)
            .unwrap()
            .committed_offset,
        3
    );
}

/// Scenario: Carry-over immediately seals another retained batch when its predecessor is released.
/// Guarantees: The new batch gets a fresh identity, rejects the prior Ack, and cannot apply its progress before its own Ack.
#[test]
fn resealed_carry_requires_a_new_matching_ack() {
    let f = Fixture::new();
    let path = f.write("app", b"abcdef");
    let inputs = f.inputs(|_| {});
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    let now = Instant::now();
    let mut b = batch(&seed);
    b.reseal = Some(next_progress(&seed));
    let carry = b.carry.clone();
    let mut d = Delivery::new(b, &inputs).unwrap();
    let first = ack(&mut d, now);
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::Applied(_)
    ));
    assert_eq!(d.builder().promoted, carry);
    assert!(!d.builder().released);
    let next = d.next_attempt(now).unwrap().unwrap();
    let second = next.correlation.calldata();
    assert_ne!(first, second);
    d.sent(next.correlation, SendOutcome::Accepted, now)
        .unwrap();
    assert!(!d.complete(&first, true, now).unwrap());
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::NotReady
    ));
    assert_eq!(
        owner
            .state()
            .unwrap()
            .get(&seed.file_id)
            .unwrap()
            .committed_offset,
        3
    );
    assert!(d.complete(&second, true, now).unwrap());
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::Applied(_)
    ));
    assert_eq!(
        owner
            .state()
            .unwrap()
            .get(&seed.file_id)
            .unwrap()
            .committed_offset,
        6
    );
}

/// Scenario: A published batch receives Ack during growth recovery, then growth resolves with no timer remaining.
/// Guarantees: The worker's immediate checkpoint step applies that authorized batch exactly once without another event or resend.
#[test]
fn ack_during_growth_block_is_serviced_before_waiting() {
    let f = Fixture::new();
    let path = f.write("app", b"");
    let inputs = f.inputs(|c| c.checkpoint.sync_interval = Duration::from_secs(2));
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    fs::write(&path, b"abcdef").unwrap();
    assert!(owner.queue_fingerprint(&seed, b"abcdef").unwrap());
    let now = Instant::now();
    let mut b = batch(&seed);
    b.reseal = Some(next_progress(&seed));
    let mut d = Delivery::new(b, &inputs).unwrap();
    let _ = ack(&mut d, now);
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::Applied(_)
    ));
    let second = d.next_attempt(now).unwrap().unwrap();
    let id = second.correlation;
    d.sent(id, SendOutcome::Accepted, now).unwrap();
    let due = d.next_deadline().unwrap();
    owner.store.inject_write_failure_after(0);
    assert!(matches!(
        d.sync(&mut owner, due).unwrap(),
        DeliverySyncOutcome::Blocked(Blocked {
            owner: PendingOwner::Growth,
            ..
        })
    ));
    assert!(d.complete(&id.calldata(), true, due).unwrap());
    assert!(matches!(
        d.checkpoint(&mut owner, due).unwrap(),
        CheckpointOutcome::Blocked(Blocked {
            owner: PendingOwner::Growth,
            ..
        })
    ));
    assert!(!d.builder().released);
    let retry = d.next_deadline().unwrap();
    assert!(matches!(
        d.sync(&mut owner, retry).unwrap(),
        DeliverySyncOutcome::Synced
    ));
    assert!(
        d.next_deadline().is_none(),
        "no timer will drive the authorized batch"
    );
    assert!(
        !d.builder().released,
        "growth resolution must not release the batch"
    );
    assert_eq!(
        owner
            .state()
            .unwrap()
            .get(&seed.file_id)
            .unwrap()
            .committed_offset,
        3
    );

    // The worker services immediate work before choosing its next wait.
    let CheckpointOutcome::Applied(progress) = d.checkpoint(&mut owner, retry).unwrap() else {
        panic!("authorized batch must apply without a fresh event")
    };
    assert_eq!(progress, vec![next_progress(&seed)]);
    assert!(d.builder().released);
    assert_eq!(
        owner
            .state()
            .unwrap()
            .get(&seed.file_id)
            .unwrap()
            .committed_offset,
        6
    );
    assert_eq!(owner.state().unwrap().last_sequence(), 4);
    assert!(d.next_attempt(retry).unwrap().is_none());
    assert!(d.builder_mut(retry).is_some());
    assert!(!d.complete(&id.calldata(), true, retry).unwrap());
    assert!(matches!(
        d.checkpoint(&mut owner, retry).unwrap(),
        CheckpointOutcome::NotReady
    ));
    assert_eq!(owner.state().unwrap().last_sequence(), 4);
}

/// Scenario: Deferred progress needs sync while the next batch is Sending, and the barrier fails before Accepted arrives.
/// Guarantees: Sync reports its original storage error; the late send result cannot replace it with an invariant error or release unresolved work.
#[test]
fn late_send_after_sync_failure_is_a_noop() {
    let f = Fixture::new();
    let path = f.write("app", b"abcdef");
    let inputs = f.inputs(|c| c.checkpoint.sync_interval = Duration::from_secs(2));
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    let now = Instant::now();
    let mut b = batch(&seed);
    b.reseal = Some(next_progress(&seed));
    let mut d = Delivery::new(b, &inputs).unwrap();
    let _ = ack(&mut d, now);
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::Applied(_)
    ));
    let due = d.next_deadline().unwrap();
    let attempt = d.next_attempt(now).unwrap().unwrap();
    owner.store.inject_sync_failure("explicit file sync");
    let error = d.sync(&mut owner, due).unwrap_err();
    assert!(matches!(
        error,
        DeliveryError::Checkpoint(IdentityError::Store(StoreError::SyncFailed { .. }))
    ));
    assert!(d.is_stopped());
    d.sent(attempt.correlation, SendOutcome::Accepted, due)
        .unwrap();
    assert!(d.is_stopped());
    assert!(owner.is_stopped());
    assert_eq!(owner.synced_sequence(), 1);
    assert!(!d.builder().released);
    assert_eq!(d.builder().progress, vec![next_progress(&seed)]);
    assert!(d.builder_mut(due).is_none());
    assert!(d.next_attempt(due).unwrap().is_none());
    assert!(d.next_deadline().is_none());
    assert!(matches!(
        d.checkpoint(&mut owner, due).unwrap(),
        CheckpointOutcome::NotReady
    ));
}

/// Scenario: batch A awaits deferred sync and B enters retry backoff during drain; optional growth then needs repair.
/// Guarantees: only the sync and maintenance deadlines wake delivery, A is synced live, and B remains retained and uncommitted.
#[test]
fn drain_deadlines_exclude_resend_but_include_sync_and_growth_repair() {
    let f = Fixture::new();
    let path = f.write("app", b"");
    let inputs = f.inputs(|c| c.checkpoint.sync_interval = Duration::from_secs(2));
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    fs::write(&path, b"abcdef").unwrap();
    assert!(owner.queue_fingerprint(&seed, b"abcdef").unwrap());
    let now = Instant::now();
    let mut b = batch(&seed);
    b.reseal = Some(next_progress(&seed));
    let mut d = Delivery::new(b, &inputs).unwrap();
    let _ = ack(&mut d, now);
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::Applied(_)
    ));
    let id = d.next_attempt(now).unwrap().unwrap().correlation;
    d.sent(id, SendOutcome::Accepted, now).unwrap();
    d.begin_drain();
    assert!(d.complete(&id.calldata(), false, now).unwrap());
    let due = now + inputs.settings().checkpoint.sync_interval;
    assert_eq!(d.next_deadline(), Some(due));
    assert!(
        d.next_attempt(now + inputs.settings().retry.initial_backoff)
            .unwrap()
            .is_none()
    );
    owner.store.inject_write_failure_after(0);
    assert!(matches!(
        d.sync(&mut owner, due).unwrap(),
        DeliverySyncOutcome::Blocked(Blocked {
            owner: PendingOwner::Growth,
            ..
        })
    ));
    assert_eq!(owner.synced_sequence(), 2);
    let repair = due + inputs.settings().retry.max_backoff;
    assert_eq!(d.next_deadline(), Some(repair));
    assert!(matches!(
        d.sync(&mut owner, repair).unwrap(),
        DeliverySyncOutcome::Synced
    ));
    assert!(d.next_deadline().is_none());
    assert!(d.next_attempt(repair).unwrap().is_none());
    assert_eq!(
        owner
            .state()
            .unwrap()
            .get(&seed.file_id)
            .unwrap()
            .committed_offset,
        3
    );
}

/// Scenario: Two batches are in flight; batch 2 Acks first while batch 1 Nacks and retries.
/// Guarantees: Batch 2 releases its Arrow payload immediately without advancing the checkpoint, batch 1 retries cleanly, and both commit in strict order once batch 1 Acks.
#[test]
fn multi_in_flight_out_of_order_ack_and_head_retry_commit_in_order() {
    use crate::receivers::filelog_receiver::scheduler::{
        Permission, ReaderKey, Scheduler,
        batch::Batcher,
        io::{AccessFailure, LinuxIo},
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
    use std::task::Waker;

    let f = Fixture::new();
    let path = f.write("app", b"one\ntwo\n");
    let inputs = f.inputs(|c| {
        c.batch.max_records = 1;
        c.batch.max_in_flight = 3;
        c.retry.initial_backoff = Duration::from_millis(10);
    });
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    let file_id = seed.file_id;
    let now = Instant::now();

    let io = LinuxIo(|_: ReaderKey, _: &mut dyn FnMut() -> bool| {
        open(&path).map_err(AccessFailure::from)
    });
    let mut scheduler = Scheduler::from_inputs(io, &inputs, 32, Arc::default(), now).unwrap();
    let (epoch, offset, resume) = (seed.epoch, seed.offset, seed.resume);
    let key = scheduler.admit(seed).unwrap();
    let mut sink = Batcher::new(&inputs, || now, || 123);
    sink.register(
        key,
        file_id,
        epoch,
        offset,
        resume,
        &cp::AdvisoryPath::from_unix_bytes(b"app").unwrap(),
    )
    .unwrap();
    let _ = scheduler.turn(
        now,
        Permission {
            read: true,
            process: true,
            memory: true,
        },
        &mut sink,
        Waker::noop(),
        || false,
    );
    assert_eq!(sink.builder.retained_len(), 2);

    let mut d = Delivery::new(sink, &inputs).unwrap();
    let first = d.next_attempt(now).unwrap().unwrap();
    let second = d.next_attempt(now).unwrap().unwrap();
    assert_ne!(first.correlation, second.correlation);
    assert!(d.next_attempt(now).unwrap().is_none());
    d.sent(first.correlation, SendOutcome::Accepted, now)
        .unwrap();
    d.sent(second.correlation, SendOutcome::Accepted, now)
        .unwrap();

    // Out-of-order Ack on batch 2 drops its Arrow payload immediately but cannot advance WAL.
    assert!(
        d.complete(&second.correlation.calldata(), true, now)
            .unwrap()
    );
    assert!(
        d.builder()
            .builder
            .retained_at(1)
            .unwrap()
            .records
            .get(ArrowPayloadType::Logs)
            .is_none()
    );
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::NotReady
    ));
    assert_eq!(
        owner
            .state()
            .unwrap()
            .get(&file_id)
            .unwrap()
            .committed_offset,
        0
    );

    // Nack batch 1; it retries after backoff while batch 2 stays authorized and is not resent.
    assert!(
        d.complete(&first.correlation.calldata(), false, now)
            .unwrap()
    );
    let retry_at = d.next_deadline().unwrap();
    let retry = d.next_attempt(retry_at).unwrap().unwrap();
    assert!(d.next_attempt(retry_at).unwrap().is_none());
    d.sent(retry.correlation, SendOutcome::Accepted, retry_at)
        .unwrap();
    assert!(
        d.complete(&retry.correlation.calldata(), true, retry_at)
            .unwrap()
    );

    // Now the contiguous Acked prefix commits both batch 1 and batch 2 in order.
    let CheckpointOutcome::Applied(p1) = d.checkpoint(&mut owner, retry_at).unwrap() else {
        panic!("expected batch 1 checkpoint");
    };
    assert_eq!(p1[0].new_committed_offset, 4);
    assert!(d.builder().builder.unresolved(file_id, epoch));
    let CheckpointOutcome::Applied(p2) = d.checkpoint(&mut owner, retry_at).unwrap() else {
        panic!("expected batch 2 checkpoint");
    };
    assert_eq!(p2[0].new_committed_offset, 8);
    assert!(!d.builder().builder.unresolved(file_id, epoch));
    assert!(matches!(
        d.checkpoint(&mut owner, retry_at).unwrap(),
        CheckpointOutcome::NotReady
    ));
    assert_eq!(
        owner
            .state()
            .unwrap()
            .get(&file_id)
            .unwrap()
            .committed_offset,
        8
    );
}

/// Scenario: Slot 1 (non-head) Nacks while slot 0 is awaiting; slot 0 then Acks and commits before slot 1 retries.
/// Guarantees: Retrying on slot 1 gates `builder_mut` and new-slot dispatch, committing slot 0 shifts slot 1 to index 0 cleanly, and slot 1 retries and commits in order before intake resumes.
#[test]
fn multi_in_flight_non_head_nack_shifts_index_and_gates_intake() {
    use crate::receivers::filelog_receiver::scheduler::{
        Permission, ReaderKey, Scheduler,
        batch::Batcher,
        io::{AccessFailure, LinuxIo},
    };
    use std::task::Waker;

    let f = Fixture::new();
    let path = f.write("app", b"one\ntwo\nthree\n");
    let inputs = f.inputs(|c| {
        c.batch.max_records = 1;
        c.batch.max_in_flight = 3;
        c.retry.initial_backoff = Duration::from_millis(10);
    });
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    let file_id = seed.file_id;
    let now = Instant::now();

    let io = LinuxIo(|_: ReaderKey, _: &mut dyn FnMut() -> bool| {
        open(&path).map_err(AccessFailure::from)
    });
    let mut scheduler = Scheduler::from_inputs(io, &inputs, 32, Arc::default(), now).unwrap();
    let (epoch, offset, resume) = (seed.epoch, seed.offset, seed.resume);
    let key = scheduler.admit(seed).unwrap();
    let mut sink = Batcher::new(&inputs, || now, || 123);
    sink.register(
        key,
        file_id,
        epoch,
        offset,
        resume,
        &cp::AdvisoryPath::from_unix_bytes(b"app").unwrap(),
    )
    .unwrap();
    let _ = scheduler.turn(
        now,
        Permission {
            read: true,
            process: true,
            memory: true,
        },
        &mut sink,
        Waker::noop(),
        || false,
    );
    assert_eq!(sink.builder.retained_len(), 3);

    let mut d = Delivery::new(sink, &inputs).unwrap();
    let first = d.next_attempt(now).unwrap().unwrap();
    let second = d.next_attempt(now).unwrap().unwrap();
    d.sent(first.correlation, SendOutcome::Accepted, now)
        .unwrap();
    d.sent(second.correlation, SendOutcome::Accepted, now)
        .unwrap();

    // Non-head Nack on batch 2 blocks new source intake and prevents batch 3 from starting.
    assert!(
        d.complete(&second.correlation.calldata(), false, now)
            .unwrap()
    );
    assert!(d.builder_mut(now).is_none());
    assert!(d.next_attempt(now).unwrap().is_none());

    // Batch 1 Acks and commits, shifting batch 2 from slot index 1 to index 0.
    assert!(
        d.complete(&first.correlation.calldata(), true, now)
            .unwrap()
    );
    let CheckpointOutcome::Applied(p1) = d.checkpoint(&mut owner, now).unwrap() else {
        panic!("expected batch 1 checkpoint");
    };
    assert_eq!(p1[0].new_committed_offset, 4);
    assert!(d.builder_mut(now).is_none());
    assert!(d.next_attempt(now).unwrap().is_none());

    // Batch 2 retries from its new index 0; intake stays gated while retry is in flight.
    let retry_at = d.next_deadline().unwrap();
    let retry2 = d.next_attempt(retry_at).unwrap().unwrap();
    assert_eq!(
        retry2.correlation.calldata()[0],
        second.correlation.calldata()[0]
    );
    assert_eq!(u64::from(retry2.correlation.calldata()[1]), 2);
    assert!(d.builder_mut(retry_at).is_none());
    d.sent(retry2.correlation, SendOutcome::Accepted, retry_at)
        .unwrap();
    assert!(d.builder_mut(retry_at).is_none());
    assert!(
        d.complete(&retry2.correlation.calldata(), true, retry_at)
            .unwrap()
    );
    let CheckpointOutcome::Applied(p2) = d.checkpoint(&mut owner, retry_at).unwrap() else {
        panic!("expected batch 2 checkpoint");
    };
    assert_eq!(p2[0].new_committed_offset, 8);

    // Once the retrying slot is applied and released, batch 3 can dispatch and intake resumes.
    assert!(d.builder_mut(retry_at).is_some());
    let third = d.next_attempt(retry_at).unwrap().unwrap();
    d.sent(third.correlation, SendOutcome::Accepted, retry_at)
        .unwrap();
    assert!(
        d.complete(&third.correlation.calldata(), true, retry_at)
            .unwrap()
    );
    let CheckpointOutcome::Applied(p3) = d.checkpoint(&mut owner, retry_at).unwrap() else {
        panic!("expected batch 3 checkpoint");
    };
    assert_eq!(p3[0].new_committed_offset, 14);
}

/// Scenario: Two slots enter backoff with different due times, then both become due; a second test exhausts retries under `RetryExhaustion::Fail`.
/// Guarantees: `next_attempt` prioritizes slot 0 (head) over slot 1 when both are due, gates new slots during `DeliveryPaused`, and `Fail` stops closed on per-slot exhaustion.
#[test]
fn multi_in_flight_dual_backoff_priority_and_per_slot_exhaustion() {
    use crate::receivers::filelog_receiver::config::RetryExhaustion;
    use crate::receivers::filelog_receiver::scheduler::{
        Permission, ReaderKey, Scheduler,
        batch::Batcher,
        io::{AccessFailure, LinuxIo},
    };
    use std::task::Waker;

    let setup = |exhaustion: RetryExhaustion| {
        let f = Fixture::new();
        let path = f.write("app", b"one\ntwo\nthree\n");
        let inputs = f.inputs(|c| {
            c.batch.max_records = 1;
            c.batch.max_in_flight = 3;
            c.retry.max_attempts = 2;
            c.retry.initial_backoff = Duration::from_millis(10);
            c.retry.max_backoff = Duration::from_millis(40);
            c.on_retry_exhaustion = exhaustion;
        });
        let mut owner = f.owner(&inputs);
        let seed = commit(&mut owner, &path, Context::Unrelated);
        let file_id = seed.file_id;
        let now = Instant::now();
        let io = LinuxIo(|_: ReaderKey, _: &mut dyn FnMut() -> bool| {
            open(&path).map_err(AccessFailure::from)
        });
        let mut scheduler = Scheduler::from_inputs(io, &inputs, 32, Arc::default(), now).unwrap();
        let (epoch, offset, resume) = (seed.epoch, seed.offset, seed.resume);
        let key = scheduler.admit(seed).unwrap();
        let mut sink = Batcher::new(&inputs, move || now, || 123);
        sink.register(
            key,
            file_id,
            epoch,
            offset,
            resume,
            &cp::AdvisoryPath::from_unix_bytes(b"app").unwrap(),
        )
        .unwrap();
        let _ = scheduler.turn(
            now,
            Permission {
                read: true,
                process: true,
                memory: true,
            },
            &mut sink,
            Waker::noop(),
            || false,
        );
        let d = Delivery::new(sink, &inputs).unwrap();
        (f, owner, d, now)
    };

    // Pause policy: slot 1 Nacks earlier, slot 0 Nacks later; when both are due, slot 0 goes first.
    let (_f, _owner, mut d, now) = setup(RetryExhaustion::Pause);
    let b1 = d.next_attempt(now).unwrap().unwrap();
    let b2 = d.next_attempt(now).unwrap().unwrap();
    d.sent(b1.correlation, SendOutcome::Accepted, now).unwrap();
    d.sent(b2.correlation, SendOutcome::Accepted, now).unwrap();

    assert!(d.complete(&b2.correlation.calldata(), false, now).unwrap());
    let t_later = now + Duration::from_millis(5);
    assert!(
        d.complete(&b1.correlation.calldata(), false, t_later)
            .unwrap()
    );
    assert_eq!(d.next_deadline(), Some(now + Duration::from_millis(10)));

    // At t_both, both slots are due: slot 0 (head) must be chosen before slot 1.
    let t_both = t_later + Duration::from_millis(10);
    let r1 = d.next_attempt(t_both).unwrap().unwrap();
    assert_eq!(r1.correlation.calldata()[0], b1.correlation.calldata()[0]);
    let r2 = d.next_attempt(t_both).unwrap().unwrap();
    assert_eq!(r2.correlation.calldata()[0], b2.correlation.calldata()[0]);
    // Third retained batch remains gated while existing slots are retrying.
    assert!(d.next_attempt(t_both).unwrap().is_none());

    // Exhaust slot 0 into DeliveryPaused (used == max_attempts == 2 -> max_backoff = 40ms).
    d.sent(r1.correlation, SendOutcome::Accepted, t_both)
        .unwrap();
    assert!(
        d.complete(&r1.correlation.calldata(), false, t_both)
            .unwrap()
    );
    assert_eq!(d.next_deadline(), Some(t_both + Duration::from_millis(40)));
    assert!(d.builder_mut(t_both).is_none());

    // Fail policy: exhausting slot 1 fails closed without advancing checkpoint.
    let (_f2, owner2, mut d2, now2) = setup(RetryExhaustion::Fail);
    let a1 = d2.next_attempt(now2).unwrap().unwrap();
    let a2 = d2.next_attempt(now2).unwrap().unwrap();
    d2.sent(a1.correlation, SendOutcome::Accepted, now2)
        .unwrap();
    d2.sent(a2.correlation, SendOutcome::Accepted, now2)
        .unwrap();
    assert!(
        d2.complete(&a2.correlation.calldata(), false, now2)
            .unwrap()
    );
    let retry_at = d2.next_deadline().unwrap();
    let a2_retry = d2.next_attempt(retry_at).unwrap().unwrap();
    d2.sent(a2_retry.correlation, SendOutcome::Accepted, retry_at)
        .unwrap();
    assert!(matches!(
        d2.complete(&a2_retry.correlation.calldata(), false, retry_at),
        Err(DeliveryError::RetryExhausted)
    ));
    assert!(d2.is_stopped());
    assert_eq!(
        owner2
            .state()
            .unwrap()
            .records()
            .next()
            .unwrap()
            .committed_offset,
        0
    );
}

/// Scenario: Slot 0 hits a partial WAL append (`SlotPhase::Resolving`) while slot 1 is awaiting and then Acks out of order.
/// Guarantees: `Resolving` blocks `builder_mut` and `next_attempt` and dominates `next_deadline`, slot 1's Ack still releases its Arrow payload immediately, and both batches commit in order once slot 0 resolves.
#[test]
fn multi_in_flight_head_resolving_allows_tail_ack_and_payload_release() {
    use crate::receivers::filelog_receiver::scheduler::{
        Permission, ReaderKey, Scheduler,
        batch::Batcher,
        io::{AccessFailure, LinuxIo},
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
    use std::task::Waker;

    let f = Fixture::new();
    let path = f.write("app", b"one\ntwo\n");
    let inputs = f.inputs(|c| {
        c.batch.max_records = 1;
        c.batch.max_in_flight = 3;
        c.retry.initial_backoff = Duration::from_millis(10);
        c.retry.max_backoff = Duration::from_millis(25);
    });
    let mut owner = f.owner(&inputs);
    let seed = commit(&mut owner, &path, Context::Unrelated);
    let file_id = seed.file_id;
    let now = Instant::now();

    let io = LinuxIo(|_: ReaderKey, _: &mut dyn FnMut() -> bool| {
        open(&path).map_err(AccessFailure::from)
    });
    let mut scheduler = Scheduler::from_inputs(io, &inputs, 32, Arc::default(), now).unwrap();
    let (epoch, offset, resume) = (seed.epoch, seed.offset, seed.resume);
    let key = scheduler.admit(seed).unwrap();
    let mut sink = Batcher::new(&inputs, || now, || 123);
    sink.register(
        key,
        file_id,
        epoch,
        offset,
        resume,
        &cp::AdvisoryPath::from_unix_bytes(b"app").unwrap(),
    )
    .unwrap();
    let _ = scheduler.turn(
        now,
        Permission {
            read: true,
            process: true,
            memory: true,
        },
        &mut sink,
        Waker::noop(),
        || false,
    );
    assert_eq!(sink.builder.retained_len(), 2);

    let mut d = Delivery::new(sink, &inputs).unwrap();
    let first = d.next_attempt(now).unwrap().unwrap();
    let second = d.next_attempt(now).unwrap().unwrap();
    d.sent(first.correlation, SendOutcome::Accepted, now)
        .unwrap();
    d.sent(second.correlation, SendOutcome::Accepted, now)
        .unwrap();

    // Ack slot 0 and inject a partial WAL write so slot 0 enters Resolving.
    assert!(
        d.complete(&first.correlation.calldata(), true, now)
            .unwrap()
    );
    owner.store.inject_write_failure_after(0);
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::Blocked(Blocked {
            owner: PendingOwner::Batch,
            cause: Some(_),
        })
    ));
    let resolve_at = now + Duration::from_millis(25);
    assert_eq!(d.next_deadline(), Some(resolve_at));
    assert!(d.builder_mut(now).is_none());
    assert!(d.next_attempt(now).unwrap().is_none());

    // While slot 0 is Resolving, slot 1 Acks out of order and releases its Arrow payload immediately.
    assert!(
        d.complete(&second.correlation.calldata(), true, now)
            .unwrap()
    );
    assert!(
        d.builder()
            .builder
            .retained_at(1)
            .unwrap()
            .records
            .get(ArrowPayloadType::Logs)
            .is_none()
    );
    assert!(matches!(
        d.checkpoint(&mut owner, now).unwrap(),
        CheckpointOutcome::Blocked(Blocked {
            owner: PendingOwner::Batch,
            cause: None,
        })
    ));

    // At resolve_at, slot 0 resolves and commits, then slot 1 commits in order.
    let CheckpointOutcome::Applied(p1) = d.checkpoint(&mut owner, resolve_at).unwrap() else {
        panic!("expected resolved batch 1 checkpoint");
    };
    assert_eq!(p1[0].new_committed_offset, 4);
    let CheckpointOutcome::Applied(p2) = d.checkpoint(&mut owner, resolve_at).unwrap() else {
        panic!("expected batch 2 checkpoint");
    };
    assert_eq!(p2[0].new_committed_offset, 8);
    assert_eq!(
        owner
            .state()
            .unwrap()
            .get(&file_id)
            .unwrap()
            .committed_offset,
        8
    );
}
