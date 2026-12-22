// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::super::{
    decoder::{Encoding, OnDecodeError},
    framer::{LineBody, LineConfig, OversizeBehavior},
    multiline::{GroupingMode, MultilineConfig},
    multiline_pattern::{BoundaryPattern, PatternMode},
    partial_state::Framing,
    source::FileLocator,
};
use super::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Wake;

#[derive(Default)]
struct WakeCount(AtomicUsize);
impl Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        let _ = self.0.fetch_add(1, Ordering::Relaxed);
    }
}
struct FileData {
    bytes: Vec<u8>,
    locator: FileLocator,
}
struct Handle {
    id: usize,
    open: Rc<Cell<usize>>,
}
impl Drop for Handle {
    fn drop(&mut self) {
        self.open.set(self.open.get() - 1);
    }
}
struct FakeIo {
    files: Vec<FileData>,
    opens: Rc<Cell<usize>>,
    peak: usize,
    reads: usize,
    metadata_calls: usize,
    open_error: Option<i32>,
    read_error: Option<i32>,
    advance_on_read: Option<(Rc<Cell<Instant>>, Duration)>,
    calls: Rc<RefCell<Vec<(usize, u64, usize)>>>,
}
impl ReaderIo for FakeIo {
    type Handle = Handle;
    fn open(
        &mut self,
        key: ReaderKey,
        cancel: &mut dyn FnMut() -> bool,
    ) -> Result<Handle, AccessFailure> {
        if cancel() {
            return Err(AccessFailure::Cancelled);
        }
        if let Some(errno) = self.open_error.take() {
            return Err(AccessFailure::Environmental(
                std::io::Error::from_raw_os_error(errno),
            ));
        }
        self.opens.set(self.opens.get() + 1);
        self.peak = self.peak.max(self.opens.get());
        Ok(Handle {
            id: key.0 as usize,
            open: Rc::clone(&self.opens),
        })
    }
    fn metadata(
        &mut self,
        h: &Handle,
        cancel: &mut dyn FnMut() -> bool,
    ) -> Result<(FileLocator, u64), AccessFailure> {
        if cancel() {
            return Err(AccessFailure::Cancelled);
        }
        self.metadata_calls += 1;
        let f = &self.files[h.id];
        Ok((f.locator, f.bytes.len() as u64))
    }
    fn read(
        &mut self,
        h: &Handle,
        offset: u64,
        bytes: &mut [u8],
        cancel: &mut dyn FnMut() -> bool,
    ) -> Result<usize, AccessFailure> {
        if cancel() {
            return Err(AccessFailure::Cancelled);
        }
        if let Some(errno) = self.read_error.take() {
            return Err(AccessFailure::Environmental(
                std::io::Error::from_raw_os_error(errno),
            ));
        }
        self.reads += 1;
        if let Some((clock, delay)) = self.advance_on_read.take() {
            clock.set(clock.get() + delay);
        }
        self.calls.borrow_mut().push((h.id, offset, bytes.len()));
        let f = &self.files[h.id].bytes;
        let offset = (offset as usize).min(f.len());
        let n = bytes.len().min(f.len() - offset);
        bytes[..n].copy_from_slice(&f[offset..offset + n]);
        Ok(n)
    }
}
#[derive(Default)]
struct Sink {
    frames: Vec<Output>,
    blocked: bool,
    stop_at: Option<usize>,
    stop_at_preflight: Option<usize>,
    reject: bool,
    hold: bool,
    unresolved: BTreeSet<(ReaderKey, u32)>,
    preflights: usize,
}
impl BatchSink for Sink {
    fn preflight(&mut self, _: ReaderKey, _: u32) -> Flow {
        self.preflights += 1;
        if self.stop_at_preflight == Some(self.frames.len()) {
            self.blocked = true;
        }
        if self.blocked {
            Flow::Stop
        } else {
            Flow::Continue
        }
    }
    fn offer(&mut self, output: Output) -> Result<Flow, Rejected> {
        assert!(!self.blocked, "no second carry-over");
        if self.reject {
            return Err(Rejected { output });
        }
        if self.hold {
            let _ = self.unresolved.insert((output.key, output.epoch));
        }
        self.frames.push(output);
        if self.stop_at == Some(self.frames.len()) {
            self.blocked = true;
            Ok(Flow::Stop)
        } else {
            Ok(Flow::Continue)
        }
    }
    fn unresolved(&self, key: ReaderKey, epoch: u32) -> bool {
        self.unresolved.contains(&(key, epoch))
    }
}
fn line() -> LineConfig {
    LineConfig {
        encoding: Encoding::Utf8,
        on_decode_error: OnDecodeError::PreserveRaw,
        max_line_bytes: 128,
        max_record_bytes: 128,
        oversize: OversizeBehavior::Split,
    }
}
fn permission() -> Permission {
    Permission {
        read: true,
        process: true,
        memory: true,
    }
}
fn scheduler(
    files: &[&[u8]],
    bytes: usize,
    steps: usize,
    slots: usize,
    descriptors: usize,
    config: FramingConfig,
) -> Scheduler<FakeIo> {
    scheduler_with_timers(
        files,
        bytes,
        steps,
        slots,
        descriptors,
        config,
        Duration::from_millis(250),
        Duration::ZERO,
    )
}

fn scheduler_with_timers(
    files: &[&[u8]],
    bytes: usize,
    steps: usize,
    slots: usize,
    descriptors: usize,
    config: FramingConfig,
    eof_interval: Duration,
    force_flush_period: Duration,
) -> Scheduler<FakeIo> {
    let io = FakeIo {
        files: files
            .iter()
            .enumerate()
            .map(|(n, bytes)| FileData {
                bytes: bytes.to_vec(),
                locator: FileLocator {
                    device: 1,
                    inode: n as u64 + 1,
                },
            })
            .collect(),
        opens: Rc::new(Cell::new(0)),
        peak: 0,
        reads: 0,
        metadata_calls: 0,
        advance_on_read: None,
        open_error: None,
        read_error: None,
        calls: Rc::new(RefCell::new(Vec::new())),
    };
    let budget = config.slot_bytes(bytes).unwrap();
    let limits = Limits {
        readers: files.len(),
        descriptors,
        read_bytes: bytes,
        steps,
        partial_bytes: budget * slots,
        eof_interval,
        force_flush_period,
    };
    let mut s = Scheduler::new(
        io,
        limits,
        config,
        Arc::new(ProbeBudget::default()),
        Instant::now(),
    )
    .unwrap_or_else(|e| panic!("{e:?}"));
    let registry = Arc::new(super::super::identity::lease::LeaseRegistry::default());
    let owner = registry.owner("scheduler-test", files.len()).unwrap();
    for (id, _) in files.iter().enumerate() {
        let seed = ReaderSeed {
            decision: super::super::identity::decision::Decision::Register {
                anchor: super::super::identity::decision::Anchor::Beginning,
                superseded: None,
                reset: false,
            },
            file_id: cp::FileId::from_bytes((id as u128 + 1).to_le_bytes()),
            epoch: 7,
            offset: 0,
            resume: cp::FramingResume::Clean,
            frontier: cp::CommittedFrontierWindow::empty(),
            fingerprint: Vec::new(),
            lease: owner.acquire(s.io.files[id].locator).unwrap(),
        };
        assert_eq!(s.admit(seed).unwrap(), ReaderKey(id as u64, 0));
    }
    s
}
fn tick(s: &mut Scheduler<FakeIo>, sink: &mut Sink, now: Instant) -> Turn {
    let t = s.turn(now, permission(), sink, Waker::noop(), || false);
    assert!(
        t.bytes <= s.limits.read_bytes && t.steps <= s.limits.steps,
        "{t:?}"
    );
    assert!(s.io.opens.get() <= s.limits.descriptors);
    assert!(s.deadlines.len() <= s.readers.len());
    assert!(s.slots * s.slot_bytes <= s.limits.partial_bytes);
    assert!(!matches!(t.reason, Reason::Terminal(_)), "{t:?}");
    t
}
fn frames(s: &mut Scheduler<FakeIo>, sink: &mut Sink, count: usize, now: Instant) {
    for _ in 0..2000 {
        if sink.frames.len() >= count {
            return;
        }
        let t = tick(s, sink, now);
        assert!(
            !matches!(
                t.reason,
                Reason::Transition(_) | Reason::Framing(_) | Reason::Source(_)
            ),
            "{t:?}"
        );
    }
    panic!("wanted {count} frames, got {}", sink.frames.len());
}
fn park_at_eof(s: &mut Scheduler<FakeIo>, sink: &mut Sink, readers: usize, now: Instant) {
    for _ in 0..100 {
        if s.deadlines.len() == readers {
            return;
        }
        let turn = tick(s, sink, now);
        assert!(
            matches!(
                turn.reason,
                Reason::Progress | Reason::Capacity | Reason::Eof
            ),
            "{turn:?}"
        );
    }
    panic!("readers did not reach EOF");
}
fn body(output: &Output) -> &[u8] {
    let b = match &output.frame {
        Frame::Line(f) => &f.body,
        Frame::Multiline(f) => &f.body,
    };
    match b {
        LineBody::Text(s) => s.as_bytes(),
        LineBody::Bytes(b) => b,
    }
}

/// Scenario: A continuously ready file runs beside two short files.
/// Guarantees: Round-robin grants recurring turns without waiting for hot-file EOF.
#[test]
fn hot_reader_cannot_starve_ready_readers() {
    let hot = b"hot\n".repeat(1000);
    let mut s = scheduler(
        &[&hot, b"one\n", b"two\n"],
        8,
        16,
        3,
        3,
        FramingConfig::Line(line()),
    );
    let mut sink = Sink::default();
    let now = Instant::now();
    frames(&mut s, &mut sink, 10, now);
    assert!(
        sink.frames
            .iter()
            .take(10)
            .any(|f| f.key == ReaderKey(1, 0))
    );
    assert!(
        sink.frames
            .iter()
            .take(10)
            .any(|f| f.key == ReaderKey(2, 0))
    );
    assert!(s.io.files[0].bytes.len() as u64 > s.readers[0].as_ref().unwrap().window.end);
}

/// Scenario: UTF-16 decoding, long lines and BOM replay share tiny turn limits.
/// Guarantees: Small byte and processing turns preserve decoded bodies and original source ranges.
#[test]
fn utf16_source_and_step_budgets_preserve_ranges() {
    let mut c = line();
    c.encoding = Encoding::Utf16Le;
    let input = [0xff, 0xfe, b'a', 0, b'\n', 0, b'b', 0, b'\n', 0];
    let mut s = scheduler(&[&input], 3, 3, 1, 1, FramingConfig::Line(c));
    let mut sink = Sink::default();
    let now = Instant::now();

    for _ in 0..100 {
        let _ = tick(&mut s, &mut sink, now);

        if sink.frames.len() == 2 {
            break;
        }
    }
    assert_eq!(
        sink.frames.iter().map(body).collect::<Vec<_>>(),
        [b"a", b"b"]
    );

    assert_eq!(sink.frames[0].frame.range().start, 0);
    assert_eq!(sink.frames[0].frame.range().end, 6);
}

/// Scenario: EOF and environmental retry expire while read permission is absent.
/// Guarantees: Pauses perform no I/O, expose no spinning deadline, and retain one timer per reader.
#[test]
fn deadlines_survive_pause_without_spinning() {
    let mut s = scheduler(&[b""], 8, 32, 1, 1, FramingConfig::Line(line()));
    let mut sink = Sink::default();
    let now = Instant::now();
    assert!(matches!(tick(&mut s, &mut sink, now).reason, Reason::Eof));
    let deadline = s.next_deadline(permission(), &sink).unwrap();
    let reads = s.io.reads;
    let paused = Permission {
        read: false,
        ..permission()
    };
    for _ in 0..20 {
        assert!(matches!(
            s.turn(deadline, paused, &mut sink, Waker::noop(), || false)
                .reason,
            Reason::Paused
        ));
    }
    assert_eq!(s.io.reads, reads);
    assert_eq!(s.deadlines.len(), 1);
    assert_eq!(s.next_deadline(paused, &sink), None);
    s.io.files[0].bytes.extend_from_slice(b"new\n");
    s.io.read_error = Some(11);
    assert!(matches!(
        tick(&mut s, &mut sink, deadline).reason,
        Reason::Retry(_)
    ));
    assert_eq!(s.deadlines.len(), 1);
    let retry = s.next_deadline(permission(), &sink).unwrap();
    assert!(matches!(
        s.turn(retry, paused, &mut sink, Waker::noop(), || false)
            .reason,
        Reason::Paused
    ));
    assert_eq!(s.deadlines.len(), 1);
    assert!(matches!(
        tick(&mut s, &mut sink, retry).reason,
        Reason::Progress
    ));
    assert_eq!(body(&sink.frames[0]), b"new");
    assert!(matches!(tick(&mut s, &mut sink, retry).reason, Reason::Eof));
}

/// Scenario: Two long partial records alternate through one resident descriptor.
/// Guarantees: Eviction preserves payload, source frontier and exact emitted bodies.
#[test]
fn descriptor_turnover_preserves_partial_progress() {
    let a = [b'a'; 100];
    let b = [b'b'; 100];
    let mut aa = a.to_vec();
    aa.push(b'\n');
    let mut bb = b.to_vec();
    bb.push(b'\n');
    let mut s = scheduler(&[&aa, &bb], 16, 32, 2, 1, FramingConfig::Line(line()));
    let mut sink = Sink::default();
    frames(&mut s, &mut sink, 2, Instant::now());
    assert_eq!(s.io.peak, 1);
    assert!(sink.frames.iter().any(|f| body(f) == a));
    assert!(sink.frames.iter().any(|f| body(f) == b));
}

/// Scenario: Reopening a partially consumed source observes replacement, shrink or rewrite.
/// Guarantees: Typed transition outcomes stop that reader before mixing retained bytes with new input.
#[test]
fn reopen_validates_locator_size_and_provisional_guard() {
    for change in [
        Transition::Replaced,
        Transition::Shrunk,
        Transition::Changed,
    ] {
        let mut s = scheduler(
            &[b"abcdef\n", b"other\n"],
            3,
            32,
            2,
            1,
            FramingConfig::Line(line()),
        );
        let mut sink = Sink::default();
        let now = Instant::now();
        let _ = tick(&mut s, &mut sink, now);
        let _ = tick(&mut s, &mut sink, now);
        match change {
            Transition::Replaced => s.io.files[0].locator.inode += 10,
            Transition::Shrunk => s.io.files[0].bytes.clear(),
            Transition::Changed => s.io.files[0].bytes[0] = b'x',
            _ => unreachable!(),
        }
        let mut found = false;
        for _ in 0..30 {
            let t = tick(&mut s, &mut sink, now);
            if matches!(t.reason, Reason::Transition(c) if c == change) {
                found = true;
                break;
            }
        }
        assert!(found, "{change:?}");
        assert!(sink.frames.iter().all(|f| f.key != ReaderKey(0, 0)));
        assert_eq!(s.readers[0].as_ref().unwrap().evidence.applied_offset, 0);
        assert_eq!(s.readers[0].as_ref().unwrap().epoch, 7);
    }
}

/// Scenario: an evicted reader still owns a complete record when its next reopen fails temporarily.
/// Guarantees: drain visits the reader during backoff, emits only its retained bytes, and never retries the open.
#[test]
fn drain_evicted_reader_during_reopen_backoff() {
    let now = Instant::now();
    let mut s = scheduler(
        &[b"one\ntwo\npart"],
        64,
        16,
        1,
        1,
        FramingConfig::Line(line()),
    );
    let mut sink = Sink {
        stop_at: Some(1),
        ..Sink::default()
    };
    frames(&mut s, &mut sink, 1, now);
    let stamp = s.readers[0].as_ref().unwrap().last_service;
    s.evict_handle(stamp, 0);
    sink.blocked = false;
    s.resume_sink();
    s.io.open_error = Some(libc::EACCES);
    let turn = tick(&mut s, &mut sink, now);
    assert!(matches!(turn.reason, Reason::Retry(e) if e.raw_os_error() == Some(libc::EACCES)));
    s.io.open_error = Some(libc::EACCES);
    let calls = (s.io.reads, s.io.metadata_calls);
    s.io.files[0].bytes.clear();
    s.stop_source_reads();
    frames(&mut s, &mut sink, 2, now);
    assert_eq!(body(&sink.frames[1]), b"two");
    let done = tick(&mut s, &mut sink, now);
    assert!(done.key.is_none() && matches!(done.reason, Reason::Idle));
    assert_eq!(s.io.open_error, Some(libc::EACCES));
    assert_eq!((s.io.reads, s.io.metadata_calls), calls);
}

/// Scenario: Open descriptors are unavailable at the OS level.
/// Guarantees: EMFILE backs off new opens globally, retains slots and never quarantines identities.
#[test]
fn descriptor_exhaustion_uses_bounded_global_backoff() {
    let mut s = scheduler(&[b"a\n", b"b\n"], 8, 32, 2, 2, FramingConfig::Line(line()));
    s.io.open_error = Some(24);
    let mut sink = Sink::default();
    let now = Instant::now();
    assert!(matches!(
        tick(&mut s, &mut sink, now).reason,
        Reason::Retry(_)
    ));
    assert!(matches!(
        tick(&mut s, &mut sink, now).reason,
        Reason::OpenBackoff
    ));
    assert_eq!(s.io.opens.get(), 0);
    assert_eq!(s.deadlines.len(), 2);
    assert_eq!(s.slots, 0);
    frames(&mut s, &mut sink, 2, now + Duration::from_millis(250));
    assert!(
        s.readers
            .iter()
            .flatten()
            .all(|r| r.read_state == ReadState::Running)
    );
}

/// Scenario: One partial slot serves multiple continuously backlogged readers.
/// Guarantees: Completed source-byte allowance yields capacity FIFO without needing EOF.
#[test]
fn partial_capacity_yields_at_clean_record_boundaries() {
    let hot = b"a\n".repeat(100);
    let mut s = scheduler(
        &[&hot, b"one\n", b"two\n"],
        8,
        16,
        1,
        3,
        FramingConfig::Line(line()),
    );
    let mut sink = Sink::default();
    frames(&mut s, &mut sink, 12, Instant::now());
    let one = sink
        .frames
        .iter()
        .position(|f| f.key == ReaderKey(1, 0))
        .unwrap();
    let two = sink
        .frames
        .iter()
        .position(|f| f.key == ReaderKey(2, 0))
        .unwrap();
    assert!(one < two && two < 12);
    assert!(s.slots <= 1);
    for f in sink.frames.iter().filter(|f| f.key == ReaderKey(0, 0)) {
        assert_eq!(body(f), b"a");
    }
}

/// Scenario: A slot holder reaches EOF with an unfinished record and idle flush disabled.
/// Guarantees: Other readers park without reads or extra opens; the existing payload stays charged.
#[test]
fn unfinished_eof_retains_capacity_without_reading_waiters() {
    let mut s = scheduler(
        &[b"partial", b"ready\n"],
        16,
        64,
        1,
        2,
        FramingConfig::Line(line()),
    );
    let mut sink = Sink::default();
    let now = Instant::now();
    for _ in 0..10 {
        let _ = tick(&mut s, &mut sink, now);
    }
    assert!(sink.frames.is_empty());
    assert_eq!(s.slots, 1);
    assert_eq!(s.waiting.len(), 1);
    assert!(s.io.calls.borrow().iter().all(|(id, _, _)| *id == 0));
    assert_eq!(s.io.opens.get(), 1);
    assert!(
        s.readers[0]
            .as_ref()
            .unwrap()
            .partial
            .as_ref()
            .unwrap()
            .used()
            <= s.slot_bytes
    );
}

/// Scenario: Multiline start-pattern lookahead has consumed the next header when capacity yields.
/// Guarantees: Replay resumes at the completed boundary with exact ranges and guard evidence.
#[test]
fn multiline_lookahead_yield_replays_only_later_work() {
    let c = FramingConfig::Multiline(
        MultilineConfig {
            line: line(),
            max_lines: 100,
            mode: GroupingMode::Start,
        },
        BoundaryPattern::compile("^H", PatternMode::Text).unwrap(),
    );
    let mut s = scheduler(
        &[b"H1\nbody\nH2\nend\nH3\n", b"HotherXX\nHnext\n"],
        8,
        16,
        1,
        2,
        c,
    );
    let mut sink = Sink::default();
    frames(&mut s, &mut sink, 3, Instant::now());
    let first = sink
        .frames
        .iter()
        .find(|f| f.key == ReaderKey(0, 0))
        .unwrap();
    assert_eq!(body(first), b"H1\nbody");
    assert_eq!(first.frame.range().end, 8);
    assert_eq!(
        first.frontier.guard().unwrap(),
        CommittedFrontierGuard::compute(8, b"H1\nbody\n").unwrap()
    );
    assert!(sink.frames.iter().any(|f| f.key == ReaderKey(1, 0)));
    assert!(sink.frames.iter().any(|f| body(f) == b"H2\nend"));
}

/// Scenario: Discovery holds both transient descriptors when a reader requests reopening.
/// Guarantees: Release wakes the reader and discovery cannot reacquire ahead of its registered request.
#[test]
fn probe_contention_has_notification_and_reader_handoff() {
    let mut s = scheduler(&[b"a\n"], 8, 32, 1, 1, FramingConfig::Line(line()));
    let budget = Arc::clone(&s.probe_budget);
    let discovery = budget.try_reserve().unwrap();
    let count = Arc::new(WakeCount::default());
    let wake = Waker::from(Arc::clone(&count));
    let mut sink = Sink::default();
    let now = Instant::now();
    assert!(matches!(
        s.turn(now, permission(), &mut sink, &wake, || false).reason,
        Reason::Probe
    ));
    assert_eq!(s.io.opens.get(), 0);
    drop(discovery);
    assert_eq!(count.0.load(Ordering::Relaxed), 1);
    assert!(budget.try_reserve().is_none());
    s.resources_changed();
    frames(&mut s, &mut sink, 1, now);
    assert!(budget.try_reserve().is_some());
}

/// Scenario: Cancellation arrives with a pending reader probe request.
/// Guarantees: Priority is relinquished and no source read or descriptor acquisition occurs.
#[test]
fn cancellation_releases_probe_priority() {
    let mut s = scheduler(&[b"a\n"], 8, 32, 1, 1, FramingConfig::Line(line()));
    let budget = Arc::clone(&s.probe_budget);
    let discovery = budget.try_reserve().unwrap();
    let mut sink = Sink::default();
    let now = Instant::now();
    assert!(matches!(tick(&mut s, &mut sink, now).reason, Reason::Probe));
    drop(discovery);
    assert!(matches!(
        s.turn(now, permission(), &mut sink, Waker::noop(), || true)
            .reason,
        Reason::Cancelled
    ));
    assert!(budget.try_reserve().is_some());
    assert_eq!(s.io.reads, 0);
}

/// Scenario: Batch preflight refuses work before a reader has opened or framed anything.
/// Guarantees: Known batch limits prevent source operations and partial payload allocation.
#[test]
fn preflight_runs_before_source_and_replay() {
    let mut s = scheduler(&[b"a\nb\n"], 8, 3, 1, 1, FramingConfig::Line(line()));
    let mut sink = Sink {
        blocked: true,
        ..Sink::default()
    };
    let now = Instant::now();
    assert!(matches!(
        tick(&mut s, &mut sink, now).reason,
        Reason::Paused
    ));
    assert_eq!(s.io.reads, 0);
    assert_eq!(s.slots, 0);
    sink.blocked = false;
    s.resume_sink();
    frames(&mut s, &mut sink, 1, now);
    sink.blocked = true;
    let read = s.io.reads;
    let end = s.readers[0].as_ref().unwrap().window.end;
    assert!(matches!(
        tick(&mut s, &mut sink, now).reason,
        Reason::Paused
    ));
    assert_eq!(sink.frames.len(), 1);
    assert_eq!(s.io.reads, read);
    assert_eq!(s.readers[0].as_ref().unwrap().window.end, end);
}

/// Scenario: preflight stops a reader after its first accepted output, rather than offer returning Stop.
/// Guarantees: a productive reader yields to its peer after the batch is resolved.
#[test]
fn preflight_pause_after_output_yields_to_peer() {
    let hot = b"hot\n".repeat(128);
    let mut s = scheduler(&[&hot, b"new\n"], 8, 64, 2, 2, FramingConfig::Line(line()));
    let mut sink = Sink {
        stop_at_preflight: Some(1),
        ..Sink::default()
    };
    let now = Instant::now();
    let paused = tick(&mut s, &mut sink, now);
    assert!(matches!(paused.reason, Reason::Paused));
    assert_eq!(paused.key, Some(ReaderKey(0, 0)));
    assert_eq!(sink.frames.len(), 1);
    sink.stop_at_preflight = None;
    sink.blocked = false;
    s.resume_sink();
    let resumed = tick(&mut s, &mut sink, now);
    assert_eq!(resumed.key, Some(ReaderKey(1, 0)));
    assert!(sink.frames.iter().any(|frame| body(frame) == b"new"));
    assert!(s.readers[0].as_ref().unwrap().window.end < hot.len() as u64);
}

/// Scenario: The sink owns one carry-over and other pause reasons remain active after its resolution.
/// Guarantees: Stop consumes exactly one output and resuming the sink does not grant read or pressure permission.
#[test]
fn stop_ownership_and_independent_pause_reasons() {
    let mut s = scheduler(&[b"a\nb\nc\n"], 8, 64, 1, 1, FramingConfig::Line(line()));
    let mut sink = Sink {
        stop_at: Some(1),
        ..Sink::default()
    };
    let now = Instant::now();
    frames(&mut s, &mut sink, 1, now);
    let reads = s.io.reads;
    for _ in 0..4 {
        assert!(matches!(
            tick(&mut s, &mut sink, now).reason,
            Reason::Paused
        ));
    }
    assert_eq!(sink.frames.len(), 1);
    assert_eq!(s.io.reads, reads);
    assert_eq!(s.slots, 1);
    sink.blocked = false;
    s.resume_sink();
    for paused in [
        Permission {
            read: false,
            ..permission()
        },
        Permission {
            process: false,
            ..permission()
        },
        Permission {
            memory: false,
            ..permission()
        },
    ] {
        assert!(matches!(
            s.turn(now, paused, &mut sink, Waker::noop(), || false)
                .reason,
            Reason::Paused
        ));
    }
    frames(&mut s, &mut sink, 3, now);
    assert_eq!(
        sink.frames.iter().map(body).collect::<Vec<_>>(),
        [b"a", b"b", b"c"]
    );
}

/// Scenario: A sink unexpectedly rejects an owned frame.
/// Guarantees: The exact output and reservation remain retained with a sticky terminal disposition.
#[test]
fn unexpected_sink_failure_preserves_output_and_accounting() {
    let mut s = scheduler(&[b"a\nb\n"], 8, 64, 1, 1, FramingConfig::Line(line()));
    let mut sink = Sink {
        reject: true,
        ..Sink::default()
    };
    let now = Instant::now();
    let t = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert!(matches!(t.reason, Reason::Terminal(Fault::SinkRejected)));
    assert_eq!(body(s.rejected.as_ref().unwrap()), b"a");
    assert_eq!(s.slots, 1);
    assert!(sink.frames.is_empty());
    let read = s.io.reads;
    s.resume_sink();
    assert!(matches!(
        s.turn(now, permission(), &mut sink, Waker::noop(), || false)
            .reason,
        Reason::Terminal(Fault::SinkRejected)
    ));
    assert_eq!(s.io.reads, read);
    assert_eq!(s.readers[0].as_ref().unwrap().evidence.applied_offset, 0);
}

/// Scenario: The sink rejects a buffered multiline record during drain after descriptor eviction.
/// Guarantees: Resume cannot clear the terminal fault, replace the rejected output, or advance I/O or applied progress.
#[test]
fn drain_sink_rejection_is_sticky() {
    let config = FramingConfig::Multiline(
        MultilineConfig {
            line: line(),
            max_lines: 10,
            mode: GroupingMode::End,
        },
        BoundaryPattern::compile("^END$", PatternMode::Text).unwrap(),
    );
    let mut s = scheduler(&[b"a\nEND\nb\nEND\nc\nEND\n"], 32, 64, 1, 1, config);
    let mut sink = Sink {
        stop_at: Some(1),
        ..Sink::default()
    };
    let now = Instant::now();
    frames(&mut s, &mut sink, 1, now);
    let stamp = s.readers[0].as_ref().unwrap().last_service;
    s.evict_handle(stamp, 0);
    s.io.open_error = Some(libc::EACCES);
    let io = (s.io.reads, s.io.metadata_calls);
    s.stop_source_reads();
    sink.blocked = false;
    sink.reject = true;
    s.resume_sink();

    for _ in 0..2 {
        let t = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
        assert!(matches!(t.reason, Reason::Terminal(Fault::SinkRejected)));
        assert!(s.sink_stopped);
        let rejected = s.rejected.as_ref().unwrap();
        assert_eq!(body(rejected), b"b\nEND");
        let range = rejected.frame.range();
        assert_eq!(range.start..range.end, 6..12);
        let reader = s.readers[0].as_ref().unwrap();
        let partial = reader.partial.as_ref().unwrap();
        assert_eq!(s.slots, 1);
        assert!(partial.used() + rejected.frame.retained_capacity() <= s.slot_bytes);
        assert_eq!(reader.evidence.applied_offset, 0);
        assert_eq!(sink.frames.len(), 1);
        assert_eq!((s.io.reads, s.io.metadata_calls), io);
        assert_eq!(s.io.open_error, Some(libc::EACCES));
        sink.reject = false;
        s.resume_sink();
    }
}

/// Scenario: Draining buffered input encounters malformed UTF-8 before the end of the reader's retained bytes.
/// Guarantees: The reader halts with its unfinished slot still charged, and no later record is emitted.
#[test]
fn drain_framing_failure_halts_reader() {
    let mut config = line();
    config.on_decode_error = OnDecodeError::Fail;
    let mut s = scheduler(
        &[b"ok\nbad\xff\nlater\n"],
        32,
        64,
        1,
        1,
        FramingConfig::Line(config),
    );
    let mut sink = Sink {
        stop_at: Some(1),
        ..Sink::default()
    };
    let now = Instant::now();
    frames(&mut s, &mut sink, 1, now);
    s.stop_source_reads();
    sink.blocked = false;
    s.resume_sink();
    assert!(matches!(
        tick(&mut s, &mut sink, now).reason,
        Reason::Framing(_)
    ));
    let reader = s.readers[0].as_ref().unwrap();
    assert!(reader.read_state == ReadState::Halted);
    assert!(reader.partial.as_ref().unwrap().unfinished());
    assert_eq!(s.slots, 1);
    assert!(tick(&mut s, &mut sink, now).key.is_none());
    assert_eq!(sink.frames.len(), 1);
}

/// Scenario: The least-recently-served handle owns unresolved batch progress.
/// Guarantees: Descriptor pressure parks work until composition resolves the delta and notifies the scheduler.
#[test]
fn unresolved_delta_vetoes_eviction() {
    let mut s = scheduler(&[b"a\n", b"b\n"], 8, 64, 2, 1, FramingConfig::Line(line()));
    let mut sink = Sink {
        hold: true,
        ..Sink::default()
    };
    let now = Instant::now();
    frames(&mut s, &mut sink, 1, now);
    assert!(matches!(
        tick(&mut s, &mut sink, now).reason,
        Reason::Descriptors
    ));
    assert!(s.readers[0].as_ref().unwrap().handle.is_some());
    assert_eq!(sink.frames.len(), 1);
    sink.unresolved.clear();
    s.resources_changed();
    frames(&mut s, &mut sink, 2, now);
    assert_eq!(sink.frames[1].key, ReaderKey(1, 0));
}

/// Scenario: A live ownership token spans eviction, a retained batch and a deadline wait.
/// Guarantees: None of these scheduling operations releases ownership or changes supplied identity state.
#[test]
fn lease_and_identity_survive_eviction_and_ack_waits() {
    let registry = Arc::new(super::super::identity::lease::LeaseRegistry::default());
    let owner = registry.owner("lease-test", 1).unwrap();
    let competing = registry.owner("competitor", 1).unwrap();
    let mut s = scheduler(
        &[b"long partial", b"b\n"],
        4,
        32,
        2,
        1,
        FramingConfig::Line(line()),
    );
    let locator = s.readers[0].as_ref().unwrap().lease.locator();
    s.readers[0].as_mut().unwrap().lease = owner.acquire(locator).unwrap();
    let mut sink = Sink {
        stop_at: Some(1),
        ..Sink::default()
    };
    frames(&mut s, &mut sink, 1, Instant::now());
    assert!(competing.acquire(locator).is_err());
    let r = s.readers[0].as_ref().unwrap();
    assert_eq!(r.key, ReaderKey(0, 0));
    assert_eq!(r.epoch, 7);
    assert_eq!(r.evidence.applied_offset, 0);
    drop(s);
    assert!(competing.acquire(locator).is_ok());
}

/// Scenario: Cancellation becomes visible immediately after a completed source read.
/// Guarantees: The bytes remain owned and the next authorized turn emits each frame exactly once.
#[test]
fn cancellation_between_read_and_framing_retains_remainder() {
    let mut s = scheduler(&[b"a\nb\n"], 8, 64, 1, 1, FramingConfig::Line(line()));
    let calls = Rc::clone(&s.io.calls);
    let mut sink = Sink::default();
    let now = Instant::now();
    let t = s.turn(now, permission(), &mut sink, Waker::noop(), || {
        !calls.borrow().is_empty()
    });
    assert!(matches!(t.reason, Reason::Cancelled));
    assert!(sink.frames.is_empty());
    assert_eq!(
        s.readers[0]
            .as_ref()
            .unwrap()
            .partial
            .as_ref()
            .unwrap()
            .input,
        b"a\nb\n"
    );
    frames(&mut s, &mut sink, 2, now);
    assert_eq!(
        sink.frames.iter().map(body).collect::<Vec<_>>(),
        [b"a", b"b"]
    );
}

/// Scenario: A resident source is rewritten after its reader yields its partial slot.
/// Guarantees: Revalidation occurs despite residency and rejects changed boundary evidence before replay.
#[test]
fn resident_capacity_yield_requires_revalidation() {
    let mut s = scheduler(
        &[b"aa\nbb\ncc\n", b"other\n"],
        3,
        12,
        1,
        2,
        FramingConfig::Line(line()),
    );
    let mut sink = Sink::default();
    let now = Instant::now();
    for _ in 0..100 {
        let _ = tick(&mut s, &mut sink, now);
        let r = s.readers[0].as_ref().unwrap();
        if r.partial.is_none() && r.window.end != 0 {
            break;
        }
    }
    assert!(s.readers[0].as_ref().unwrap().partial.is_none());
    assert!(s.readers[0].as_ref().unwrap().handle.is_some());
    s.io.files[0].bytes[0] = b'x';
    let mut changed = false;
    for _ in 0..200 {
        let t = tick(&mut s, &mut sink, now);
        if matches!(t.reason, Reason::Transition(Transition::Changed)) {
            changed = true;
            break;
        }
    }
    assert!(changed);
    assert!(
        sink.frames
            .iter()
            .filter(|f| f.key == ReaderKey(0, 0))
            .all(|f| f.frame.range().end <= 6)
    );
}

/// Scenario: A long split record spans several service allowances while another reader waits.
/// Guarantees: Nonfinal fragments keep their reservation and fragment identity until the logical record completes.
#[test]
fn split_fragments_do_not_release_partial_slot_early() {
    let mut c = line();
    c.max_line_bytes = 4;
    c.max_record_bytes = 4;
    let mut s = scheduler(
        &[b"abcdefghijkl\n", b"z\n"],
        4,
        12,
        1,
        2,
        FramingConfig::Line(c),
    );
    let mut sink = Sink::default();
    frames(&mut s, &mut sink, 1, Instant::now());
    assert!(!sink.frames[0].frame.complete_record());
    assert_eq!(s.slots, 1);
    assert!(s.readers[0].as_ref().unwrap().partial.is_some());
    frames(&mut s, &mut sink, 4, Instant::now());
    let first_other = sink
        .frames
        .iter()
        .position(|f| f.key == ReaderKey(1, 0))
        .unwrap();
    assert!(sink.frames[first_other - 1].frame.complete_record());
    assert!(
        sink.frames[..first_other]
            .iter()
            .all(|f| f.key == ReaderKey(0, 0) && f.epoch == 7)
    );
}

/// Scenario: Repeated environmental reads fail for longer than the exponential ramp.
/// Guarantees: Delay saturates at 30 seconds with one timer and no identity or checkpoint mutation.
#[test]
fn environmental_retry_saturates_without_quarantine() {
    let mut s = scheduler(&[b"a\n"], 8, 64, 1, 1, FramingConfig::Line(line()));
    let mut sink = Sink::default();
    let mut now = Instant::now();
    // First error is the content read after empty initial validation.
    for attempt in 0..12 {
        s.io.read_error = Some(5);
        let t = tick(&mut s, &mut sink, now);
        assert!(matches!(t.reason, Reason::Retry(_)), "{t:?}");
        let deadline = s.next_deadline(permission(), &sink).unwrap();
        assert_eq!(
            deadline.duration_since(now),
            Duration::from_millis((250u64 << attempt.min(7)).min(30_000))
        );
        assert_eq!(s.deadlines.len(), 1);
        now = deadline;
    }
    let r = s.readers[0].as_ref().unwrap();
    assert!(r.read_state == ReadState::Running);
    assert_eq!(r.evidence.applied_offset, 0);
    assert_eq!(r.epoch, 7);
}

/// Scenario: An empty EOF reader had retained reusable framing allocations after a raw-body output.
/// Guarantees: EOF drops actual owned capacity before releasing the slot to a waiting reader.
#[test]
fn empty_eof_releases_payload_capacity() {
    let mut s = scheduler(&[b"abc\n"], 8, 64, 1, 1, FramingConfig::Line(line()));
    let mut sink = Sink::default();
    let now = Instant::now();
    frames(&mut s, &mut sink, 1, now);
    for _ in 0..10 {
        if matches!(tick(&mut s, &mut sink, now).reason, Reason::Eof) {
            break;
        }
    }
    assert_eq!(s.slots, 0);
    assert!(s.readers[0].as_ref().unwrap().partial.is_none());
    s.io.files[0].bytes.extend_from_slice(b"next\n");
    frames(&mut s, &mut sink, 2, now + Duration::from_millis(250));
    assert_eq!(body(&sink.frames[1]), b"next");
    assert_eq!(sink.frames[1].frame.range().start, 4);
}

/// Scenario: An invalid deadline cannot be represented by the scheduling clock.
/// Guarantees: Configuration fails before any source activity and timer insertion cannot wrap.
#[test]
fn deadline_overflow_is_explicit() {
    let mut s = scheduler(&[b""], 8, 32, 1, 1, FramingConfig::Line(line()));
    assert_eq!(
        s.park_until(0, Instant::now(), Duration::MAX),
        Err(Fault::DeadlineOverflow)
    );
    assert!(s.deadlines.is_empty());
    assert_eq!(s.io.reads, 0);
}

/// Scenario: Several protected residents precede an eligible descriptor under a small step budget.
/// Guarantees: Eviction scanning resumes across control turns and selects the least-recently-served eligible handle.
#[test]
fn eviction_walk_is_bounded_and_resumable() {
    let mut s = scheduler(
        &[b"a\n", b"b\n", b"c\n", b"d\n"],
        8,
        64,
        4,
        3,
        FramingConfig::Line(line()),
    );
    let mut sink = Sink::default();
    let now = Instant::now();
    frames(&mut s, &mut sink, 3, now);
    for id in 0..2 {
        s.pin(ReaderKey(id as u64, 0)).unwrap();
    }
    s.limits.steps = 2;
    frames(&mut s, &mut sink, 4, now);
    assert!(s.readers[0].as_ref().unwrap().handle.is_some());
    assert!(s.readers[1].as_ref().unwrap().handle.is_some());
    assert!(s.readers[2].as_ref().unwrap().handle.is_none());
    assert_eq!(s.io.peak, 3);
}

/// Scenario: A real Linux source is reopened after retaining a prefix and a committed guard.
/// Guarantees: The production read adapter validates exact evidence and reports rewritten bytes as a transition.
#[test]
fn linux_adapter_checks_real_source_evidence() {
    use super::super::source::{SourceFile, SymlinkPolicy};
    use super::io::LinuxIo;
    use std::fs::{File, OpenOptions};
    use std::os::unix::fs::FileExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    std::fs::write(&path, b"prefix\nline\n").unwrap();
    let parent = File::open(dir.path()).unwrap();
    let source =
        SourceFile::open_at(&parent, c"log", SymlinkPolicy::Reject, None, || false).unwrap();
    let evidence = Evidence {
        locator: source.locator(),
        fingerprint: b"prefix".to_vec(),
        fingerprint_offset: 0,
        applied_offset: 7,
        resume_end: 0,
        applied_guard: CommittedFrontierGuard::compute(7, b"prefix\n").unwrap(),
    };
    drop(source);
    // The test owns a private directory with one known allowed file. Production
    // supplies its existing pin-bound path/target/namespace policy at this seam.
    let mut io = LinuxIo(|_: ReaderKey, cancel: &mut dyn FnMut() -> bool| {
        SourceFile::open_at(
            &parent,
            c"log",
            SymlinkPolicy::Reject,
            Some(evidence.locator),
            cancel,
        )
        .map_err(AccessFailure::from)
    });
    let handle = io.open(ReaderKey(4, 0), &mut || false).unwrap();
    let mut window = Window::empty();
    window.append(b"prefix\nline").unwrap();
    let mut validate = Validation::default();
    let mut scratch = [0; 3];
    let mut complete = false;
    for _ in 0..32 {
        if validate
            .step(
                &mut io,
                &handle,
                &evidence,
                &window,
                &mut scratch,
                &mut || false,
            )
            .unwrap()
            .0
        {
            complete = true;
            break;
        }
    }
    assert!(complete);
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .write_all_at(b"X", 8)
        .unwrap();
    let mut validate = Validation::default();
    let mut changed = false;
    for _ in 0..32 {
        match validate.step(
            &mut io,
            &handle,
            &evidence,
            &window,
            &mut scratch,
            &mut || false,
        ) {
            Err(AccessFailure::Transition(Transition::Changed)) => {
                changed = true;
                break;
            }
            Ok((false, _)) => {}
            result => panic!("{result:?}"),
        }
    }
    assert!(changed);
}

/// Scenario: Capacity yielding resumes text at a nonzero boundary containing a BOM-shaped scalar.
/// Guarantees: Re-admission never restarts BOM stripping across UTF-8 or either UTF-16 encoding.
#[test]
fn capacity_replay_preserves_noninitial_bom_and_encoding() {
    for encoding in [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be] {
        let encode = |text: &str| -> Vec<u8> {
            match encoding {
                Encoding::Utf8 => text.as_bytes().to_vec(),
                Encoding::Utf16Le => text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
                Encoding::Utf16Be => text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
                _ => unreachable!(),
            }
        };
        let data = encode("a\n\u{feff}B\nend\n");
        let other = encode("other\n");
        let mut c = line();
        c.encoding = encoding;
        let bytes = if encoding == Encoding::Utf8 { 2 } else { 4 };
        let mut s = scheduler(&[&data, &other], bytes, 8, 1, 2, FramingConfig::Line(c));
        let mut sink = Sink::default();
        frames(&mut s, &mut sink, 3, Instant::now());
        let outputs: Vec<_> = sink
            .frames
            .iter()
            .filter(|f| f.key == ReaderKey(0, 0))
            .collect();
        assert_eq!(body(outputs[0]), b"a");
        assert_eq!(body(outputs[1]), "\u{feff}B".as_bytes());
        assert_eq!(outputs[0].frame.range().end, outputs[1].frame.range().start);
    }
}

/// Scenario: Malformed data occurs in a discarded truncate tail after an earlier complete frame.
/// Guarantees: The scheduler returns a typed failure, keeps earlier owned output, and never invents progress or a truncated frame.
#[test]
fn truncate_decode_failure_preserves_ordered_disposition() {
    let mut c = line();
    c.max_line_bytes = 4;
    c.max_record_bytes = 4;
    c.oversize = OversizeBehavior::Truncate;
    c.on_decode_error = OnDecodeError::Fail;
    let mut s = scheduler(&[b"ok\nlonglong\xff\n"], 4, 8, 1, 1, FramingConfig::Line(c));
    let mut sink = Sink {
        hold: true,
        ..Sink::default()
    };
    let now = Instant::now();
    let mut failed = false;
    for _ in 0..100 {
        let t = tick(&mut s, &mut sink, now);
        if matches!(t.reason, Reason::Framing(_)) {
            failed = true;
            break;
        }
    }
    assert!(failed);
    assert_eq!(sink.frames.len(), 1);
    assert_eq!(body(&sink.frames[0]), b"ok");
    assert!(sink.unresolved(ReaderKey(0, 0), 7));
    assert_eq!(s.slots, 1);
    assert_eq!(s.readers[0].as_ref().unwrap().evidence.applied_offset, 0);
}

/// Scenario: Discovery releases its conversion on another thread after reader registration.
/// Guarantees: The registered wake is delivered and the reader owns the next acquisition without polling.
#[test]
fn cross_thread_probe_release_preserves_reader_priority() {
    use std::sync::mpsc::sync_channel;
    let budget = Arc::new(ProbeBudget::default());
    let (ready_tx, ready_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    let count = Arc::new(WakeCount::default());
    std::thread::scope(|scope| {
        let discovery_budget = Arc::clone(&budget);
        let discovery = scope.spawn(move || {
            let held = discovery_budget.try_reserve().unwrap();
            ready_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            drop(held);
            assert!(discovery_budget.try_reserve().is_none());
        });
        ready_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let request = budget
            .request_reader(Waker::from(Arc::clone(&count)))
            .unwrap();
        assert!(request.try_reserve().is_none());
        release_tx.send(()).unwrap();
        discovery.join().unwrap();
        assert_eq!(count.0.load(Ordering::Relaxed), 1);
        let held = request.try_reserve().unwrap();
        drop(held);
        drop(request);
    });
    assert!(budget.try_reserve().is_some());
}

/// Scenario: A validated resident reader remains at EOF across a reprobe, then shrinks.
/// Guarantees: Reprobes avoid redundant fingerprint reads while metadata still detects same-handle shrink.
#[test]
fn resident_eof_reprobe_avoids_redundant_evidence_reads() {
    let mut s = scheduler(&[b"prefix\n"], 32, 64, 1, 1, FramingConfig::Line(line()));
    s.readers[0].as_mut().unwrap().evidence.fingerprint = b"prefix".to_vec();
    let mut sink = Sink::default();
    let now = Instant::now();
    frames(&mut s, &mut sink, 1, now);
    assert!(matches!(tick(&mut s, &mut sink, now).reason, Reason::Eof));
    let count = s.io.calls.borrow().len();
    let deadline = s.next_deadline(permission(), &sink).unwrap();
    assert!(matches!(
        tick(&mut s, &mut sink, deadline).reason,
        Reason::Eof
    ));
    assert!(s.io.calls.borrow()[count..].is_empty());
    s.io.files[0].bytes.truncate(2);
    let deadline = s.next_deadline(permission(), &sink).unwrap();
    assert!(matches!(
        tick(&mut s, &mut sink, deadline).reason,
        Reason::Transition(Transition::Shrunk)
    ));
    assert_eq!(sink.frames.len(), 1);
}

/// Scenario: A controlled reader starts at applied offset 100 and is evicted midway through its next record.
/// Guarantees: Reopen preserves provisional progress and rolling evidence without replaying excluded source bytes or changing applied progress.
#[test]
fn nonzero_start_and_short_reads_preserve_both_frontiers() {
    let mut source = vec![b'z'; 100];
    source.extend_from_slice(&[b'a'; 50]);
    source.push(b'\n');
    let mut s = scheduler(
        &[&source, b"other\n"],
        16,
        32,
        2,
        1,
        FramingConfig::Line(line()),
    );
    let reader = s.readers[0].as_mut().unwrap();
    reader.evidence.fingerprint = source[..8].to_vec();
    reader.evidence.applied_offset = 100;
    reader.evidence.applied_guard = CommittedFrontierGuard::compute(100, &source[36..100]).unwrap();
    reader.window = Window {
        end: 100,
        data: source[36..100].try_into().unwrap(),
    };
    reader.initial = false;
    reader.record_start = 100;
    let mut sink = Sink::default();
    frames(&mut s, &mut sink, 2, Instant::now());
    let output = sink
        .frames
        .iter()
        .find(|f| f.key == ReaderKey(0, 0))
        .unwrap();
    assert_eq!(body(output), [b'a'; 50]);
    assert_eq!(output.frame.range().start, 100);
    assert_eq!(output.frame.range().end, 151);
    assert_eq!(
        output.frontier.guard().unwrap(),
        CommittedFrontierGuard::compute(151, &source[87..151]).unwrap()
    );
    assert_eq!(s.readers[0].as_ref().unwrap().evidence.applied_offset, 100);
    assert_eq!(s.readers[0].as_ref().unwrap().epoch, 7);
    assert_eq!(s.io.peak, 1);
}

/// Scenario: Two backlogged readers share one descriptor with the minimum two-step budget.
/// Guarantees: A reader that spends its last step evicting retains the next open opportunity; both emit before EOF.
#[test]
fn minimum_budget_eviction_cannot_starve_competing_reader() {
    let hot = b"a\n".repeat(1000);
    let mut s = scheduler(&[&hot, &hot], 8, 2, 2, 1, FramingConfig::Line(line()));
    let mut sink = Sink::default();
    let now = Instant::now();
    frames(&mut s, &mut sink, 12, now);
    for key in [ReaderKey(0, 0), ReaderKey(1, 0)] {
        assert!(sink.frames.iter().take(12).any(|f| f.key == key));
        assert!(s.readers[key.0 as usize].as_ref().unwrap().window.end < hot.len() as u64);
    }
}

/// Scenario: A split frame leaves an owned overflow unit and no fresh input to consume.
/// Guarantees: One remaining processing step advances that replay only; uncharged replay would read or emit later work in the same turn.
#[test]
fn pending_empty_input_replay_spends_the_processing_budget() {
    let mut config = line();
    config.max_line_bytes = 4;
    config.max_record_bytes = 4;
    let mut s = scheduler(&[b"abcdX\n"], 5, 64, 1, 1, FramingConfig::Line(config));
    let mut sink = Sink {
        stop_at: Some(1),
        ..Sink::default()
    };
    let now = Instant::now();
    frames(&mut s, &mut sink, 1, now);
    let partial = s.readers[0].as_ref().unwrap().partial.as_ref().unwrap();
    assert!(partial.input.is_empty());
    assert!(!sink.frames[0].frame.complete_record());
    let reads = s.io.reads;
    sink.blocked = false;
    s.resume_sink();
    s.limits.steps = 2;
    let turn = tick(&mut s, &mut sink, now);
    assert_eq!(turn.bytes, 0);
    assert_eq!(turn.steps, 2);
    assert_eq!(s.io.reads, reads);
    assert_eq!(sink.frames.len(), 1);
    frames(&mut s, &mut sink, 2, now);
    assert_eq!(body(&sink.frames[1]), b"X");
}

/// Scenario: A probe waiter is notified with several other ready readers and a vacant resident slot.
/// Guarantees: Only that waiter consumes the handoff, while probe-deferred peers remain queued until completion.
#[test]
fn notified_probe_belongs_to_its_waiting_reader() {
    let mut s = scheduler(
        &[b"a\n", b"b\n", b"c\n"],
        8,
        32,
        3,
        1,
        FramingConfig::Line(line()),
    );
    let budget = Arc::clone(&s.probe_budget);
    let held = budget.try_reserve().unwrap();
    let mut sink = Sink::default();
    let now = Instant::now();
    assert!(matches!(tick(&mut s, &mut sink, now).reason, Reason::Probe));
    assert_eq!(s.slots, 0);
    assert!(matches!(tick(&mut s, &mut sink, now).reason, Reason::Probe));
    assert_eq!(s.slots, 0);
    assert_eq!(s.probe_deferred.len(), 1);
    drop(held);
    s.probe_available();
    let t = tick(&mut s, &mut sink, now);
    assert_eq!(t.key, Some(ReaderKey(0, 0)));
    assert_eq!(sink.frames[0].key, ReaderKey(0, 0));
    assert_eq!(s.probe_deferred.len(), 1);
    assert!(budget.try_reserve().is_some());
}

/// Scenario: One reader waits for a probe while a resident reader stops or rejects output.
/// Guarantees: The stopping turn releases the pending request immediately while preserving retained frame ownership and leases.
#[test]
fn sink_stop_and_terminal_fault_release_other_readers_probe_request() {
    for reject in [false, true] {
        let mut s = scheduler(
            &[b"a\nb\n", b"c\n"],
            2,
            32,
            2,
            2,
            FramingConfig::Line(line()),
        );
        let mut sink = Sink::default();
        let now = Instant::now();
        frames(&mut s, &mut sink, 1, now);
        let budget = Arc::clone(&s.probe_budget);
        let held = budget.try_reserve().unwrap();
        assert!(matches!(tick(&mut s, &mut sink, now).reason, Reason::Probe));
        drop(held);
        assert!(budget.try_reserve().is_none());
        // Do not deliver the wake yet: resident work reaches its sink first.
        sink.reject = reject;
        sink.stop_at = Some(2);
        for _ in 0..16 {
            let t = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
            if matches!(
                t.reason,
                Reason::Paused | Reason::Terminal(Fault::SinkRejected)
            ) {
                break;
            }
        }
        assert!(s.sink_stopped);
        assert!(s.probe_waiter.is_none());
        assert!(budget.try_reserve().is_some());
        if reject {
            assert_eq!(body(s.rejected.as_ref().unwrap()), b"b");
        }
    }
}

/// Scenario: Cancellation arrives after readers defer to another reader's probe request.
/// Guarantees: Clearing the request preserves all deferred readers for bounded reactivation.
#[test]
fn cancellation_reactivates_probe_deferred_readers() {
    let mut s = scheduler(&[b"", b"b\n"], 8, 2, 2, 1, FramingConfig::Line(line()));
    let budget = Arc::clone(&s.probe_budget);
    let held = budget.try_reserve().unwrap();
    let mut sink = Sink::default();
    let now = Instant::now();
    assert!(matches!(tick(&mut s, &mut sink, now).reason, Reason::Probe));
    assert!(matches!(tick(&mut s, &mut sink, now).reason, Reason::Probe));
    assert_eq!(s.probe_deferred.len(), 1);
    let t = s.turn(now, permission(), &mut sink, Waker::noop(), || true);
    assert!(matches!(t.reason, Reason::Cancelled));
    assert!(s.probe_waiter.is_none());
    drop(held);
    frames(&mut s, &mut sink, 1, now);
    assert_eq!(body(&sink.frames[0]), b"b");
    assert!(s.probe_deferred.is_empty());
}

/// Scenario: A nonresident file cannot evict a pinned resident that has released its empty EOF slot.
/// Guarantees: Descriptor waiting holds no empty reservation, allowing the pinned reader to read appended data.
#[test]
fn descriptor_wait_does_not_pin_empty_partial_capacity() {
    let mut s = scheduler(&[b"", b"b\n"], 8, 32, 1, 1, FramingConfig::Line(line()));
    let mut sink = Sink::default();
    let now = Instant::now();
    assert!(matches!(tick(&mut s, &mut sink, now).reason, Reason::Eof));
    s.pin(ReaderKey(0, 0)).unwrap();
    assert!(matches!(
        tick(&mut s, &mut sink, now).reason,
        Reason::Descriptors
    ));
    assert_eq!(s.slots, 0);
    s.probe_available();
    assert!(matches!(tick(&mut s, &mut sink, now).reason, Reason::Idle));
    assert_eq!(s.blocked.len(), 1);
    s.io.files[0].bytes.extend_from_slice(b"new\n");
    frames(&mut s, &mut sink, 1, now + Duration::from_millis(250));
    assert_eq!(body(&sink.frames[0]), b"new");
}

/// Scenario: A partial slot is reserved without any source remainder or fresh decoded bytes.
/// Guarantees: Payload capacity is lazy; admission itself does not allocate the maximum read buffer or history ceiling.
#[test]
fn partial_payload_is_lazy_until_used() {
    let config = FramingConfig::Line(line());
    let partial = config
        .create(0, true, &Window::empty(), cp::FramingResume::Clean)
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(partial.input.capacity(), 0);
    assert_eq!(partial.used(), size_of::<Partial>());
}

/// Scenario: `IdentityOwner` commits admission, the scheduler emits data, and authorized progress is applied.
/// Guarantees: ReaderSeed supplies the real ID/epoch/lease and ignored-header evidence; the scheduler neither writes progress nor releases ownership during Stop.
#[test]
fn committed_reader_seed_and_applied_evidence_integrate_with_scheduler() {
    use super::super::{
        config::{Config, StartAt},
        identity::{
            Admission, Candidate, CommittedAdmission, IdentityOwner, decision::Context,
            lease::LeaseRegistry,
        },
        source::{SourceFile, SymlinkPolicy},
    };
    use super::io::LinuxIo;
    use std::{
        fs::File,
        os::{fd::AsFd, unix::fs::PermissionsExt},
        time::SystemTime,
    };
    let source = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    std::fs::set_permissions(state.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = source.path().join("log");
    let bytes = b"header\nbody\nnext\n";
    std::fs::write(&path, bytes).unwrap();
    let parent = File::open(source.path()).unwrap();
    let open = || SourceFile::open_at(&parent, c"log", SymlinkPolicy::Reject, None, || false);
    let locator = open().unwrap().locator();
    let mut config = Config {
        include: vec![path.to_str().unwrap().into()],
        start_at: StartAt::Beginning,
        ..Config::default()
    };
    config.identity.ignored_header_bytes = 7;
    config.identity.fingerprint_bytes = 16;
    config.limits.max_tracked_files = 4;
    config.limits.max_open_files = 1;
    let (inputs, _) = config
        .compile("g", "p", "filelog", source.path())
        .unwrap()
        .into_parts();
    let root =
        cp::store::StateRoot::from_borrowed_fd(File::open(state.path()).unwrap().as_fd()).unwrap();
    let registry = Arc::new(LeaseRegistry::default());
    let other = registry.owner("other", 1).unwrap();
    let store = cp::store::CheckpointStore::open(
        &root,
        inputs.checkpoint_id(),
        inputs.store_config().unwrap(),
    )
    .unwrap();
    let mut owner = IdentityOwner::new(
        store,
        registry
            .owner(
                "owner",
                IdentityOwner::required_lease_capacity(&inputs).unwrap(),
            )
            .unwrap(),
        &inputs,
    )
    .unwrap();
    let budget = Arc::new(ProbeBudget::default());
    // An outstanding scheduler request deliberately takes precedence over a
    // new opportunistic identity preparation on the same read worker.
    let request = budget.request_reader(Waker::noop().clone()).unwrap();
    let candidate = || Candidate {
        path: &path,
        locator,
        size: bytes.len() as u64,
        fingerprint: &bytes[7..],
        context: Context::Unrelated,
    };
    assert!(matches!(
        owner
            .prepare(candidate(), &budget, SystemTime::now(), open, || false)
            .unwrap(),
        Admission::Deferred
    ));
    drop(request);
    let mut admission = owner
        .prepare(candidate(), &budget, SystemTime::now(), open, || false)
        .unwrap();
    for _ in 0..32 {
        let Admission::Scanning(mut scan) = admission else {
            break;
        };
        if owner
            .advance_association(&mut scan, || false)
            .unwrap()
            .complete
        {
            admission = owner
                .finish_prepare(scan, &budget, SystemTime::now(), open, || false)
                .unwrap();
        } else {
            admission = Admission::Scanning(scan);
        }
    }
    let plan = match admission {
        Admission::Ready(plan) => plan,
        other => panic!("{other:?}"),
    };
    let seed = match owner.commit(plan).unwrap() {
        CommittedAdmission::Reader(seed) => seed,
        other => panic!("{other:?}"),
    };
    let file_id = seed.file_id;
    let epoch = seed.epoch;
    let io = LinuxIo(|_: ReaderKey, cancel: &mut dyn FnMut() -> bool| {
        SourceFile::open_at(
            &parent,
            c"log",
            SymlinkPolicy::Reject,
            Some(locator),
            cancel,
        )
        .map_err(AccessFailure::from)
    });
    let mut scheduler = Scheduler::from_inputs(io, &inputs, 64, budget, Instant::now())
        .unwrap_or_else(|e| panic!("{e:?}"));
    let key = scheduler.admit(seed).unwrap();
    let mut sink = Sink {
        stop_at: Some(1),
        ..Sink::default()
    };
    for _ in 0..20 {
        let _ = scheduler.turn(
            Instant::now(),
            permission(),
            &mut sink,
            Waker::noop(),
            || false,
        );
        if !sink.frames.is_empty() {
            break;
        }
    }
    assert_eq!(body(&sink.frames[0]), b"header");
    assert_eq!(sink.frames[0].file_id, file_id);
    assert_eq!(sink.frames[0].epoch, epoch);
    assert!(other.acquire(locator).is_err());
    assert_eq!(
        owner
            .state()
            .unwrap()
            .get(&file_id)
            .unwrap()
            .committed_offset,
        0
    );
    let _ = owner
        .append_checkpoint(
            vec![cp::Operation::UpdateProgress(cp::UpdateProgress {
                file_id,
                expected_committed_offset: 0,
                expected_file_epoch: epoch,
                new_committed_offset: 7,
                new_committed_frontier_guard: sink.frames[0].frontier.guard().unwrap(),
                new_framing_resume: cp::FramingResume::Clean,
                new_last_seen_time_unix_nano: 1,
                finalize: false,
            })],
            cp::store::Durability::Sync,
        )
        .unwrap();
    let record = owner.state().unwrap().get(&file_id).unwrap();
    scheduler.observe_applied(key, record).unwrap();
    assert_eq!(
        scheduler.readers[0]
            .as_ref()
            .unwrap()
            .evidence
            .applied_offset,
        7
    );
    let mut stale = record.clone();
    stale.file_epoch += 1;
    assert_eq!(
        scheduler.observe_applied(key, &stale),
        Err(Fault::SourceContract)
    );
    drop(scheduler);
    assert!(other.acquire(locator).is_ok());
}

/// Scenario: An admitted ReaderSeed carries a recovered split continuation.
/// Guarantees: The scheduler preserves its original fragment index, file ID, epoch and starting frontier instead of beginning a new record.
#[test]
fn reader_seed_preserves_recovered_split_continuation() {
    use super::super::identity::{decision::Decision, lease::LeaseRegistry};
    let mut config = line();
    config.max_line_bytes = 4;
    config.max_record_bytes = 4;
    let mut s = scheduler(&[b"abcdef\n"], 8, 32, 1, 1, FramingConfig::Line(config));
    s.readers.clear();
    s.ready.clear();
    let registry = Arc::new(LeaseRegistry::default());
    let owner = registry.owner("recovery", 1).unwrap();
    let file_id = cp::FileId::from_bytes([42; 16]);
    let seed = ReaderSeed {
        decision: Decision::Resume(file_id),
        file_id,
        epoch: 9,
        offset: 4,
        resume: cp::FramingResume::Continuation {
            record_start_offset: 0,
            record_end_offset: 0,
            next_fragment_index: 1,
        },
        frontier: cp::CommittedFrontierWindow::new(4, b"abcd").unwrap(),
        fingerprint: b"abcd".to_vec(),
        lease: owner.acquire(s.io.files[0].locator).unwrap(),
    };
    let _ = s.admit(seed).unwrap();
    let mut sink = Sink::default();
    frames(&mut s, &mut sink, 1, Instant::now());
    let output = &sink.frames[0];
    assert_eq!(body(output), b"ef");
    assert_eq!(output.file_id, file_id);
    assert_eq!(output.epoch, 9);
    assert_eq!(output.frame.range().start, 4);
    let Frame::Line(frame) = &output.frame else {
        panic!("expected line");
    };
    let fragment = frame.fragment.unwrap();
    assert_eq!(fragment.index, 1);
    assert_eq!(fragment.record_start_offset, 0);
    assert!(fragment.is_last);
    assert_eq!(s.readers[0].as_ref().unwrap().evidence.applied_offset, 4);
}

/// Scenario: A recovered multiline continuation has a known end beyond the file's current size.
/// Guarantees: Reopen reports shrink before reading or emitting any part of that continuation.
#[test]
fn reader_seed_known_end_is_revalidated_before_continuation() {
    use super::super::identity::{decision::Decision, lease::LeaseRegistry};
    let config = FramingConfig::Multiline(
        MultilineConfig {
            line: line(),
            max_lines: 10,
            mode: GroupingMode::Start,
        },
        BoundaryPattern::compile("^H", PatternMode::Text).unwrap(),
    );
    let mut s = scheduler(&[b"abcdef"], 8, 32, 1, 1, config);
    s.readers.clear();
    s.ready.clear();
    let registry = Arc::new(LeaseRegistry::default());
    let owner = registry.owner("known-end", 1).unwrap();
    let file_id = cp::FileId::from_bytes([44; 16]);
    let seed = ReaderSeed {
        decision: Decision::Resume(file_id),
        file_id,
        epoch: 2,
        offset: 4,
        resume: cp::FramingResume::Continuation {
            record_start_offset: 0,
            record_end_offset: 10,
            next_fragment_index: 1,
        },
        frontier: cp::CommittedFrontierWindow::new(4, b"abcd").unwrap(),
        fingerprint: b"abcd".to_vec(),
        lease: owner.acquire(s.io.files[0].locator).unwrap(),
    };
    let _ = s.admit(seed).unwrap();
    let mut sink = Sink::default();
    let t = tick(&mut s, &mut sink, Instant::now());
    assert!(matches!(t.reason, Reason::Transition(Transition::Shrunk)));
    assert!(sink.frames.is_empty());
    assert_eq!(s.io.reads, 0);
}

/// Scenario: A committed seed cannot fit the scheduler's logical-reader capacity.
/// Guarantees: Refusal returns the actual seed and its lease, without source I/O or a terminal scheduler fault.
#[test]
fn admission_refusal_returns_seed_ownership() {
    use super::super::identity::{decision::Decision, lease::LeaseRegistry};
    let mut s = scheduler(&[b"a\n"], 8, 32, 1, 1, FramingConfig::Line(line()));
    let registry = Arc::new(LeaseRegistry::default());
    let owner = registry.owner("refused", 1).unwrap();
    let other = registry.owner("other", 1).unwrap();
    let locator = FileLocator {
        device: 2,
        inode: 2,
    };
    let file_id = cp::FileId::from_bytes([45; 16]);
    let seed = ReaderSeed {
        decision: Decision::Resume(file_id),
        file_id,
        epoch: 3,
        offset: 0,
        resume: cp::FramingResume::Clean,
        frontier: cp::CommittedFrontierWindow::empty(),
        fingerprint: Vec::new(),
        lease: owner.acquire(locator).unwrap(),
    };
    let rejected = s.admit(seed).unwrap_err();
    assert_eq!(rejected.reason, SeedRefusal::Capacity);
    assert_eq!(rejected.seed.file_id, file_id);
    assert!(other.acquire(locator).is_err());
    assert_eq!(s.io.reads, 0);
    assert!(s.terminal.is_none());
    drop(rejected);
    assert!(other.acquire(locator).is_ok());
}

/// Scenario: The read worker acquires and releases its own probe conversion.
/// Guarantees: Release does not generate a spurious wake for that same worker.
#[test]
fn reader_conversion_does_not_wake_itself() {
    let budget = Arc::new(ProbeBudget::default());
    let count = Arc::new(WakeCount::default());
    let request = budget
        .request_reader(Waker::from(Arc::clone(&count)))
        .unwrap();
    let held = request.try_reserve().unwrap();
    drop(held);
    drop(request);
    assert_eq!(count.0.load(Ordering::Relaxed), 0);
    assert!(budget.try_reserve().is_some());
}

/// Scenario: Both hot readers encounter probe contention on every reopen with one descriptor and two processing steps.
/// Guarantees: Dropping empty reservations does not repeatedly restart setup without reaching source reads; both readers emit.
#[test]
fn contended_minimum_budget_opens_reach_source_reads() {
    let hot = b"hot\n".repeat(1000);
    let mut s = scheduler(&[&hot, &hot], 8, 2, 2, 1, FramingConfig::Line(line()));
    let budget = Arc::clone(&s.probe_budget);
    let mut sink = Sink::default();
    let now = Instant::now();
    for _ in 0..1000 {
        // Discovery holds the allowance until the scheduler has returned at a
        // controlled operation boundary. A pending reader owns the next turn.
        let held = budget.try_reserve();
        let _ = tick(&mut s, &mut sink, now);
        drop(held);
        s.probe_available();
        if [ReaderKey(0, 0), ReaderKey(1, 0)]
            .iter()
            .all(|key| sink.frames.iter().any(|f| &f.key == key))
        {
            return;
        }
    }
    panic!("both readers must emit under sustained contention");
}

/// Scenario: An empty or unterminated reader completes a probe while several peers are deferred.
/// Guarantees: Every deferred reader progresses without batch notifications, even with two-step turns.
#[test]
fn completed_probe_reactivates_deferred_readers_without_batch_progress() {
    for first in [b"".as_slice(), b"unfinished".as_slice()] {
        for steps in [2, 32] {
            let mut s = scheduler(
                &[first, b"b\n", b"c\n", b"d\n"],
                16,
                steps,
                4,
                4,
                FramingConfig::Line(line()),
            );
            let budget = Arc::clone(&s.probe_budget);
            let held = budget.try_reserve().unwrap();
            let now = Instant::now();
            let mut sink = Sink::default();
            for _ in 0..4 {
                assert!(matches!(tick(&mut s, &mut sink, now).reason, Reason::Probe));
            }
            assert_eq!(s.probe_deferred.len(), 3);
            assert!(s.blocked.is_empty());
            drop(held);
            s.probe_available();
            assert_eq!(tick(&mut s, &mut sink, now).key, Some(ReaderKey(0, 0)));
            frames(&mut s, &mut sink, 3, now);
            assert_eq!(
                sink.frames.iter().map(|o| o.key).collect::<BTreeSet<_>>(),
                BTreeSet::from([ReaderKey(1, 0), ReaderKey(2, 0), ReaderKey(3, 0)])
            );
            assert!(s.probe_deferred.is_empty());
        }
    }
}

/// Scenario: Line and multiline configurations use exactly the reported partial-state minimum.
/// Guarantees: Every accepted boundary constructs a scheduler; one byte less is rejected by configuration.
#[test]
fn accepted_partial_state_minimum_constructs_scheduler() {
    use super::super::config::Config;
    for framing in [
        "",
        "framing: {multiline: {line_start_pattern: '^START'}}",
        "framing: {multiline: {line_end_pattern: 'END$'}}",
    ] {
        for encoding in ["utf-8", "utf-16le", "raw"] {
            let yaml = format!("include: ['/logs/*.log']\nencoding: {encoding}\n{framing}");
            let compile = |budget| {
                let mut config: Config = serde_yaml::from_str(&yaml).unwrap();
                if let Some(budget) = budget {
                    config.limits.max_partial_state_bytes = budget;
                }
                config.compile("g", "p", "filelog", std::path::Path::new("/"))
            };
            let floor = compile(None)
                .unwrap()
                .inputs()
                .resources()
                .partial_state_floor_bytes;
            let inputs = compile(Some(floor)).unwrap();
            assert_eq!(
                compile(Some(floor - 1)).unwrap_err().setting,
                "limits.max_partial_state_bytes"
            );
            let io = scheduler(&[b""], 8, 2, 1, 1, FramingConfig::Line(line())).io;
            let s = Scheduler::from_inputs(
                io,
                inputs.inputs(),
                2,
                Arc::new(ProbeBudget::default()),
                Instant::now(),
            )
            .unwrap();
            assert_eq!(s.slot_bytes as u64, floor);
            assert_eq!(s.limits.partial_bytes / s.slot_bytes, 1);
        }
    }
}

/// Scenario: Applied evidence changes after part or all of its old guard has been revalidated.
/// Guarantees: Validation restarts against the latest frontier, and repeated identical observations preserve progress.
#[test]
fn applied_evidence_changes_restart_inflight_validation() {
    for advance in [false, true] {
        for bytes_checked in [8, 64] {
            let source: Vec<u8> = (0..192).map(|n| b'A' + (n % 26) as u8).collect();
            let mut s = scheduler(&[&source], 8, 2, 1, 1, FramingConfig::Line(line()));
            let now = Instant::now();
            let mut sink = Sink::default();
            let reader = s.readers[0].as_mut().unwrap();
            reader.window.append(&source[..160]).unwrap();
            reader.record_start = 160;
            reader.initial = false;
            reader.evidence.applied_offset = 96;
            let correct_old = CommittedFrontierGuard::compute(96, &source[32..96]).unwrap();
            // Begin with valid applied evidence at the earlier frontier.
            reader.evidence.applied_guard = correct_old;
            let old = cp::SnapshotRecord {
                file_id: reader.file_id,
                file_epoch: reader.epoch,
                committed_offset: 96,
                committed_frontier_guard: correct_old,
                fingerprint: Vec::new(),
                ignored_header_bytes: 0,
                locator: cp::Locator::PosixDevIno { dev: 1, ino: 1 },
                framing_profile_version: 1,
                framing_profile_digest: [0; 32],
                framing_resume: cp::FramingResume::Clean,
                lifecycle_state: cp::LifecycleState::Active,
                quarantine_evidence: None,
                last_seen_time_unix_nano: 0,
                advisory_path: cp::AdvisoryPath::unavailable(),
            };
            for _ in 0..32 {
                let turn = tick(&mut s, &mut sink, now);
                assert!(!matches!(turn.reason, Reason::Transition(_)), "{turn:?}");
                if s.io.calls.borrow().last() == Some(&(0, 32 + bytes_checked - 8, 8)) {
                    break;
                }
            }
            assert_eq!(
                s.io.calls.borrow().last(),
                Some(&(0, 32 + bytes_checked - 8, 8))
            );
            let mut updated = old;
            if advance {
                updated.committed_offset = 128;
                updated.committed_frontier_guard =
                    CommittedFrontierGuard::compute(128, &source[64..128]).unwrap();
            } else {
                // A changed guard at the same offset must also be checked, even
                // if the old guard phase had already finished.
                updated.committed_frontier_guard =
                    CommittedFrontierGuard::compute(96, &[b'X'; 64]).unwrap();
            }
            s.observe_applied(ReaderKey(0, 0), &updated).unwrap();
            let mut outcome = None;
            for _ in 0..64 {
                // Duplicate notifications must not restart the cursor forever.
                s.observe_applied(ReaderKey(0, 0), &updated).unwrap();
                let turn = tick(&mut s, &mut sink, now);
                if matches!(turn.reason, Reason::Transition(_))
                    || s.readers[0].as_ref().unwrap().validation.is_none()
                {
                    outcome = Some(turn.reason);
                    break;
                }
            }
            if advance {
                assert!(outcome.is_some_and(|r| !matches!(r, Reason::Transition(_))));
                assert!(s.io.calls.borrow().contains(&(0, 64, 8)));
            } else {
                assert!(matches!(
                    outcome,
                    Some(Reason::Transition(Transition::Changed))
                ));
            }
        }
    }
}

/// Scenario: Reopen validation halts a reader holding an unused grant or an empty partial.
/// Guarantees: A one-slot budget serves the next reader while the halted reader keeps its lease and identity.
#[test]
fn halted_reader_releases_empty_slot_for_waiter() {
    for allocated in [false, true] {
        let mut s = scheduler(&[b"", b"next\n"], 8, 32, 1, 1, FramingConfig::Line(line()));
        let mut sink = Sink::default();
        let now = Instant::now();
        let reader = s.readers[0].as_mut().unwrap();
        let locator = reader.lease.locator();
        let file_id = reader.file_id;
        if allocated {
            reader.partial = Some(
                s.framing
                    .create(0, true, &reader.window, reader.resume)
                    .unwrap(),
            );
            s.slots = 1;
        }
        s.io.files[0].locator.inode += 10;
        // Put B in the actual capacity queue before A's validation failure.
        if allocated {
            s.ready.swap(0, 1);
            assert!(matches!(
                tick(&mut s, &mut sink, now).reason,
                Reason::Capacity
            ));
        }
        let turn = tick(&mut s, &mut sink, now);
        assert!(matches!(
            turn.reason,
            Reason::Transition(Transition::Replaced)
        ));
        let reader = s.readers[0].as_ref().unwrap();
        assert!(reader.read_state == ReadState::Halted);
        assert!(reader.partial.is_none());
        assert!(!s.grants.contains(&0));
        assert_eq!(reader.lease.locator(), locator);
        assert_eq!(reader.file_id, file_id);
        assert_eq!(reader.epoch, 7);
        frames(&mut s, &mut sink, 1, now);
        assert_eq!(sink.frames[0].key, ReaderKey(1, 0));
        assert_eq!(body(&sink.frames[0]), b"next");
    }
}

/// Scenario: An empty resident EOF reader wakes while another reader owns the only partial slot.
/// Guarantees: Reprobe uses one metadata operation, no read or partial construction, no capacity wait, and leaves eviction age unchanged.
#[test]
fn idle_eof_bypasses_partial_capacity_and_preserves_eviction_age() {
    let mut s = scheduler(
        &[b"done\n", b"unfinished", b"next\n"],
        32,
        64,
        1,
        2,
        FramingConfig::Line(line()),
    );
    let mut sink = Sink::default();
    let now = Instant::now();
    park_at_eof(&mut s, &mut sink, 2, now);
    assert_eq!(s.waiting.len(), 1);
    let stamp = s.readers[0].as_ref().unwrap().last_service;
    let reads = s.io.reads;
    let metadata = s.io.metadata_calls;
    let creations = s.partial_creations;
    let deadline = s.next_deadline(permission(), &sink).unwrap();
    let turn = tick(&mut s, &mut sink, deadline);
    assert_eq!(turn.key, Some(ReaderKey(0, 0)));
    assert!(matches!(turn.reason, Reason::Eof));
    assert_eq!(s.io.reads, reads);
    assert_eq!(s.io.metadata_calls, metadata + 1);
    assert_eq!(s.partial_creations, creations);
    assert_eq!(s.slots, 1);
    assert_eq!(s.waiting.iter().copied().collect::<Vec<_>>(), [2]);
    assert_eq!(s.readers[0].as_ref().unwrap().last_service, stamp);
    assert_eq!(s.resident.first().unwrap().1, 0);
    // Finish the slot holder so the queued third reader can open a descriptor.
    s.io.files[1].bytes.extend_from_slice(b"\n");
    let next = deadline + s.limits.eof_interval;
    frames(&mut s, &mut sink, 3, next);
    assert!(s.readers[0].as_ref().unwrap().handle.is_none());
    assert!(s.readers[1].as_ref().unwrap().handle.is_some());
    assert!(s.readers[2].as_ref().unwrap().handle.is_some());
}

/// Scenario: A resident EOF deadline expires while sink preflight refuses work or cancellation is requested.
/// Guarantees: Neither pause nor cancellation performs metadata or reads; later growth resumes normal framing.
#[test]
fn idle_eof_respects_preflight_and_cancellation_then_reads_growth() {
    let mut s = scheduler(&[b"done\n"], 32, 64, 1, 1, FramingConfig::Line(line()));
    let mut sink = Sink::default();
    park_at_eof(&mut s, &mut sink, 1, Instant::now());
    let deadline = s.next_deadline(permission(), &sink).unwrap();
    let calls = (s.io.reads, s.io.metadata_calls, s.partial_creations);
    sink.blocked = true;
    assert!(matches!(
        tick(&mut s, &mut sink, deadline).reason,
        Reason::Paused
    ));
    assert_eq!(
        (s.io.reads, s.io.metadata_calls, s.partial_creations),
        calls
    );
    sink.blocked = false;
    s.resume_sink();
    assert!(matches!(
        s.turn(deadline, permission(), &mut sink, Waker::noop(), || true)
            .reason,
        Reason::Cancelled
    ));
    assert_eq!(
        (s.io.reads, s.io.metadata_calls, s.partial_creations),
        calls
    );
    s.io.files[0].bytes.extend_from_slice(b"new\n");
    frames(&mut s, &mut sink, 2, deadline);
    assert_eq!(body(&sink.frames[1]), b"new");
    assert_eq!(sink.frames[1].frame.range().start, 5);
    assert!(s.io.reads > calls.0);
}

/// Scenario: A resident EOF reader sees shrink or replacement without acquiring partial capacity.
/// Guarantees: The fast path reports the transition before source reads or new partial construction.
#[test]
fn idle_eof_reports_source_changes_without_allocating_partial() {
    for change in [Transition::Shrunk, Transition::Replaced] {
        let mut s = scheduler(&[b"done\n"], 32, 64, 1, 1, FramingConfig::Line(line()));
        let mut sink = Sink::default();
        park_at_eof(&mut s, &mut sink, 1, Instant::now());
        let deadline = s.next_deadline(permission(), &sink).unwrap();
        let calls = (s.io.reads, s.partial_creations);
        if change == Transition::Shrunk {
            s.io.files[0].bytes.clear();
        } else {
            s.io.files[0].locator.inode += 1;
        }
        assert!(
            matches!(tick(&mut s, &mut sink, deadline).reason, Reason::Transition(actual) if actual == change)
        );
        assert_eq!((s.io.reads, s.partial_creations), calls);
        assert_eq!(s.slots, 0);
    }
}

/// Scenario: An EOF reader loses its resident handle before the next deadline.
/// Guarantees: It reopens and checks continuity evidence instead of using the resident metadata-only path.
#[test]
fn idle_eof_evicted_reader_still_revalidates() {
    let mut s = scheduler(
        &[b"done\n", b"other\n"],
        32,
        64,
        2,
        1,
        FramingConfig::Line(line()),
    );
    let mut sink = Sink::default();
    let now = Instant::now();
    park_at_eof(&mut s, &mut sink, 2, now);
    assert!(s.readers[0].as_ref().unwrap().handle.is_none());
    let reads = s.io.reads;
    s.io.files[0].bytes[0] = b'X';
    let deadline = s.next_deadline(permission(), &sink).unwrap();
    assert!(matches!(
        tick(&mut s, &mut sink, deadline).reason,
        Reason::Transition(Transition::Changed)
    ));
    assert!(s.io.reads > reads);
}

/// Scenario: Discovery contends on every fresh open while busy readers exhaust partial slots.
/// Guarantees: Registered probe handoffs survive capacity contention, no empty slot is retained during probe waits, and every reader emits.
#[test]
fn probe_handoff_survives_partial_capacity_contention() {
    for steps in [2, 32] {
        for slots in [1, 2] {
            for descriptors in [slots + 1, slots] {
                let hot = b"hot\n".repeat(10_000);
                let files = vec![hot.as_slice(); slots + 1];
                let mut s = scheduler(
                    &files,
                    8,
                    steps,
                    slots,
                    descriptors,
                    FramingConfig::Line(line()),
                );
                let budget = Arc::clone(&s.probe_budget);
                let mut sink = Sink::default();
                let now = Instant::now();
                let mut emitted = BTreeSet::new();
                let mut opened_without_slot = false;
                for _ in 0..10_000 {
                    // A registered request prevents this new discovery attempt
                    // from stealing its handoff. Every fresh open otherwise meets
                    // contention; releases and notifications are explicit.
                    let mut was_open = [false; 3];
                    for (id, reader) in s.readers.iter().enumerate() {
                        was_open[id] = reader.as_ref().unwrap().handle.is_some();
                    }
                    let frame_count = sink.frames.len();
                    let held = budget.try_reserve();
                    let turn = tick(&mut s, &mut sink, now);
                    if let Some((id, _)) = &s.probe_waiter {
                        let reader = s.readers[*id].as_ref().unwrap();
                        if reader.partial.is_none() {
                            assert!(!s.grants.contains(id));
                        }
                    }
                    if let Some(key) = turn.key {
                        let reader = s.readers[key.0 as usize].as_ref().unwrap();
                        if matches!(turn.reason, Reason::Capacity)
                            && reader.handle.is_some()
                            && !was_open[key.0 as usize]
                        {
                            assert!(reader.partial.is_none());
                            assert!(reader.validation.is_some());
                            assert!(s.probe_waiter.is_none());
                            assert_eq!(turn.bytes, 0);
                            opened_without_slot = true;
                        }
                    }
                    drop(held);
                    s.probe_available();
                    emitted.extend(sink.frames[frame_count..].iter().map(|output| output.key));
                    if emitted.len() == files.len() {
                        break;
                    }
                }
                assert_eq!(
                    emitted.len(),
                    files.len(),
                    "steps={steps}, slots={slots}, descriptors={descriptors}"
                );
                if descriptors > slots {
                    assert!(opened_without_slot);
                }
            }
        }
    }
}

/// Scenario: A reader finishes a contended open without a slot and its source shrinks during capacity waiting.
/// Guarantees: No validation or content read precedes the slot grant, and fresh validation rejects the changed source before emitting.
#[test]
fn pending_probe_open_revalidates_after_capacity_wait() {
    let hot = b"hot\n".repeat(1000);
    let mut s = scheduler(&[&hot, &hot], 8, 32, 1, 2, FramingConfig::Line(line()));
    s.readers[1].as_mut().unwrap().evidence.fingerprint = b"hot".to_vec();
    let budget = Arc::clone(&s.probe_budget);
    let mut sink = Sink::default();
    let now = Instant::now();
    let mut waiting_open = false;
    for _ in 0..1000 {
        let held = budget.try_reserve();
        let turn = tick(&mut s, &mut sink, now);
        drop(held);
        s.probe_available();
        if turn.key == Some(ReaderKey(1, 0))
            && matches!(turn.reason, Reason::Capacity)
            && s.readers[1].as_ref().unwrap().handle.is_some()
        {
            waiting_open = true;
            break;
        }
    }
    assert!(waiting_open);
    assert!(s.io.calls.borrow().iter().all(|(id, _, _)| *id != 1));
    assert!(s.probe_waiter.is_none());
    assert!(budget.try_reserve().is_some());
    s.io.files[1].bytes.clear();
    let mut changed = false;
    for _ in 0..1000 {
        let turn = tick(&mut s, &mut sink, now);
        if turn.key == Some(ReaderKey(1, 0))
            && matches!(turn.reason, Reason::Transition(Transition::Shrunk))
        {
            changed = true;
            break;
        }
    }
    assert!(changed);
    assert!(
        sink.frames
            .iter()
            .all(|output| output.key != ReaderKey(1, 0))
    );
    assert!(s.io.calls.borrow().iter().all(|(id, _, _)| *id != 1));
}

/// Scenario: A resident EOF reader grows and waits for memory while another reader owns a pending probe handoff.
/// Guarantees: A peer's capacity wait cannot cancel that handoff; permit release still lets the nonresident reader open and eventually emit.
#[test]
fn peer_capacity_wait_preserves_pending_probe_handoff() {
    let hot = b"hot\n".repeat(1000);
    let mut s = scheduler(&[b"", &hot, &hot], 8, 64, 1, 3, FramingConfig::Line(line()));
    let mut sink = Sink::default();
    let now = Instant::now();
    assert!(matches!(tick(&mut s, &mut sink, now).reason, Reason::Eof));
    frames(&mut s, &mut sink, 1, now);
    let budget = Arc::clone(&s.probe_budget);
    let held = budget.try_reserve().unwrap();
    for _ in 0..100 {
        let _ = tick(&mut s, &mut sink, now);
        if s.probe_waiter.as_ref().is_some_and(|p| p.0 == 2) {
            break;
        }
    }
    assert_eq!(s.probe_waiter.as_ref().map(|p| p.0), Some(2));
    s.io.files[0].bytes.extend_from_slice(b"new\n");
    let deadline = s.next_deadline(permission(), &sink).unwrap();
    let mut peer_waited = false;
    for _ in 0..100 {
        let turn = tick(&mut s, &mut sink, deadline);
        if turn.key == Some(ReaderKey(0, 0)) && matches!(turn.reason, Reason::Capacity) {
            peer_waited = true;
            break;
        }
    }
    assert!(peer_waited);
    assert_eq!(s.probe_waiter.as_ref().map(|p| p.0), Some(2));
    drop(held);
    s.probe_available();
    let turn = tick(&mut s, &mut sink, deadline);
    assert_eq!(turn.key, Some(ReaderKey(2, 0)));
    assert!(s.readers[2].as_ref().unwrap().handle.is_some());
    assert!(s.probe_waiter.is_none());
    assert!(budget.try_reserve().is_some());
    for _ in 0..100 {
        if sink
            .frames
            .iter()
            .any(|output| output.key == ReaderKey(2, 0))
        {
            break;
        }
        let _ = tick(&mut s, &mut sink, deadline);
    }
    assert!(
        sink.frames
            .iter()
            .any(|output| output.key == ReaderKey(2, 0))
    );
}

fn batcher(
    s: &Scheduler<FakeIo>,
    clock: Rc<Cell<Instant>>,
    max_bytes: u64,
    metadata: super::super::config::FileMetadata,
) -> batch::Batcher<impl Fn() -> Instant + use<>> {
    use super::super::{config::Config, framer::OversizeBehavior};
    let mut config = Config {
        include: vec!["/logs/*.log".into()],
        include_file_metadata: metadata,
        ..Config::default()
    };
    config.framing.max_line_bytes = 128;
    config.framing.max_record_bytes = 128;
    config.framing.max_log_size_behavior = OversizeBehavior::Truncate;
    config.batch.max_bytes = max_bytes;
    batcher_with_config(s, clock, config)
}

fn batcher_with_config(
    s: &Scheduler<FakeIo>,
    clock: Rc<Cell<Instant>>,
    config: super::super::config::Config,
) -> batch::Batcher<impl Fn() -> Instant + use<>> {
    let inputs = config
        .compile("g", "p", "filelog", std::path::Path::new("/"))
        .unwrap()
        .into_parts()
        .0;
    let mut sink = batch::Batcher::new(&inputs, move || clock.get(), || 123);
    for r in s.readers.iter().flatten() {
        sink.register(
            r.key,
            r.file_id,
            r.epoch,
            r.evidence.applied_offset,
            r.resume,
            &cp::AdvisoryPath::from_unix_bytes(b"/logs/old").unwrap(),
        )
        .unwrap();
    }
    sink
}

/// Scenario: A reader is idle or independently paused while a nonempty OTAP batch approaches expiry.
/// Guarantees: The worker sees the batch deadline and polling seals it at expiry without reading the source.
#[test]
fn concrete_batch_deadline_flushes_without_ready_reader_work() {
    let mut s = scheduler(&[b"a\n"], 8, 64, 1, 1, FramingConfig::Line(line()));
    let now = Instant::now();
    let clock = Rc::new(Cell::new(now));
    let mut sink = batcher(
        &s,
        Rc::clone(&clock),
        1024,
        super::super::config::FileMetadata::None,
    );
    let first = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert!(!matches!(first.reason, Reason::Terminal(_)));
    let at = sink.builder.next_deadline().unwrap();
    let paused = Permission {
        read: false,
        ..permission()
    };
    assert_eq!(s.next_deadline(paused, &sink), Some(at));
    let reads = s.io.reads;
    clock.set(at);
    let turn = s.turn(at, paused, &mut sink, Waker::noop(), || false);
    assert!(matches!(turn.reason, Reason::Paused));
    assert_eq!(s.io.reads, reads);
    assert_eq!(sink.builder.retained().unwrap().record_count, 1);
    assert!(sink.failure().is_none());
}

/// Scenario: Batch expiry occurs with reading enabled and an already-expired EOF timer.
/// Guarantees: Ack waits hide reader deadlines and perform no I/O until applied release and explicit resume.
#[test]
fn concrete_deadline_stop_hides_expired_reader_timers() {
    let mut s = scheduler(&[b"a\n"], 8, 64, 1, 1, FramingConfig::Line(line()));
    let now = Instant::now();
    let clock = Rc::new(Cell::new(now));
    let mut sink = batcher(
        &s,
        Rc::clone(&clock),
        1024,
        super::super::config::FileMetadata::None,
    );
    let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    let batch_deadline = sink.builder.next_deadline().unwrap();
    let eof = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert!(matches!(eof.reason, Reason::Eof), "{eof:?}");
    let reader_deadline = s.deadlines.first().unwrap().0;
    assert!(reader_deadline < batch_deadline);
    clock.set(batch_deadline);
    let reads = s.io.reads;
    for _ in 0..4 {
        let turn = s.turn(
            batch_deadline,
            permission(),
            &mut sink,
            Waker::noop(),
            || false,
        );
        assert!(matches!(turn.reason, Reason::Paused));
        assert_eq!(s.next_deadline(permission(), &sink), None);
    }
    assert_eq!(s.io.reads, reads);
    let applied = sink.builder.retained().unwrap().progress.clone();
    sink.builder.release_applied(&applied, clock.get()).unwrap();
    assert_eq!(s.next_deadline(permission(), &sink), None);
    s.resume_sink();
    assert_eq!(s.next_deadline(permission(), &sink), Some(reader_deadline));
}

/// Scenario: Reading the first record advances a controlled clock beyond the turn's captured time.
/// Guarantees: The flush period starts when the record is ready, and polling ignores a stale turn timestamp.
#[test]
fn concrete_batch_clock_is_sampled_after_source_work() {
    let mut s = scheduler(&[b"a\n"], 8, 64, 1, 1, FramingConfig::Line(line()));
    let now = Instant::now();
    let clock = Rc::new(Cell::new(now));
    let mut sink = batcher(
        &s,
        Rc::clone(&clock),
        1024,
        super::super::config::FileMetadata::None,
    );
    s.io.advance_on_read = Some((Rc::clone(&clock), Duration::from_secs(5)));
    let turn = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert!(!matches!(turn.reason, Reason::Terminal(_)));
    let deadline = clock.get() + Duration::from_secs(1);
    assert_eq!(sink.builder.next_deadline(), Some(deadline));
    clock.set(deadline);
    assert_eq!(sink.poll(now), Flow::Stop);
    assert_eq!(sink.builder.retained().unwrap().record_count, 1);
}

/// Scenario: A second reader's source operation crosses an open batch's flush deadline.
/// Guarantees: The next preflight uses fresh time and seals before framing or admitting the second record.
#[test]
fn concrete_preflight_detects_expiry_during_source_work() {
    let mut s = scheduler(&[b"a\n", b"b\n"], 8, 64, 2, 2, FramingConfig::Line(line()));
    let now = Instant::now();
    let clock = Rc::new(Cell::new(now));
    let mut sink = batcher(
        &s,
        Rc::clone(&clock),
        1024,
        super::super::config::FileMetadata::None,
    );
    let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert!(sink.builder.next_deadline().is_some());
    s.io.advance_on_read = Some((Rc::clone(&clock), Duration::from_secs(5)));
    let turn = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert!(matches!(turn.reason, Reason::Paused));
    let batch = sink.builder.retained().unwrap();
    assert_eq!(batch.record_count, 1);
    assert_eq!(
        batch.progress[0].file_id,
        s.readers[0].as_ref().unwrap().file_id
    );
    assert_eq!(sink.builder.abort().records, 1);
}

/// Scenario: a cold reader's source read expires a busy peer's open batch before it can frame any output.
/// Guarantees: even with bytes read, the unserved reader retains the next turn after batch application.
#[test]
fn preflight_pause_before_output_preserves_reader_priority() {
    let hot = b"hot\n".repeat(128);
    let mut s = scheduler(&[&hot, b"new\n"], 4, 64, 2, 2, FramingConfig::Line(line()));
    let now = Instant::now();
    let clock = Rc::new(Cell::new(now));
    let mut sink = batcher(
        &s,
        Rc::clone(&clock),
        1024,
        super::super::config::FileMetadata::None,
    );
    let first = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert_eq!(first.key, Some(ReaderKey(0, 0)));
    assert!(sink.unresolved(ReaderKey(0, 0), 7));
    s.io.advance_on_read = Some((Rc::clone(&clock), Duration::from_secs(5)));
    let paused = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert!(matches!(paused.reason, Reason::Paused));
    assert_eq!(paused.key, Some(ReaderKey(1, 0)));
    assert_eq!(paused.bytes, 4);
    assert!(!sink.unresolved(ReaderKey(1, 0), 7));
    let applied = sink.builder.retained().unwrap().progress.clone();
    sink.builder.release_applied(&applied, clock.get()).unwrap();
    s.resume_sink();
    let resumed = s.turn(clock.get(), permission(), &mut sink, Waker::noop(), || {
        false
    });
    assert_eq!(resumed.key, Some(ReaderKey(1, 0)));
    assert!(sink.unresolved(ReaderKey(1, 0), 7));
    assert!(s.readers[0].as_ref().unwrap().window.end < hot.len() as u64);
}

/// Scenario: Only an empty clean record, not a continuation's mandatory attributes, fits after a fragment.
/// Guarantees: Preflight seals before further source work and does not create an avoidable carry-over.
#[test]
fn concrete_continuation_minimum_seals_before_source_work() {
    use super::super::{batch::RECORD_OVERHEAD, config::Config};
    let mut s = scheduler(&[&[b'x'; 256]], 8, 64, 1, 1, FramingConfig::Line(line()));
    let now = Instant::now();
    let minimum = RECORD_OVERHEAD + super::super::batch::fragment_attribute_size();
    let mut config = Config {
        include: vec!["/logs/*.log".into()],
        ..Config::default()
    };
    config.framing.max_line_bytes = 128;
    config.framing.max_record_bytes = 128;
    config.batch.max_bytes = minimum * 2 + 128 - 1;
    let mut sink = batcher_with_config(&s, Rc::new(Cell::new(now)), config);
    let mut collector = Sink {
        stop_at: Some(1),
        ..Sink::default()
    };
    for _ in 0..32 {
        let _ = tick(&mut s, &mut collector, now);
        if !collector.frames.is_empty() {
            break;
        }
    }
    assert_eq!(collector.frames.len(), 1);
    assert_eq!(
        sink.offer(collector.frames.remove(0))
            .unwrap_or_else(|_| panic!("valid fragment")),
        Flow::Continue
    );
    let reads = s.io.reads;
    s.resume_sink();
    let turn = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert!(matches!(turn.reason, Reason::Paused));
    assert_eq!(s.io.reads, reads);
    assert_eq!(sink.builder.retained().unwrap().record_count, 1);
    assert_eq!(sink.builder.abort().records, 1);
}

/// Scenario: A variable-size output becomes carry-over, then its mutable source disappears during delivery.
/// Guarantees: No reads happen while retained, release promotes the exact owned carry-over, and checkpoint application cannot rewind the reader's provisional frontier.
#[test]
fn concrete_carry_over_survives_source_change_and_delivery_wait() {
    let mut source = b"0123456789\n".to_vec();
    source.extend_from_slice(&[b'x'; 128]);
    source.extend_from_slice(b"\ntail\n");
    let mut s = scheduler(&[&source], 32, 64, 1, 1, FramingConfig::Line(line()));
    let now = Instant::now();
    let mut sink = batcher(
        &s,
        Rc::new(Cell::new(now)),
        300,
        super::super::config::FileMetadata::None,
    );
    for _ in 0..100 {
        let t = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
        assert!(!matches!(t.reason, Reason::Terminal(_)));
        if sink.builder.retained().is_some() {
            break;
        }
    }
    assert_eq!(sink.builder.retained().unwrap().record_count, 1);
    let applied = sink.builder.retained().unwrap().progress.clone();
    assert_eq!(applied[0].new_committed_offset, 11);
    assert_eq!(
        applied[0].new_committed_frontier_guard,
        CommittedFrontierGuard::compute(11, &source[..11]).unwrap()
    );
    let reads = s.io.reads;
    let provisional = s.readers[0].as_ref().unwrap().window.end;
    s.io.files[0].bytes.clear();
    for _ in 0..4 {
        assert!(matches!(
            s.turn(now, permission(), &mut sink, Waker::noop(), || false)
                .reason,
            Reason::Paused
        ));
    }
    assert_eq!(s.io.reads, reads);
    sink.builder.release_applied(&applied, now).unwrap();
    assert!(sink.unresolved(ReaderKey(0, 0), 7));
    sink.builder.seal().unwrap();
    let records = sink.builder.retained().unwrap();
    assert_eq!(records.progress[0].expected_committed_offset, 11);
    assert_eq!(records.progress[0].new_committed_offset, 140);
    assert_eq!(
        records.progress[0].new_committed_frontier_guard,
        CommittedFrontierGuard::compute(140, &source[76..140]).unwrap()
    );
    assert_eq!(
        records.provenance[0].body_range,
        super::super::decoder::SourceRange {
            start: 11,
            end: 139
        }
    );
    assert_eq!(s.readers[0].as_ref().unwrap().window.end, provisional);
    assert_eq!(s.io.reads, reads);
    assert!(sink.failure().is_none());
}

/// Scenario: Every resident descriptor owns progress in a nonempty open batch.
/// Guarantees: Descriptor pressure seals that batch rather than parking forever, and the waiting reader proceeds only after matching application and explicit resume.
#[test]
fn concrete_batch_flush_breaks_unresolved_descriptor_pressure() {
    let mut s = scheduler(&[b"a\n", b"b\n"], 8, 64, 2, 1, FramingConfig::Line(line()));
    let now = Instant::now();
    let mut sink = batcher(
        &s,
        Rc::new(Cell::new(now)),
        1024,
        super::super::config::FileMetadata::None,
    );
    let _ = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert!(sink.builder.retained().is_none());
    let t = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert!(matches!(t.reason, Reason::Paused));
    let applied = sink.builder.retained().unwrap().progress.clone();
    assert!(sink.unresolved(ReaderKey(0, 0), 7));
    sink.builder.release_applied(&applied, now).unwrap();
    assert!(!sink.unresolved(ReaderKey(0, 0), 7));
    s.resume_sink();
    for _ in 0..100 {
        let t = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
        assert!(!matches!(t.reason, Reason::Terminal(_)));
        if sink.unresolved(ReaderKey(1, 0), 7) {
            break;
        }
    }
    assert!(sink.unresolved(ReaderKey(1, 0), 7));
    assert!(sink.failure().is_none());
}

/// Scenario: File-name evidence changes after a record is accepted as carry-over.
/// Guarantees: Promotion preserves the old metadata and observation time instead of reprojecting from mutable reader context.
#[test]
fn concrete_carry_over_freezes_projected_metadata() {
    use otel_arrow_dfe_pdata::{
        otlp::{ProtoBuffer, ProtoBytesEncoder, logs::LogsProtoBytesEncoder},
        proto::opentelemetry::{
            collector::logs::v1::ExportLogsServiceRequest, common::v1::any_value::Value,
        },
    };
    use prost::Message;
    let source = [vec![b'x'; 128], vec![b'\n']].concat().repeat(40);
    let mut s = scheduler(&[&source], 32, 64, 1, 1, FramingConfig::Line(line()));
    let now = Instant::now();
    let mut sink = batcher(
        &s,
        Rc::new(Cell::new(now)),
        6500,
        super::super::config::FileMetadata::Name,
    );
    for _ in 0..2000 {
        let t = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
        assert!(!matches!(t.reason, Reason::Terminal(_)));
        if sink.builder.retained().is_some() {
            break;
        }
    }
    let applied = sink.builder.retained().unwrap().progress.clone();
    sink.update_metadata(
        ReaderKey(0, 0),
        &cp::AdvisoryPath::from_unix_bytes(b"/logs/new").unwrap(),
    )
    .unwrap();
    sink.builder.release_applied(&applied, now).unwrap();
    sink.builder.seal().unwrap();
    let batch = sink.builder.retained().unwrap();
    assert_eq!(batch.record_count, 1);
    let mut records = batch.records.clone();
    let mut bytes = ProtoBuffer::default();
    LogsProtoBytesEncoder::new()
        .encode(&mut records, &mut bytes)
        .unwrap();
    let request = ExportLogsServiceRequest::decode(bytes.as_ref()).unwrap();
    let log = &request.resource_logs[0].scope_logs[0].log_records[0];
    assert_eq!(log.observed_time_unix_nano, 123);
    assert_eq!(log.attributes[0].key, "log.file.name");
    assert_eq!(
        log.attributes[0].value.as_ref().unwrap().value,
        Some(Value::StringValue("old".into()))
    );
}

mod disappearance;
mod lifecycle;

/// Scenario: A ready reader has many buffered short ASCII lines and its peer has one marker.
/// Guarantees: A small step budget yields the backlog after the first turn and delivers the marker on the second.
#[test]
fn short_ascii_backlog_yields_to_marker_on_second_turn() {
    let mut hot = vec![b'\n'];
    hot.extend(b"backlog\n".repeat(100));
    let mut s = scheduler(&[&hot, b"!\n"], 512, 12, 2, 2, FramingConfig::Line(line()));
    let mut sink = Sink::default();
    let now = Instant::now();
    let hot_turn = tick(&mut s, &mut sink, now);
    assert_eq!(hot_turn.steps, 12);
    assert_eq!(hot_turn.key, Some(ReaderKey(0, 0)));
    assert!(sink.frames.len() >= 2);
    assert_eq!(body(sink.frames.last().unwrap()), b"backlog");
    let before = sink.frames.len();
    let marker_turn = tick(&mut s, &mut sink, now);
    assert_eq!(marker_turn.key, Some(ReaderKey(1, 0)));
    assert_eq!(sink.frames.len(), before + 1);
    assert_eq!(body(&sink.frames[before]), b"!");
}

/// Scenario: A turn leaves complete ASCII records buffered as cancellation arrives and the open batch expires.
/// Guarantees: Cancellation preserves the unread bytes and expiry seals only records framed before the deadline.
#[test]
fn short_ascii_buffered_input_respects_cancel_and_flush_deadline() {
    let mut input = vec![b'\n'];
    input.extend(b"abc\n".repeat(100));
    let mut s = scheduler(&[&input], 512, 12, 1, 1, FramingConfig::Line(line()));
    let now = Instant::now();
    let clock = Rc::new(Cell::new(now));
    let mut sink = batcher(
        &s,
        Rc::clone(&clock),
        4096,
        super::super::config::FileMetadata::None,
    );
    let turn = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert!(matches!(turn.reason, Reason::Progress));
    fn buffered(s: &Scheduler<FakeIo>) -> &[u8] {
        let p = s.readers[0].as_ref().unwrap().partial.as_ref().unwrap();
        &p.input[p.cursor..]
    }
    let consumed = input.len() - buffered(&s).len();
    assert!(consumed >= 5 && consumed < input.len());
    let cancelled = s.turn(now, permission(), &mut sink, Waker::noop(), || true);
    assert!(matches!(cancelled.reason, Reason::Cancelled));
    assert_eq!(buffered(&s), &input[consumed..]);

    clock.set(sink.builder.next_deadline().unwrap());
    let expired = s.turn(clock.get(), permission(), &mut sink, Waker::noop(), || {
        false
    });
    assert!(matches!(expired.reason, Reason::Paused));
    assert_eq!(buffered(&s), &input[consumed..]);
    let batch = sink.builder.retained().unwrap();
    assert_eq!(batch.record_count, 1 + (consumed - 1) / 4);
    assert_eq!(batch.progress[0].new_committed_offset, consumed as u64);
}

/// Scenario: A long UTF-8 line spans source reads beside a ready marker under a small processing budget.
/// Guarantees: Byte charging bounds each turn, the marker runs on turn two, and completed output keeps the exact frontier guard.
#[test]
fn bulk_utf8_byte_budget_yields_to_ready_reader() {
    let mut hot = "\u{6771}\u{1f600}".repeat(40000).into_bytes();
    hot.push(b'\n');
    let config = LineConfig {
        max_line_bytes: hot.len(),
        max_record_bytes: hot.len(),
        ..line()
    };
    let mut s = scheduler(
        &[&hot, b"!\n"],
        131072,
        12,
        2,
        2,
        FramingConfig::Line(config),
    );
    let now = Instant::now();
    let mut sink = Sink::default();
    let first = tick(&mut s, &mut sink, now);
    assert_eq!(first.steps, 12);
    assert!(sink.frames.is_empty());
    let partial = s.readers[0].as_ref().unwrap().partial.as_ref().unwrap();
    let Framing::Line(f) = &partial.framer else {
        panic!("line framer");
    };
    assert!(f.next_expected_input_offset() > 512);
    assert!(f.next_expected_input_offset() <= 512 * first.steps as u64);
    let second = tick(&mut s, &mut sink, now);
    assert_eq!(second.key, Some(ReaderKey(1, 0)));
    assert_eq!(body(&sink.frames[0]), b"!");
    frames(&mut s, &mut sink, 2, now);
    let output = &sink.frames[1];
    assert_eq!(body(output), &hot[..hot.len() - 1]);
    assert_eq!(output.frame.range().end, hot.len() as u64);
    let window =
        cp::CommittedFrontierWindow::new(hot.len() as u64, &hot[hot.len() - 64..]).unwrap();
    assert_eq!(output.frontier.guard().unwrap(), window.guard().unwrap());
}

/// Scenario: A buffered long line remains unfinished when cancellation and an open-batch deadline arrive.
/// Guarantees: Both stop bulk consumption; only the preceding complete line can enter checkpoint progress.
#[test]
fn bulk_utf8_partial_respects_cancel_and_batch_deadline() {
    let mut input = b"ready\n".to_vec();
    input.extend("\u{e9}\u{1f600}".repeat(10000).bytes());
    input.push(b'\n');
    let config = LineConfig {
        max_line_bytes: input.len(),
        max_record_bytes: input.len(),
        ..line()
    };
    let mut s = scheduler(&[&input], 131072, 16, 1, 1, FramingConfig::Line(config));
    let now = Instant::now();
    let clock = Rc::new(Cell::new(now));
    let mut sink = batcher(
        &s,
        Rc::clone(&clock),
        4096,
        super::super::config::FileMetadata::None,
    );
    let turn = s.turn(now, permission(), &mut sink, Waker::noop(), || false);
    assert!(matches!(turn.reason, Reason::Progress), "{turn:?}");
    let buffered = |s: &Scheduler<FakeIo>| {
        let p = s.readers[0].as_ref().unwrap().partial.as_ref().unwrap();
        p.input.len() - p.cursor
    };
    let remaining = buffered(&s);
    assert!(remaining > 0 && remaining < input.len() - 512);
    let cancelled = s.turn(now, permission(), &mut sink, Waker::noop(), || true);
    assert!(matches!(cancelled.reason, Reason::Cancelled));
    assert_eq!(buffered(&s), remaining);
    clock.set(sink.builder.next_deadline().unwrap());
    let expired = s.turn(clock.get(), permission(), &mut sink, Waker::noop(), || {
        false
    });
    assert!(matches!(expired.reason, Reason::Paused));
    assert_eq!(buffered(&s), remaining);
    let batch = sink.builder.retained().unwrap();
    assert_eq!(batch.record_count, 1);
    assert_eq!(batch.progress[0].new_committed_offset, 6);
}

/// Scenario: Scanning slots spends the last step on the only buffered reader.
/// Guarantees: Drain resumes the same reader with its full input on the next turn.
#[test]
fn drain_step_budget_resumes_at_last_buffered_slot() {
    let now = Instant::now();
    let mut s = scheduler(
        &[b"", b"", b"", b"one\ntwo\n"],
        128,
        32,
        4,
        4,
        FramingConfig::Line(line()),
    );
    let mut sink = Sink {
        stop_at: Some(1),
        ..Sink::default()
    };
    frames(&mut s, &mut sink, 1, now);
    let reads = s.io.reads;
    sink.blocked = false;
    s.resume_sink();
    s.limits.steps = 4;
    s.stop_source_reads();
    let first = tick(&mut s, &mut sink, now);
    assert_eq!(first.steps, 4);
    assert_eq!(first.key, Some(ReaderKey(3, 0)));
    assert!(matches!(first.reason, Reason::Progress));
    assert_eq!(s.drain_cursor, Some(3));
    assert_eq!(sink.frames.len(), 1);
    frames(&mut s, &mut sink, 2, now);
    assert_eq!(body(&sink.frames[1]), b"two");
    assert_eq!(s.io.reads, reads);
    assert!(tick(&mut s, &mut sink, now).key.is_none());
}

/// Scenario: A buffered line is larger than several complete drain step budgets.
/// Guarantees: Bounded turns deliver the entire line once without reading the trailing partial.
#[test]
fn drain_step_budget_delivers_large_buffered_line_across_turns() {
    let now = Instant::now();
    let long = "x".repeat(8193);
    let input = format!("one\n{long}\npartial");
    let mut cfg = line();
    cfg.max_line_bytes = 16384;
    cfg.max_record_bytes = 16384;
    let mut s = scheduler(
        &[input.as_bytes()],
        16384,
        32,
        1,
        1,
        FramingConfig::Line(cfg),
    );
    let mut sink = Sink {
        stop_at: Some(1),
        ..Sink::default()
    };
    frames(&mut s, &mut sink, 1, now);
    let reads = s.io.reads;
    sink.blocked = false;
    s.resume_sink();
    s.limits.steps = 2;
    s.stop_source_reads();
    let mut turns = 0;
    loop {
        let t = tick(&mut s, &mut sink, now);
        assert_eq!(t.bytes, 0);
        turns += 1;
        assert!(turns < 100);
        if matches!(t.reason, Reason::Idle) && t.key.is_none() {
            break;
        }
    }
    assert!(turns > 16);
    assert_eq!(sink.frames.len(), 2);
    assert_eq!(body(&sink.frames[1]), long.as_bytes());
    assert_eq!(s.io.reads, reads);
}

fn attach_clock(s: &mut Scheduler<FakeIo>, start: Instant) -> Rc<Cell<Instant>> {
    let clock = Rc::new(Cell::new(start));
    let reader_clock = Rc::clone(&clock);
    s.set_monotonic_clock(Box::new(move || reader_clock.get()));
    clock
}

/// Scenario: a multiline record sits buffered at EOF with eof_interval < force_flush_period.
/// Guarantees: reprobes before expiry do not flush, growth refreshes the timer, and expiry flushes with RecordEnding::Idle and releases the partial slot.
#[test]
fn idle_flush_flushes_multiline_after_period_and_cancels_on_growth() {
    use super::super::{
        multiline::{GroupingMode, MultilineConfig, RecordEnding},
        multiline_pattern::{BoundaryPattern, PatternMode},
    };
    let pattern = BoundaryPattern::compile("^START", PatternMode::Text).unwrap();
    let cfg = FramingConfig::Multiline(
        MultilineConfig {
            line: line(),
            max_lines: 10,
            mode: GroupingMode::Start,
        },
        pattern,
    );
    let eof_interval = Duration::from_millis(30);
    let flush_period = Duration::from_millis(100);
    let mut s = scheduler_with_timers(
        &[b"START one\ncont\n"],
        64,
        32,
        1,
        1,
        cfg,
        eof_interval,
        flush_period,
    );
    let mut sink = Sink::default();
    let t0 = Instant::now();
    let clock = attach_clock(&mut s, t0);

    while !matches!(tick(&mut s, &mut sink, t0).reason, Reason::Eof) {}
    assert!(sink.frames.is_empty());
    assert_eq!(s.slots, 1);
    assert_eq!(
        s.next_deadline(permission(), &sink),
        Some(t0 + eof_interval)
    );

    let t_reprobe = t0 + eof_interval;
    clock.set(t_reprobe);
    while !matches!(tick(&mut s, &mut sink, t_reprobe).reason, Reason::Eof) {}
    assert!(sink.frames.is_empty());
    assert_eq!(
        s.next_deadline(permission(), &sink),
        Some(t_reprobe + eof_interval)
    );

    let t1 = t_reprobe + eof_interval;
    clock.set(t1);
    s.io.files[0].bytes.extend_from_slice(b"cont2\n");
    while !matches!(tick(&mut s, &mut sink, t1).reason, Reason::Eof) {}
    assert!(sink.frames.is_empty());
    assert_eq!(
        s.next_deadline(permission(), &sink),
        Some(t1 + eof_interval)
    );

    for delta_ms in [30, 60, 90] {
        let now = t1 + Duration::from_millis(delta_ms);
        clock.set(now);
        while !matches!(tick(&mut s, &mut sink, now).reason, Reason::Eof) {}
        assert!(sink.frames.is_empty(), "flushed early at +{delta_ms}ms");
    }
    assert_eq!(
        s.next_deadline(permission(), &sink),
        Some(t1 + flush_period)
    );
    clock.set(t1 + Duration::from_millis(99));
    assert!(matches!(
        tick(&mut s, &mut sink, t1 + Duration::from_millis(99)).reason,
        Reason::Idle
    ));
    assert!(sink.frames.is_empty());

    let t2 = t1 + flush_period;
    clock.set(t2);
    while !matches!(tick(&mut s, &mut sink, t2).reason, Reason::Eof) {}
    assert_eq!(sink.frames.len(), 1);
    assert_eq!(body(&sink.frames[0]), b"START one\ncont\ncont2");
    assert_eq!(
        sink.frames[0].frame.range(),
        super::super::decoder::SourceRange { start: 0, end: 21 }
    );
    let Frame::Multiline(ref rf) = sink.frames[0].frame else {
        panic!("expected multiline frame");
    };
    assert_eq!(rf.ending, RecordEnding::Idle);
    assert_eq!(s.slots, 0);
    assert_eq!(
        s.next_deadline(permission(), &sink),
        Some(t2 + eof_interval)
    );
}

/// Scenario: an unterminated physical line sits buffered under Line framing, and invalid or failing idle-flush paths execute.
/// Guarantees: Framing::Line flushes with LineEnding::Idle and releases its slot, decode failure at EOF surfaces Reason::Framing, and overflowing force_flush_period is rejected.
#[test]
fn idle_flush_flushes_unterminated_line_and_surfaces_decode_error() {
    use super::super::framer::LineEnding;
    let eof_interval = Duration::from_millis(20);
    let flush_period = Duration::from_millis(50);
    let mut s = scheduler_with_timers(
        &[b"unterminated-line"],
        64,
        32,
        1,
        1,
        FramingConfig::Line(line()),
        eof_interval,
        flush_period,
    );
    let mut sink = Sink::default();
    let t0 = Instant::now();
    let clock = attach_clock(&mut s, t0);
    while !matches!(tick(&mut s, &mut sink, t0).reason, Reason::Eof) {}
    assert!(sink.frames.is_empty());

    let t1 = t0 + flush_period;
    clock.set(t1);
    while !matches!(tick(&mut s, &mut sink, t1).reason, Reason::Eof) {}
    assert_eq!(sink.frames.len(), 1);
    assert_eq!(body(&sink.frames[0]), b"unterminated-line");
    let Frame::Line(ref lf) = sink.frames[0].frame else {
        panic!("expected line frame");
    };
    assert_eq!(lf.ending, LineEnding::Idle);
    assert_eq!(s.slots, 0);

    let fail_line = LineConfig {
        on_decode_error: OnDecodeError::Fail,
        ..line()
    };
    let mut sf = scheduler_with_timers(
        &[b"bad\xe2\x82"],
        64,
        32,
        1,
        1,
        FramingConfig::Line(fail_line),
        eof_interval,
        flush_period,
    );
    let fail_clock = attach_clock(&mut sf, t0);
    let mut sink2 = Sink::default();
    while !matches!(tick(&mut sf, &mut sink2, t0).reason, Reason::Eof) {}
    fail_clock.set(t1);
    let saw_err = (0..8).any(|_| {
        matches!(
            tick(&mut sf, &mut sink2, t1).reason,
            Reason::Framing(FramingFailure::Line(_))
        )
    });
    assert!(saw_err);

    let cfg = FramingConfig::Line(line());
    let budget = cfg.slot_bytes(64).unwrap();
    let bad = Scheduler::new(
        FakeIo {
            files: Vec::new(),
            opens: Rc::new(Cell::new(0)),
            peak: 0,
            reads: 0,
            metadata_calls: 0,
            advance_on_read: None,
            open_error: None,
            read_error: None,
            calls: Rc::new(RefCell::new(Vec::new())),
        },
        Limits {
            readers: 1,
            descriptors: 1,
            read_bytes: 64,
            steps: 8,
            partial_bytes: budget,
            eof_interval: Duration::from_millis(50),
            force_flush_period: Duration::MAX,
        },
        cfg,
        Arc::new(ProbeBudget::default()),
        Instant::now(),
    );
    assert!(matches!(bad, Err(Fault::Configuration)));
}

/// Scenario: idle completion interacts with Flow::Stop, stop_source_reads() drain (including an evicted handle), and empty resumed continuations.
/// Guarantees: Flow::Stop releases the empty partial slot and arms check_size, drain never reopens an evicted handle or returns Reason::Eof, and empty continuations do not arm idle_deadline.
#[test]
fn idle_flush_pause_drain_and_empty_continuation_invariants() {
    use super::super::{
        multiline::{GroupingMode, MultilineConfig},
        multiline_pattern::{BoundaryPattern, PatternMode},
    };
    let eof_interval = Duration::from_millis(200);
    let flush_period = Duration::from_millis(50);
    let t0 = Instant::now();
    let t1 = t0 + flush_period;

    // 1. Flow::Stop on completed_idle still releases the empty slot and arms check_size.
    let mut s = scheduler_with_timers(
        &[b"unterm"],
        64,
        32,
        1,
        1,
        FramingConfig::Line(line()),
        eof_interval,
        flush_period,
    );
    let clock = attach_clock(&mut s, t0);
    let mut sink = Sink {
        stop_at: Some(1),
        ..Sink::default()
    };
    while !matches!(tick(&mut s, &mut sink, t0).reason, Reason::Eof) {}
    assert_eq!(s.slots, 1);
    clock.set(t1);
    assert!(matches!(tick(&mut s, &mut sink, t1).reason, Reason::Paused));
    assert_eq!(sink.frames.len(), 1);
    assert_eq!(s.slots, 0);
    assert!(s.readers[0].as_ref().unwrap().check_size);

    // 2. Multi-step multiline idle_completing (two records via start-pattern lookahead) finishes
    // with Reason::Idle under drain, and never reopens an evicted handle.
    let pat = BoundaryPattern::compile("^START ", PatternMode::Text).unwrap();
    let ml_cfg = FramingConfig::Multiline(
        MultilineConfig {
            line: line(),
            max_lines: 10,
            mode: GroupingMode::Start,
        },
        pat,
    );
    let two_stage = b"START first\nSTART second";
    let mut sd = scheduler_with_timers(
        &[two_stage],
        128,
        32,
        1,
        1,
        ml_cfg.clone(),
        eof_interval,
        flush_period,
    );
    let clock_d = attach_clock(&mut sd, t0);
    let mut sink_d = Sink {
        stop_at: Some(1),
        ..Sink::default()
    };
    while !matches!(tick(&mut sd, &mut sink_d, t0).reason, Reason::Eof) {}
    clock_d.set(t1);
    assert!(matches!(
        tick(&mut sd, &mut sink_d, t1).reason,
        Reason::Paused
    ));
    assert_eq!(sink_d.frames.len(), 1);
    assert!(sd.readers[0].as_ref().unwrap().idle_completing);

    sink_d.blocked = false;
    sink_d.stop_at = None;
    sd.resume_sink();
    sd.stop_source_reads();
    assert!(matches!(
        tick(&mut sd, &mut sink_d, t1).reason,
        Reason::Idle
    ));
    assert_eq!(sink_d.frames.len(), 2);
    assert_eq!(sd.slots, 0);

    let mut se = scheduler_with_timers(
        &[two_stage],
        128,
        32,
        1,
        1,
        ml_cfg,
        eof_interval,
        flush_period,
    );
    let clock_e = attach_clock(&mut se, t0);
    let mut sink_e = Sink {
        stop_at: Some(1),
        ..Sink::default()
    };
    while !matches!(tick(&mut se, &mut sink_e, t0).reason, Reason::Eof) {}
    clock_e.set(t1);
    assert!(matches!(
        tick(&mut se, &mut sink_e, t1).reason,
        Reason::Paused
    ));
    se.evict_handle(se.readers[0].as_ref().unwrap().last_service, 0);
    assert_eq!(se.io.opens.get(), 0);
    sink_e.blocked = false;
    sink_e.stop_at = None;
    se.resume_sink();
    se.stop_source_reads();
    assert!(matches!(
        tick(&mut se, &mut sink_e, t1).reason,
        Reason::Idle
    ));
    assert_eq!(se.io.opens.get(), 0);

    // 3. Resumed Continuation with zero pending bytes at EOF must not arm idle_deadline.
    let mut sc = scheduler_with_timers(
        &[b"abcd"],
        64,
        32,
        1,
        1,
        FramingConfig::Line(LineConfig {
            max_line_bytes: 4,
            max_record_bytes: 4,
            ..line()
        }),
        eof_interval,
        flush_period,
    );
    let _clock_c = attach_clock(&mut sc, t0);
    let reader = sc.readers[0].as_mut().unwrap();
    reader.window.append(b"abcd").unwrap();
    reader.evidence.applied_offset = 4;
    reader.evidence.applied_guard = reader.window.guard();
    reader.resume = cp::FramingResume::Continuation {
        record_start_offset: 0,
        record_end_offset: 0,
        next_fragment_index: 1,
    };
    let mut sink_c = Sink::default();
    while !matches!(tick(&mut sc, &mut sink_c, t0).reason, Reason::Eof) {}
    assert!(sink_c.frames.is_empty());
    assert!(sc.readers[0].as_ref().unwrap().idle_deadline.is_none());
    assert_eq!(
        sc.next_deadline(permission(), &sink_c),
        Some(t0 + eof_interval)
    );
}

/// Scenario: monotonic time advances past force_flush_period during a blocking read of a partial record.
/// Guarantees: last_activity is captured after the successful read, so the subsequent EOF waits the full force_flush_period instead of flushing immediately.
#[test]
fn idle_flush_activity_timestamp_is_captured_after_read() {
    let eof_interval = Duration::from_millis(200);
    let flush_period = Duration::from_millis(50);
    let mut s = scheduler_with_timers(
        &[b"partial-record"],
        64,
        32,
        1,
        1,
        FramingConfig::Line(line()),
        eof_interval,
        flush_period,
    );
    let t0 = Instant::now();
    let clock = attach_clock(&mut s, t0);
    let read_delay = flush_period * 2;
    s.io.advance_on_read = Some((Rc::clone(&clock), read_delay));
    let mut sink = Sink::default();

    // First turn starts at t0, but the read completes at t0 + 2 * flush_period.
    let read_turn = tick(&mut s, &mut sink, t0);
    assert!(matches!(read_turn.reason, Reason::Progress));
    let t_after_read = t0 + read_delay;
    assert_eq!(clock.get(), t_after_read);
    assert_eq!(
        s.readers[0].as_ref().unwrap().last_activity,
        Some(t_after_read)
    );
    assert!(sink.frames.is_empty());

    // Reaching EOF at t_after_read must not flush immediately despite t_after_read > t0 + flush_period.
    let eof_turn = tick(&mut s, &mut sink, t_after_read);
    assert!(matches!(eof_turn.reason, Reason::Eof));
    assert!(sink.frames.is_empty());
    assert_eq!(
        s.next_deadline(permission(), &sink),
        Some(t_after_read + flush_period)
    );

    // Just before the post-read deadline, the partial record remains buffered.
    let before = t_after_read + flush_period - Duration::from_millis(1);
    clock.set(before);
    assert!(matches!(
        tick(&mut s, &mut sink, before).reason,
        Reason::Idle
    ));
    assert!(sink.frames.is_empty());

    // At t_after_read + flush_period, EOF flushes the buffered partial record.
    let due = t_after_read + flush_period;
    clock.set(due);
    while !matches!(tick(&mut s, &mut sink, due).reason, Reason::Eof) {}
    assert_eq!(sink.frames.len(), 1);
    assert_eq!(body(&sink.frames[0]), b"partial-record");
}

/// Scenario: under on_decode_error: fail, an open batch holds earlier valid records from two files when idle flush expires on incomplete UTF-8.
/// Guarantees: idle expiry seals the open batch and returns Paused first, surfaces Reason::Framing only after batch release, and recovers cleanly if completing bytes arrive during the pause.
#[test]
fn idle_flush_decode_fail_flushes_open_batch_first() {
    use super::super::config::FileMetadata;
    let eof_interval = Duration::from_millis(200);
    let flush_period = Duration::from_millis(50);
    let fail_line = LineConfig {
        on_decode_error: OnDecodeError::Fail,
        ..line()
    };

    // 1. Failing path: seal and resolve the open batch before surfacing Reason::Framing.
    let mut s = scheduler_with_timers(
        &[b"good-a\n", b"good-b\nbad\xe2\x82"],
        64,
        32,
        2,
        2,
        FramingConfig::Line(fail_line),
        eof_interval,
        flush_period,
    );
    let t0 = Instant::now();
    let clock = attach_clock(&mut s, t0);
    let mut sink = batcher(&s, Rc::clone(&clock), 1024, FileMetadata::None);
    while s.deadlines.len() < 2 {
        let turn = s.turn(t0, permission(), &mut sink, Waker::noop(), || false);
        assert!(
            matches!(turn.reason, Reason::Progress | Reason::Eof),
            "{turn:?}"
        );
    }
    assert!(sink.builder.retained().is_none());
    assert!(sink.unresolved(ReaderKey(0, 0), 7));
    assert!(sink.unresolved(ReaderKey(1, 0), 7));

    let t1 = t0 + flush_period;
    clock.set(t1);
    let paused = s.turn(t1, permission(), &mut sink, Waker::noop(), || false);
    assert!(matches!(paused.reason, Reason::Paused), "{paused:?}");
    let batch = sink.builder.retained().expect("sealed open batch");
    assert_eq!(batch.record_count, 2);
    let applied = batch.progress.clone();
    assert!(applied.iter().all(|p| p.new_committed_offset == 7));

    sink.builder.release_applied(&applied, t1).unwrap();
    s.resume_sink();
    let failed = s.turn(t1, permission(), &mut sink, Waker::noop(), || false);
    assert!(
        matches!(failed.reason, Reason::Framing(FramingFailure::Line(_))),
        "{failed:?}"
    );

    // 2. Recovery path: completing bytes arriving during the pause cancel idle completion.
    let mut sr = scheduler_with_timers(
        &[b"good-b\nbad\xe2\x82"],
        64,
        32,
        1,
        1,
        FramingConfig::Line(fail_line),
        eof_interval,
        flush_period,
    );
    let clock_r = attach_clock(&mut sr, t0);
    let mut sink_r = batcher(&sr, Rc::clone(&clock_r), 1024, FileMetadata::None);
    while sr.deadlines.is_empty() {
        let turn = sr.turn(t0, permission(), &mut sink_r, Waker::noop(), || false);
        assert!(
            matches!(turn.reason, Reason::Progress | Reason::Eof),
            "{turn:?}"
        );
    }
    clock_r.set(t1);
    let paused_r = sr.turn(t1, permission(), &mut sink_r, Waker::noop(), || false);
    assert!(matches!(paused_r.reason, Reason::Paused), "{paused_r:?}");
    let applied_r = sink_r.builder.retained().unwrap().progress.clone();
    assert_eq!(applied_r[0].new_committed_offset, 7);
    sink_r.builder.release_applied(&applied_r, t1).unwrap();
    sr.io.files[0].bytes.extend_from_slice(b"\xac\n");
    sr.resume_sink();
    while sr.deadlines.is_empty() {
        let turn = sr.turn(t1, permission(), &mut sink_r, Waker::noop(), || false);
        assert!(
            matches!(turn.reason, Reason::Progress | Reason::Eof),
            "{turn:?}"
        );
    }
    sink_r.builder.seal().unwrap();
    let recovered = sink_r.builder.retained().expect("recovered UTF-8 record");
    assert_eq!(recovered.record_count, 1);
    assert_eq!(recovered.progress[0].new_committed_offset, 14);
}

/// Scenario: A pluggable FormatReassembler joins continuation lines, lets the receiver compute frontier windows from source history, handles EOF-gated idle flush, and surfaces a fail-policy error only after resolving earlier open-batch records.
/// Guarantees: Scheduler drives any boxed FormatReassembler without format-specific or checkpoint-internal coupling, preserves contiguous SourceRange and frontier handoff, releases partial slots after idle flush, and flushes open batches before terminal reassembler errors.
#[test]
fn pluggable_format_reassembler_end_to_end() {
    use super::super::{
        config::FileMetadata,
        decoder::SourceRange,
        framer::{LineBody, PartialCompletion},
        multiline::{RecordCompletion, RecordEnding, RecordFrame, RecordStart, RecordStep},
        reassembly::{
            FormatReassembler, FormatReassemblerFactory, ReassemblyError, ReassemblyFailure,
        },
    };
    use std::sync::Arc;

    // Tiny line-joining reassembler: `P:<part>\n` buffers, `F:<part>\n` emits
    // the joined body, and `E:` triggers a fail-policy error on idle flush.
    #[derive(Debug)]
    struct JoinFactory {
        fail_on_idle: bool,
    }

    struct JoinReassembler {
        next_offset: u64,
        start_offset: Option<u64>,
        buf: Vec<u8>,
        fail_on_idle: bool,
    }

    impl FormatReassembler for JoinReassembler {
        fn next(&mut self, offset: u64, input: &[u8]) -> Result<RecordStep, ReassemblyFailure> {
            assert_eq!(offset, self.next_offset, "scheduler offset continuity");
            if input.is_empty() {
                return Ok(RecordStep {
                    consumed: 0,
                    frame: None,
                    advanced: false,
                });
            }
            let Some(nl) = input.iter().position(|&b| b == b'\n') else {
                let _ = self.start_offset.get_or_insert(offset);
                if input.starts_with(b"E:") {
                    self.fail_on_idle = true;
                } else {
                    self.buf.extend_from_slice(input);
                }
                self.next_offset += input.len() as u64;
                return Ok(RecordStep {
                    consumed: input.len(),
                    frame: None,
                    advanced: true,
                });
            };
            let consumed = nl + 1;
            let line = &input[..nl];
            self.next_offset += consumed as u64;
            if let Some(part) = line.strip_prefix(b"P:") {
                let _ = self.start_offset.get_or_insert(offset);
                self.buf.extend_from_slice(part);
                return Ok(RecordStep {
                    consumed,
                    frame: None,
                    advanced: true,
                });
            }
            let part = line.strip_prefix(b"F:").unwrap_or(line);
            let start = self.start_offset.take().unwrap_or(offset);
            self.buf.extend_from_slice(part);
            let body = String::from_utf8(std::mem::take(&mut self.buf)).unwrap();
            let end = self.next_offset;
            Ok(RecordStep {
                consumed,
                frame: Some(RecordFrame {
                    body: LineBody::Text(body),
                    body_range: SourceRange {
                        start,
                        end: end - 1,
                    },
                    frame_range: SourceRange { start, end },
                    ending: RecordEnding::FormatComplete,
                    pattern_not_matched: false,
                    fragment: None,
                    continuation: None,
                    truncated: false,
                    discarded_source_bytes: 0,
                    malformed_units: 0,
                }),
                advanced: true,
            })
        }

        fn complete_partial(
            &mut self,
            reason: PartialCompletion,
        ) -> Result<RecordCompletion, ReassemblyError> {
            if self.fail_on_idle {
                return Err(ReassemblyError::Format("incomplete token on idle".into()));
            }
            let Some(start) = self.start_offset.take() else {
                return Ok(RecordCompletion {
                    frame: None,
                    complete: true,
                });
            };
            let body = String::from_utf8(std::mem::take(&mut self.buf)).unwrap();
            let end = self.next_offset;
            Ok(RecordCompletion {
                frame: Some(RecordFrame {
                    body: LineBody::Text(body),
                    body_range: SourceRange { start, end },
                    frame_range: SourceRange { start, end },
                    ending: match reason {
                        PartialCompletion::Idle => RecordEnding::Idle,
                        PartialCompletion::PermanentEof => RecordEnding::PermanentEof,
                    },
                    pattern_not_matched: false,
                    fragment: None,
                    continuation: None,
                    truncated: false,
                    discarded_source_bytes: 0,
                    malformed_units: 0,
                }),
                complete: true,
            })
        }

        fn pending_source_start(&self) -> Option<u64> {
            self.start_offset
        }

        fn retained_capacity(&self) -> usize {
            size_of::<Self>() + self.buf.capacity()
        }
    }

    impl FormatReassemblerFactory for JoinFactory {
        fn profile(&self) -> cp::ReassemblerProfile {
            cp::ReassemblerProfile {
                id: "join-test-v1".into(),
                config_bytes: Vec::new(),
            }
        }
        fn payload_peak_bytes(&self) -> Result<usize, ReassemblyError> {
            Ok(512)
        }
        fn max_body_bytes(&self) -> usize {
            256
        }
        fn can_fail_on_idle_completion(&self) -> bool {
            self.fail_on_idle
        }
        fn create(
            &self,
            start: RecordStart,
        ) -> Result<Box<dyn FormatReassembler>, ReassemblyError> {
            let next_offset = match start {
                RecordStart::NewStream => 0,
                RecordStart::ResumeAt(off) => off,
                RecordStart::Continuation { offset, .. } => offset,
            };
            Ok(Box::new(JoinReassembler {
                next_offset,
                start_offset: None,
                buf: Vec::new(),
                fail_on_idle: false,
            }))
        }
    }

    // 1. Reassemble P:+P:+F:, verify receiver-computed frontier window, then idle-flush an incomplete P:.
    let input = b"P:hello-\nP:world-\nF:done\nP:dangling\n";
    let eof_interval = Duration::from_millis(30);
    let flush_period = Duration::from_millis(80);
    let mut s = scheduler_with_timers(
        &[input],
        128,
        32,
        1,
        1,
        FramingConfig::reassembler(Arc::new(JoinFactory {
            fail_on_idle: false,
        }))
        .unwrap(),
        eof_interval,
        flush_period,
    );
    let t0 = Instant::now();
    let clock = attach_clock(&mut s, t0);
    let mut sink = Sink::default();

    while !matches!(tick(&mut s, &mut sink, t0).reason, Reason::Eof) {}
    assert_eq!(sink.frames.len(), 1);
    assert_eq!(body(&sink.frames[0]), b"hello-world-done");
    assert_eq!(
        sink.frames[0].frame.range(),
        SourceRange { start: 0, end: 25 }
    );
    let Frame::Multiline(ref first) = sink.frames[0].frame else {
        panic!("expected reassembled RecordFrame");
    };
    assert_eq!(first.ending, RecordEnding::FormatComplete);
    assert_eq!(sink.frames[0].frontier.bytes(), &input[..25]);

    let t1 = t0 + flush_period;
    clock.set(t1);
    while !matches!(tick(&mut s, &mut sink, t1).reason, Reason::Eof) {}
    assert_eq!(sink.frames.len(), 2);
    assert_eq!(body(&sink.frames[1]), b"dangling");
    let Frame::Multiline(ref second) = sink.frames[1].frame else {
        panic!("expected idle-flushed RecordFrame");
    };
    assert_eq!(second.ending, RecordEnding::Idle);
    assert_eq!(s.slots, 0);

    // 2. When can_fail_on_idle_completion is true, idle expiry seals earlier open-batch records first.
    let mut sf = scheduler_with_timers(
        &[b"F:ok\nE:bad"],
        64,
        32,
        1,
        1,
        FramingConfig::reassembler(Arc::new(JoinFactory { fail_on_idle: true })).unwrap(),
        Duration::from_millis(200),
        Duration::from_millis(50),
    );
    let clock_f = attach_clock(&mut sf, t0);
    let mut sink_f = batcher(&sf, Rc::clone(&clock_f), 1024, FileMetadata::None);
    while sf.deadlines.is_empty() {
        let turn = sf.turn(t0, permission(), &mut sink_f, Waker::noop(), || false);
        assert!(
            matches!(turn.reason, Reason::Progress | Reason::Eof),
            "{turn:?}"
        );
    }
    let due = t0 + Duration::from_millis(50);
    clock_f.set(due);
    let paused = sf.turn(due, permission(), &mut sink_f, Waker::noop(), || false);
    assert!(matches!(paused.reason, Reason::Paused), "{paused:?}");
    let sealed = sink_f.builder.retained().expect("open batch sealed first");
    assert_eq!(sealed.record_count, 1);
    let applied = sealed.progress.clone();
    assert_eq!(applied[0].new_committed_offset, 5);
    sink_f.builder.release_applied(&applied, due).unwrap();
    sf.resume_sink();

    let failed = sf.turn(due, permission(), &mut sink_f, Waker::noop(), || false);
    assert!(
        matches!(
            failed.reason,
            Reason::Framing(FramingFailure::Reassembler(ReassemblyError::Format(_)))
        ),
        "{failed:?}"
    );
}

/// Scenario: A pluggable FormatReassembler reports consumed bytes past input.len() (on Ok or Err) or past u64::MAX.
/// Guarantees: Partial::next and Scheduler fail closed with Fault::SourceContract without panicking or mutating partial state.
#[test]
fn reassembler_overconsume_and_offset_overflow_fail_closed() {
    use super::super::{
        framer::PartialCompletion,
        multiline::{RecordCompletion, RecordStart, RecordStep},
        reassembly::{
            FormatReassembler, FormatReassemblerFactory, ReassemblyError, ReassemblyFailure,
        },
    };
    use std::sync::Arc;

    #[derive(Debug)]
    struct BadConsumeFactory {
        consumed: usize,
        return_err: bool,
    }
    struct BadConsumeReassembler {
        consumed: usize,
        return_err: bool,
    }
    impl FormatReassembler for BadConsumeReassembler {
        fn next(&mut self, _offset: u64, _input: &[u8]) -> Result<RecordStep, ReassemblyFailure> {
            if self.return_err {
                Err(ReassemblyFailure {
                    consumed: self.consumed,
                    error: ReassemblyError::Format("boom".into()),
                })
            } else {
                Ok(RecordStep {
                    consumed: self.consumed,
                    frame: None,
                    advanced: true,
                })
            }
        }
        fn complete_partial(
            &mut self,
            _reason: PartialCompletion,
        ) -> Result<RecordCompletion, ReassemblyError> {
            Ok(RecordCompletion {
                frame: None,
                complete: true,
            })
        }
        fn pending_source_start(&self) -> Option<u64> {
            None
        }
        fn retained_capacity(&self) -> usize {
            size_of::<Self>()
        }
    }
    impl FormatReassemblerFactory for BadConsumeFactory {
        fn profile(&self) -> cp::ReassemblerProfile {
            cp::ReassemblerProfile {
                id: "bad-consume-v1".into(),
                config_bytes: Vec::new(),
            }
        }
        fn payload_peak_bytes(&self) -> Result<usize, ReassemblyError> {
            Ok(256)
        }
        fn max_body_bytes(&self) -> usize {
            64
        }
        fn create(
            &self,
            _start: RecordStart,
        ) -> Result<Box<dyn FormatReassembler>, ReassemblyError> {
            Ok(Box::new(BadConsumeReassembler {
                consumed: self.consumed,
                return_err: self.return_err,
            }))
        }
    }

    for return_err in [false, true] {
        let cfg = FramingConfig::reassembler(Arc::new(BadConsumeFactory {
            consumed: 6,
            return_err,
        }))
        .unwrap();
        let mut s = scheduler(&[b"abc"], 16, 8, 1, 1, cfg);
        let mut sink = Sink::default();
        let mut terminal = None;
        for _ in 0..8 {
            let turn = s.turn(
                Instant::now(),
                permission(),
                &mut sink,
                Waker::noop(),
                || false,
            );
            if matches!(turn.reason, Reason::Terminal(Fault::SourceContract)) {
                terminal = Some(turn.reason);
                break;
            }
            assert!(
                matches!(turn.reason, Reason::Progress),
                "return_err={return_err}: {turn:?}"
            );
        }
        assert!(
            matches!(terminal, Some(Reason::Terminal(Fault::SourceContract))),
            "return_err={return_err}: {terminal:?}"
        );
        let partial = s.readers[0].as_ref().unwrap().partial.as_ref().unwrap();
        assert_eq!(partial.history_end, 0);
        assert!(partial.history.is_empty());
        assert!(!partial.continuing);
    }

    let cfg = FramingConfig::reassembler(Arc::new(BadConsumeFactory {
        consumed: 1,
        return_err: false,
    }))
    .unwrap();
    let mut partial = cfg
        .create(u64::MAX, false, &Window::empty(), cp::FramingResume::Clean)
        .unwrap();
    assert!(matches!(
        partial.next(b"a", &mut None),
        Err(Fault::SourceContract)
    ));
    assert_eq!(partial.history_end, u64::MAX);
    assert!(partial.history.is_empty());
}

/// Scenario: A FormatReassembler returns advanced=false while input is non-empty, bytes were consumed, or a frame was emitted.
/// Guarantees: Scheduler and Partial::next fail closed with Fault::SourceContract instead of setting needs_input and dropping bytes.
#[test]
fn reassembler_advanced_false_with_work_fails_closed() {
    use super::super::{
        decoder::SourceRange,
        framer::{LineBody, PartialCompletion},
        multiline::{RecordCompletion, RecordEnding, RecordFrame, RecordStart, RecordStep},
        reassembly::{
            FormatReassembler, FormatReassemblerFactory, ReassemblyError, ReassemblyFailure,
            StubFactory,
        },
    };
    use std::sync::Arc;

    // 1. Non-empty input with consumed=0, frame=None, advanced=false (NoopReassembler) via Scheduler.
    let mut s = scheduler(
        &[b"hello"],
        16,
        8,
        1,
        1,
        FramingConfig::reassembler(Arc::new(StubFactory::new(64))).unwrap(),
    );
    let mut sink = Sink::default();
    let mut saw_fault = false;
    for _ in 0..8 {
        let turn = s.turn(
            Instant::now(),
            permission(),
            &mut sink,
            Waker::noop(),
            || false,
        );
        if matches!(turn.reason, Reason::Terminal(Fault::SourceContract)) {
            saw_fault = true;
            break;
        }
        assert!(matches!(turn.reason, Reason::Progress), "{turn:?}");
    }
    assert!(saw_fault, "expected Fault::SourceContract");
    assert!(sink.frames.is_empty());

    // 2. Empty input with frame=Some(_) and advanced=false, and non-empty input with consumed=len and advanced=false.
    #[derive(Debug)]
    struct StallFactory(bool);
    struct StallReassembler(bool);
    impl FormatReassembler for StallReassembler {
        fn next(&mut self, offset: u64, input: &[u8]) -> Result<RecordStep, ReassemblyFailure> {
            if self.0 {
                Ok(RecordStep {
                    consumed: 0,
                    frame: Some(RecordFrame {
                        body: LineBody::Text("x".into()),
                        body_range: SourceRange { start: 0, end: 1 },
                        frame_range: SourceRange { start: 0, end: 1 },
                        ending: RecordEnding::FormatComplete,
                        pattern_not_matched: false,
                        fragment: None,
                        continuation: None,
                        truncated: false,
                        discarded_source_bytes: 0,
                        malformed_units: 0,
                    }),
                    advanced: false,
                })
            } else {
                let _ = offset;
                Ok(RecordStep {
                    consumed: input.len(),
                    frame: None,
                    advanced: false,
                })
            }
        }
        fn complete_partial(
            &mut self,
            _reason: PartialCompletion,
        ) -> Result<RecordCompletion, ReassemblyError> {
            Ok(RecordCompletion {
                frame: None,
                complete: true,
            })
        }
        fn pending_source_start(&self) -> Option<u64> {
            None
        }
        fn retained_capacity(&self) -> usize {
            size_of::<Self>()
        }
    }
    impl FormatReassemblerFactory for StallFactory {
        fn profile(&self) -> cp::ReassemblerProfile {
            cp::ReassemblerProfile {
                id: "stall-v1".into(),
                config_bytes: Vec::new(),
            }
        }
        fn payload_peak_bytes(&self) -> Result<usize, ReassemblyError> {
            Ok(256)
        }
        fn max_body_bytes(&self) -> usize {
            64
        }
        fn create(
            &self,
            _start: RecordStart,
        ) -> Result<Box<dyn FormatReassembler>, ReassemblyError> {
            Ok(Box::new(StallReassembler(self.0)))
        }
    }

    for (emit_frame, input) in [(true, b"".as_slice()), (false, b"ab".as_slice())] {
        let cfg = FramingConfig::reassembler(Arc::new(StallFactory(emit_frame))).unwrap();
        let mut partial = cfg
            .create(0, true, &Window::empty(), cp::FramingResume::Clean)
            .unwrap();
        assert!(matches!(
            partial.next(input, &mut None),
            Err(Fault::SourceContract)
        ));
        assert_eq!(partial.history_end, 0);
    }
}

/// Scenario: A multi-step idle completion with can_fail_on_idle_completion emits a valid frame with complete=false and fails on the following step.
/// Guarantees: Scheduler flushes and pauses on the open batch containing the first frame before invoking the failing second complete_partial(Idle) call.
#[test]
fn reassembler_multistep_idle_completion_flushes_before_failing_step() {
    use super::super::{
        config::FileMetadata,
        decoder::SourceRange,
        framer::{LineBody, PartialCompletion},
        multiline::{RecordCompletion, RecordEnding, RecordFrame, RecordStart, RecordStep},
        reassembly::{
            FormatReassembler, FormatReassemblerFactory, ReassemblyError, ReassemblyFailure,
        },
    };
    use std::sync::Arc;

    #[derive(Debug)]
    struct MultiStepFailFactory;
    struct MultiStepFailReassembler {
        pending: bool,
        step: u8,
    }
    impl FormatReassembler for MultiStepFailReassembler {
        fn next(&mut self, _offset: u64, input: &[u8]) -> Result<RecordStep, ReassemblyFailure> {
            if input.is_empty() {
                return Ok(RecordStep {
                    consumed: 0,
                    frame: None,
                    advanced: false,
                });
            }
            self.pending = true;
            Ok(RecordStep {
                consumed: input.len(),
                frame: None,
                advanced: true,
            })
        }
        fn complete_partial(
            &mut self,
            reason: PartialCompletion,
        ) -> Result<RecordCompletion, ReassemblyError> {
            assert_eq!(reason, PartialCompletion::Idle);
            self.step += 1;
            if self.step == 1 {
                Ok(RecordCompletion {
                    frame: Some(RecordFrame {
                        body: LineBody::Text("first".into()),
                        body_range: SourceRange { start: 0, end: 5 },
                        frame_range: SourceRange { start: 0, end: 6 },
                        ending: RecordEnding::FormatBoundary,
                        pattern_not_matched: false,
                        fragment: None,
                        continuation: None,
                        truncated: false,
                        discarded_source_bytes: 0,
                        malformed_units: 0,
                    }),
                    complete: false,
                })
            } else {
                Err(ReassemblyError::Format("second step failed".into()))
            }
        }
        fn pending_source_start(&self) -> Option<u64> {
            self.pending.then_some(if self.step == 0 { 0 } else { 6 })
        }
        fn retained_capacity(&self) -> usize {
            size_of::<Self>()
        }
    }
    impl FormatReassemblerFactory for MultiStepFailFactory {
        fn profile(&self) -> cp::ReassemblerProfile {
            cp::ReassemblerProfile {
                id: "multi-fail-v1".into(),
                config_bytes: Vec::new(),
            }
        }
        fn payload_peak_bytes(&self) -> Result<usize, ReassemblyError> {
            Ok(512)
        }
        fn lookahead_bytes(&self) -> usize {
            16
        }
        fn max_body_bytes(&self) -> usize {
            64
        }
        fn can_fail_on_idle_completion(&self) -> bool {
            true
        }
        fn create(
            &self,
            _start: RecordStart,
        ) -> Result<Box<dyn FormatReassembler>, ReassemblyError> {
            Ok(Box::new(MultiStepFailReassembler {
                pending: false,
                step: 0,
            }))
        }
    }

    let mut s = scheduler_with_timers(
        &[b"first\nbad"],
        64,
        32,
        1,
        1,
        FramingConfig::reassembler(Arc::new(MultiStepFailFactory)).unwrap(),
        Duration::from_millis(200),
        Duration::from_millis(50),
    );
    let t0 = Instant::now();
    let clock = attach_clock(&mut s, t0);
    let mut sink = batcher(&s, Rc::clone(&clock), 1024, FileMetadata::None);
    while s.deadlines.is_empty() {
        let turn = s.turn(t0, permission(), &mut sink, Waker::noop(), || false);
        assert!(
            matches!(turn.reason, Reason::Progress | Reason::Eof),
            "{turn:?}"
        );
    }

    let due = t0 + Duration::from_millis(50);
    clock.set(due);
    let paused = s.turn(due, permission(), &mut sink, Waker::noop(), || false);
    assert!(matches!(paused.reason, Reason::Paused), "{paused:?}");
    let sealed = sink.builder.retained().expect("first idle frame sealed");
    assert_eq!(sealed.record_count, 1);
    let applied = sealed.progress.clone();
    assert_eq!(applied[0].new_committed_offset, 6);
    sink.builder.release_applied(&applied, due).unwrap();
    s.resume_sink();

    let failed = s.turn(due, permission(), &mut sink, Waker::noop(), || false);
    assert!(
        matches!(
            failed.reason,
            Reason::Framing(FramingFailure::Reassembler(ReassemblyError::Format(_)))
        ),
        "{failed:?}"
    );
}

/// Scenario: A FormatReassemblerFactory inherits the default can_fail_on_idle_completion() implementation (false) with an open batch present at idle expiry.
/// Guarantees: Idle expiry does not pause or prematurely seal the earlier open-batch record before emitting the idle-completed frame.
#[test]
fn reassembler_default_idle_completion_does_not_flush_open_batch() {
    use super::super::{
        config::FileMetadata,
        decoder::SourceRange,
        framer::{LineBody, PartialCompletion},
        multiline::{RecordCompletion, RecordEnding, RecordFrame, RecordStart, RecordStep},
        reassembly::{
            FormatReassembler, FormatReassemblerFactory, ReassemblyError, ReassemblyFailure,
        },
    };
    use std::sync::Arc;

    // Deliberately inherits the default `can_fail_on_idle_completion()` -> `false`.
    #[derive(Debug)]
    struct DefaultIdleFactory;
    struct DefaultIdleReassembler {
        offset: u64,
        pending: Option<(u64, Vec<u8>)>,
    }
    impl FormatReassembler for DefaultIdleReassembler {
        fn next(&mut self, offset: u64, input: &[u8]) -> Result<RecordStep, ReassemblyFailure> {
            assert_eq!(offset, self.offset);
            if input.is_empty() {
                return Ok(RecordStep {
                    consumed: 0,
                    frame: None,
                    advanced: false,
                });
            }
            let Some(nl) = input.iter().position(|&b| b == b'\n') else {
                let entry = self.pending.get_or_insert((offset, Vec::new()));
                entry.1.extend_from_slice(input);
                self.offset += input.len() as u64;
                return Ok(RecordStep {
                    consumed: input.len(),
                    frame: None,
                    advanced: true,
                });
            };
            let consumed = nl + 1;
            let end = offset + consumed as u64;
            self.offset = end;
            let body = String::from_utf8(input[..nl].to_vec()).unwrap();
            Ok(RecordStep {
                consumed,
                frame: Some(RecordFrame {
                    body: LineBody::Text(body),
                    body_range: SourceRange {
                        start: offset,
                        end: end - 1,
                    },
                    frame_range: SourceRange { start: offset, end },
                    ending: RecordEnding::FormatComplete,
                    pattern_not_matched: false,
                    fragment: None,
                    continuation: None,
                    truncated: false,
                    discarded_source_bytes: 0,
                    malformed_units: 0,
                }),
                advanced: true,
            })
        }
        fn complete_partial(
            &mut self,
            reason: PartialCompletion,
        ) -> Result<RecordCompletion, ReassemblyError> {
            assert_eq!(reason, PartialCompletion::Idle);
            let Some((start, buf)) = self.pending.take() else {
                return Ok(RecordCompletion {
                    frame: None,
                    complete: true,
                });
            };
            Ok(RecordCompletion {
                frame: Some(RecordFrame {
                    body: LineBody::Text(String::from_utf8(buf).unwrap()),
                    body_range: SourceRange {
                        start,
                        end: self.offset,
                    },
                    frame_range: SourceRange {
                        start,
                        end: self.offset,
                    },
                    ending: RecordEnding::Idle,
                    pattern_not_matched: false,
                    fragment: None,
                    continuation: None,
                    truncated: false,
                    discarded_source_bytes: 0,
                    malformed_units: 0,
                }),
                complete: true,
            })
        }
        fn pending_source_start(&self) -> Option<u64> {
            self.pending.as_ref().map(|(start, _)| *start)
        }
        fn retained_capacity(&self) -> usize {
            size_of::<Self>() + self.pending.as_ref().map_or(0, |(_, b)| b.capacity())
        }
    }
    impl FormatReassemblerFactory for DefaultIdleFactory {
        fn profile(&self) -> cp::ReassemblerProfile {
            cp::ReassemblerProfile {
                id: "default-idle-v1".into(),
                config_bytes: Vec::new(),
            }
        }
        fn payload_peak_bytes(&self) -> Result<usize, ReassemblyError> {
            Ok(512)
        }
        fn max_body_bytes(&self) -> usize {
            64
        }
        fn create(
            &self,
            _start: RecordStart,
        ) -> Result<Box<dyn FormatReassembler>, ReassemblyError> {
            Ok(Box::new(DefaultIdleReassembler {
                offset: 0,
                pending: None,
            }))
        }
    }

    let mut s = scheduler_with_timers(
        &[b"ok\ntail"],
        64,
        32,
        1,
        1,
        FramingConfig::reassembler(Arc::new(DefaultIdleFactory)).unwrap(),
        Duration::from_millis(200),
        Duration::from_millis(50),
    );
    let t0 = Instant::now();
    let clock = attach_clock(&mut s, t0);
    let mut sink = batcher(&s, Rc::clone(&clock), 1024, FileMetadata::None);
    while s.deadlines.is_empty() {
        let turn = s.turn(t0, permission(), &mut sink, Waker::noop(), || false);
        assert!(
            matches!(turn.reason, Reason::Progress | Reason::Eof),
            "{turn:?}"
        );
    }
    assert!(sink.builder.retained().is_none());

    let due = t0 + Duration::from_millis(50);
    clock.set(due);
    let turn = s.turn(due, permission(), &mut sink, Waker::noop(), || false);
    assert!(matches!(turn.reason, Reason::Eof), "{turn:?}");
    assert!(sink.builder.retained().is_none());
    assert_eq!(s.slots, 0);

    sink.builder.seal().unwrap();
    let sealed = sink.builder.retained().expect("both records in one batch");
    assert_eq!(sealed.record_count, 2);
    assert_eq!(sealed.progress[0].new_committed_offset, 7);
}

/// Scenario: A FormatReassembler is wired through Config::compile_with_reassembler into Scheduler::from_inputs, resumed with Clean and Continuation states, and exercised with factory/slot/accounting errors.
/// Guarantees: from_inputs matches the compiled partial_state_floor_bytes and invokes the reassembler factory, record_start preserves NewStream/ResumeAt/Continuation, bad config or create errors yield Fault::Configuration, and oversized retained_capacity yields Fault::Accounting.
#[test]
fn reassembler_from_inputs_resume_and_fault_mapping() {
    use super::super::{
        config::Config,
        framer::PartialCompletion,
        identity::{
            decision::{Anchor, Decision},
            lease::LeaseRegistry,
        },
        multiline::{RecordCompletion, RecordStart, RecordStep},
        reassembly::{
            FormatReassembler, FormatReassemblerFactory, ReassemblerConfig, ReassemblyError,
            ReassemblyFailure, StubFactory,
        },
    };
    use std::sync::{Arc, Mutex};

    #[derive(Debug)]
    struct RecordingFactory {
        lookahead: usize,
        // Single-threaded test factory; Mutex satisfies the Send + Sync trait bound.
        starts: Arc<Mutex<Vec<RecordStart>>>,
    }
    struct ConsumingReassembler;
    impl FormatReassembler for ConsumingReassembler {
        fn next(&mut self, _offset: u64, input: &[u8]) -> Result<RecordStep, ReassemblyFailure> {
            Ok(RecordStep {
                consumed: input.len(),
                frame: None,
                advanced: !input.is_empty(),
            })
        }
        fn complete_partial(
            &mut self,
            _reason: PartialCompletion,
        ) -> Result<RecordCompletion, ReassemblyError> {
            Ok(RecordCompletion {
                frame: None,
                complete: true,
            })
        }
        fn pending_source_start(&self) -> Option<u64> {
            None
        }
        fn retained_capacity(&self) -> usize {
            size_of::<Self>()
        }
    }
    impl FormatReassemblerFactory for RecordingFactory {
        fn profile(&self) -> cp::ReassemblerProfile {
            cp::ReassemblerProfile {
                id: "record-v1".into(),
                config_bytes: Vec::new(),
            }
        }
        fn payload_peak_bytes(&self) -> Result<usize, ReassemblyError> {
            Ok(512)
        }
        fn lookahead_bytes(&self) -> usize {
            self.lookahead
        }
        fn max_body_bytes(&self) -> usize {
            64
        }
        fn create(
            &self,
            start: RecordStart,
        ) -> Result<Box<dyn FormatReassembler>, ReassemblyError> {
            self.starts.lock().unwrap().push(start);
            Ok(Box::new(ConsumingReassembler))
        }
    }

    // 1. compile_with_reassembler -> Scheduler::from_inputs floor match and execution.
    let starts = Arc::new(Mutex::new(Vec::new()));
    let make_cfg = |budget| {
        let mut cfg = Config {
            include: vec!["/logs/*.log".into()],
            ..Config::default()
        };
        if let Some(budget) = budget {
            cfg.limits.max_partial_state_bytes = budget;
        }
        cfg.compile_with_reassembler(
            "g",
            "p",
            "filelog",
            std::path::Path::new("/"),
            Some(Arc::new(RecordingFactory {
                lookahead: 96,
                starts: Arc::clone(&starts),
            })),
        )
    };
    let floor = make_cfg(None)
        .unwrap()
        .inputs()
        .resources()
        .partial_state_floor_bytes;
    assert_eq!(
        make_cfg(Some(floor - 1)).unwrap_err().setting,
        "limits.max_partial_state_bytes"
    );
    let compiled = make_cfg(Some(floor)).unwrap();
    let io = scheduler(&[b"abc"], 8, 8, 1, 1, FramingConfig::Line(line())).io;
    let mut s = Scheduler::from_inputs(
        io,
        compiled.inputs(),
        8,
        Arc::new(ProbeBudget::default()),
        Instant::now(),
    )
    .unwrap();
    assert_eq!(s.slot_bytes as u64, floor);
    assert_eq!(s.limits.partial_bytes / s.slot_bytes, 1);
    let registry = Arc::new(LeaseRegistry::default());
    let owner = registry.owner("from-inputs", 1).unwrap();
    let seed = ReaderSeed {
        decision: Decision::Register {
            anchor: Anchor::Beginning,
            superseded: None,
            reset: false,
        },
        file_id: cp::FileId::from_bytes([1; 16]),
        epoch: 1,
        offset: 0,
        resume: cp::FramingResume::Clean,
        frontier: cp::CommittedFrontierWindow::empty(),
        fingerprint: Vec::new(),
        lease: owner.acquire(s.io.files[0].locator).unwrap(),
    };
    let _ = s.admit(seed).unwrap();
    let mut sink = Sink::default();
    let _ = tick(&mut s, &mut sink, Instant::now());
    assert_eq!(starts.lock().unwrap().len(), 1);
    assert!(matches!(starts.lock().unwrap()[0], RecordStart::NewStream));

    // 2. record_start mapping for NewStream, ResumeAt, and Continuation.
    starts.lock().unwrap().clear();
    let rec_cfg = FramingConfig::reassembler(Arc::new(RecordingFactory {
        lookahead: 16,
        starts: Arc::clone(&starts),
    }))
    .unwrap();
    let p_new = rec_cfg
        .create(0, true, &Window::empty(), cp::FramingResume::Clean)
        .unwrap();
    assert_eq!(p_new.history_end, 0);
    assert!(!p_new.continuing);
    let p_resume = rec_cfg
        .create(42, false, &Window::empty(), cp::FramingResume::Clean)
        .unwrap();
    assert_eq!(p_resume.history_end, 42);
    assert!(!p_resume.continuing);
    let p_cont = rec_cfg
        .create(
            80,
            false,
            &Window::empty(),
            cp::FramingResume::Continuation {
                record_start_offset: 10,
                record_end_offset: 120,
                next_fragment_index: 2,
            },
        )
        .unwrap();
    assert_eq!(p_cont.history_end, 80);
    assert!(p_cont.continuing);
    let recorded = starts.lock().unwrap();
    assert!(matches!(recorded[0], RecordStart::NewStream));
    assert!(matches!(recorded[1], RecordStart::ResumeAt(42)));
    assert!(matches!(
        recorded[2],
        RecordStart::Continuation {
            offset: 80,
            continuation
        } if continuation.record_start_offset == 10
            && continuation.record_end_offset == 120
            && continuation.next_fragment_index == 2
    ));

    // 3. payload_peak_bytes error and slot_bytes overflow map to Fault::Configuration.
    assert!(matches!(
        FramingConfig::reassembler(Arc::new(StubFactory {
            peak_bytes: Err(ReassemblyError::InvalidConfig),
            ..StubFactory::new(64)
        })),
        Err(Fault::Configuration)
    ));
    for (peak, lookahead) in [(usize::MAX, 0), (512, usize::MAX)] {
        let cfg = FramingConfig::Reassembler(ReassemblerConfig {
            factory: Arc::new(StubFactory::new(64)),
            payload_peak_bytes: peak,
            lookahead_bytes: lookahead,
            can_fail_on_idle_completion: false,
        });
        assert!(matches!(cfg.slot_bytes(64), Err(Fault::Configuration)));
        let io = scheduler(&[b""], 8, 4, 1, 1, FramingConfig::Line(line())).io;
        let limits = Limits {
            readers: 1,
            descriptors: 1,
            read_bytes: 64,
            steps: 4,
            partial_bytes: 4096,
            eof_interval: Duration::from_millis(10),
            force_flush_period: Duration::ZERO,
        };
        assert!(matches!(
            Scheduler::new(
                io,
                limits,
                cfg,
                Arc::new(ProbeBudget::default()),
                Instant::now()
            ),
            Err(Fault::Configuration)
        ));
    }

    // 4. factory.create error maps to Fault::Configuration.
    let fail_cfg = FramingConfig::reassembler(Arc::new(StubFactory {
        fail_create: true,
        ..StubFactory::new(64)
    }))
    .unwrap();
    let mut sf = scheduler(&[b"x"], 16, 8, 1, 1, fail_cfg);
    let mut saw_cfg_fault = false;
    for _ in 0..8 {
        let t = sf.turn(
            Instant::now(),
            permission(),
            &mut sink,
            Waker::noop(),
            || false,
        );
        if matches!(t.reason, Reason::Terminal(Fault::Configuration)) {
            saw_cfg_fault = true;
            break;
        }
        assert!(matches!(t.reason, Reason::Progress), "{t:?}");
    }
    assert!(saw_cfg_fault);

    // 5. retained_capacity exceeding slot_bytes or overflowing yields Fault::Accounting.
    #[derive(Debug)]
    struct HeavyFactory(usize);
    struct HeavyReassembler(usize);
    impl FormatReassembler for HeavyReassembler {
        fn next(&mut self, _offset: u64, input: &[u8]) -> Result<RecordStep, ReassemblyFailure> {
            Ok(RecordStep {
                consumed: input.len(),
                frame: None,
                advanced: !input.is_empty(),
            })
        }
        fn complete_partial(
            &mut self,
            _reason: PartialCompletion,
        ) -> Result<RecordCompletion, ReassemblyError> {
            Ok(RecordCompletion {
                frame: None,
                complete: true,
            })
        }
        fn pending_source_start(&self) -> Option<u64> {
            Some(0)
        }
        fn retained_capacity(&self) -> usize {
            self.0
        }
    }
    impl FormatReassemblerFactory for HeavyFactory {
        fn profile(&self) -> cp::ReassemblerProfile {
            cp::ReassemblerProfile {
                id: "heavy-v1".into(),
                config_bytes: Vec::new(),
            }
        }
        fn payload_peak_bytes(&self) -> Result<usize, ReassemblyError> {
            Ok(256)
        }
        fn max_body_bytes(&self) -> usize {
            64
        }
        fn create(
            &self,
            _start: RecordStart,
        ) -> Result<Box<dyn FormatReassembler>, ReassemblyError> {
            Ok(Box::new(HeavyReassembler(self.0)))
        }
    }
    for reported in [10_000, isize::MAX as usize] {
        let mut sh = scheduler(
            &[b"x"],
            16,
            8,
            1,
            1,
            FramingConfig::reassembler(Arc::new(HeavyFactory(reported))).unwrap(),
        );
        let mut saw_accounting = false;
        for _ in 0..8 {
            let t = sh.turn(
                Instant::now(),
                permission(),
                &mut sink,
                Waker::noop(),
                || false,
            );
            if matches!(t.reason, Reason::Terminal(Fault::Accounting)) {
                saw_accounting = true;
                break;
            }
            assert!(matches!(t.reason, Reason::Progress), "{t:?}");
        }
        assert!(saw_accounting, "reported={reported}");
    }
}

/// Scenario: A FormatReassembler returns Err(ReassemblyFailure) from next(), emits with non-zero lookahead_bytes behind history_end (and beyond history_limit), drains buffered frames with consumed=0/advanced=true, and completes idle state across multiple complete_partial steps.
/// Guarantees: Partial consumption is preserved on next() errors, lookahead retains exact 64-byte frontier windows while out-of-window frames fail with Fault::Accounting, zero-consumption drains keep offset/input intact, and multi-step idle completion emits all frames and releases the slot only after complete=true.
#[test]
fn reassembler_error_lookahead_and_drain_paths() {
    use super::super::{
        decoder::SourceRange,
        framer::{LineBody, PartialCompletion},
        multiline::{RecordCompletion, RecordEnding, RecordFrame, RecordStart, RecordStep},
        reassembly::{
            FormatReassembler, FormatReassemblerFactory, ReassemblyError, ReassemblyFailure,
        },
    };
    use std::sync::Arc;

    // 1. next() returning Err(ReassemblyFailure) for consumed=0 and partial consumed.
    #[derive(Debug)]
    struct ErrFactory(usize);
    struct ErrReassembler(usize);
    impl FormatReassembler for ErrReassembler {
        fn next(&mut self, _offset: u64, _input: &[u8]) -> Result<RecordStep, ReassemblyFailure> {
            Err(ReassemblyFailure {
                consumed: self.0,
                error: ReassemblyError::Format("bad frame".into()),
            })
        }
        fn complete_partial(
            &mut self,
            _reason: PartialCompletion,
        ) -> Result<RecordCompletion, ReassemblyError> {
            Ok(RecordCompletion {
                frame: None,
                complete: true,
            })
        }
        fn pending_source_start(&self) -> Option<u64> {
            None
        }
        fn retained_capacity(&self) -> usize {
            size_of::<Self>()
        }
    }
    impl FormatReassemblerFactory for ErrFactory {
        fn profile(&self) -> cp::ReassemblerProfile {
            cp::ReassemblerProfile {
                id: "err-v1".into(),
                config_bytes: Vec::new(),
            }
        }
        fn payload_peak_bytes(&self) -> Result<usize, ReassemblyError> {
            Ok(256)
        }
        fn max_body_bytes(&self) -> usize {
            64
        }
        fn create(
            &self,
            _start: RecordStart,
        ) -> Result<Box<dyn FormatReassembler>, ReassemblyError> {
            Ok(Box::new(ErrReassembler(self.0)))
        }
    }
    for k in [0usize, 3] {
        let mut s = scheduler(
            &[b"abcdef"],
            16,
            8,
            1,
            1,
            FramingConfig::reassembler(Arc::new(ErrFactory(k))).unwrap(),
        );
        let mut sink = Sink::default();
        let mut failed = None;
        for _ in 0..8 {
            let t = tick(&mut s, &mut sink, Instant::now());
            if matches!(
                t.reason,
                Reason::Framing(FramingFailure::Reassembler(ReassemblyError::Format(_)))
            ) {
                failed = Some(t.reason);
                break;
            }
        }
        assert!(failed.is_some(), "k={k}");
        assert!(sink.frames.is_empty());
        let partial = s.readers[0].as_ref().unwrap().partial.as_ref().unwrap();
        assert_eq!(partial.history_end, k as u64);
        assert_eq!(&partial.input[partial.cursor..], &b"abcdef"[k..]);
    }

    // 2. lookahead_bytes > 0 frontier lookup (behind=120 > 136-64=72) and out-of-window fault.
    #[derive(Debug)]
    struct LookaheadFactory(usize);
    struct LookaheadReassembler {
        buffered: usize,
        emitted: bool,
    }
    impl FormatReassembler for LookaheadReassembler {
        fn next(&mut self, _offset: u64, input: &[u8]) -> Result<RecordStep, ReassemblyFailure> {
            if !input.is_empty() {
                self.buffered += input.len();
                return Ok(RecordStep {
                    consumed: input.len(),
                    frame: None,
                    advanced: true,
                });
            }
            if !self.emitted && self.buffered >= 200 {
                self.emitted = true;
                return Ok(RecordStep {
                    consumed: 0,
                    frame: Some(RecordFrame {
                        body: LineBody::Text("ok".into()),
                        body_range: SourceRange { start: 0, end: 80 },
                        frame_range: SourceRange { start: 0, end: 80 },
                        ending: RecordEnding::FormatComplete,
                        pattern_not_matched: false,
                        fragment: None,
                        continuation: None,
                        truncated: false,
                        discarded_source_bytes: 0,
                        malformed_units: 0,
                    }),
                    advanced: true,
                });
            }
            Ok(RecordStep {
                consumed: 0,
                frame: None,
                advanced: false,
            })
        }
        fn complete_partial(
            &mut self,
            _reason: PartialCompletion,
        ) -> Result<RecordCompletion, ReassemblyError> {
            Ok(RecordCompletion {
                frame: None,
                complete: true,
            })
        }
        fn pending_source_start(&self) -> Option<u64> {
            if self.emitted { Some(80) } else { Some(0) }
        }
        fn retained_capacity(&self) -> usize {
            size_of::<Self>()
        }
    }
    impl FormatReassemblerFactory for LookaheadFactory {
        fn profile(&self) -> cp::ReassemblerProfile {
            cp::ReassemblerProfile {
                id: "lookahead-v1".into(),
                config_bytes: Vec::new(),
            }
        }
        fn payload_peak_bytes(&self) -> Result<usize, ReassemblyError> {
            Ok(512)
        }
        fn lookahead_bytes(&self) -> usize {
            self.0
        }
        fn max_body_bytes(&self) -> usize {
            64
        }
        fn create(
            &self,
            _start: RecordStart,
        ) -> Result<Box<dyn FormatReassembler>, ReassemblyError> {
            Ok(Box::new(LookaheadReassembler {
                buffered: 0,
                emitted: false,
            }))
        }
    }
    let data: Vec<u8> = (0..200u8).map(|i| b'a' + (i % 26)).collect();
    let mut sl = scheduler(
        &[&data],
        256,
        32,
        1,
        1,
        FramingConfig::reassembler(Arc::new(LookaheadFactory(128))).unwrap(),
    );
    let mut sink = Sink::default();
    frames(&mut sl, &mut sink, 1, Instant::now());
    assert_eq!(sink.frames[0].frontier.bytes(), &data[16..80]);

    let mut sl_short = scheduler(
        &[&data],
        256,
        32,
        1,
        1,
        FramingConfig::reassembler(Arc::new(LookaheadFactory(0))).unwrap(),
    );
    let mut saw_accounting = false;
    for _ in 0..8 {
        let t = sl_short.turn(
            Instant::now(),
            permission(),
            &mut sink,
            Waker::noop(),
            || false,
        );
        if matches!(t.reason, Reason::Terminal(Fault::Accounting)) {
            saw_accounting = true;
            break;
        }
        assert!(matches!(t.reason, Reason::Progress), "{t:?}");
    }
    assert!(saw_accounting);

    // 3. Zero-consumption next() drain and 4. multi-step complete_partial(Idle) drain.
    #[derive(Debug)]
    struct DrainFactory;
    struct DrainReassembler {
        phase: u8,
        idle_step: u8,
    }
    impl FormatReassembler for DrainReassembler {
        fn next(&mut self, offset: u64, input: &[u8]) -> Result<RecordStep, ReassemblyFailure> {
            self.phase += 1;
            match self.phase {
                1 => {
                    assert_eq!((offset, input), (0, b"ab\ncd\n".as_slice()));
                    Ok(RecordStep {
                        consumed: 3,
                        frame: None,
                        advanced: true,
                    })
                }
                2 => {
                    assert_eq!((offset, input), (3, b"cd\n".as_slice()));
                    Ok(RecordStep {
                        consumed: 0,
                        frame: Some(RecordFrame {
                            body: LineBody::Text("ab".into()),
                            body_range: SourceRange { start: 0, end: 2 },
                            frame_range: SourceRange { start: 0, end: 3 },
                            ending: RecordEnding::FormatComplete,
                            pattern_not_matched: false,
                            fragment: None,
                            continuation: None,
                            truncated: false,
                            discarded_source_bytes: 0,
                            malformed_units: 0,
                        }),
                        advanced: true,
                    })
                }
                3 => {
                    assert_eq!((offset, input), (3, b"cd\n".as_slice()));
                    Ok(RecordStep {
                        consumed: 3,
                        frame: None,
                        advanced: true,
                    })
                }
                _ => {
                    assert!(input.is_empty());
                    Ok(RecordStep {
                        consumed: 0,
                        frame: None,
                        advanced: false,
                    })
                }
            }
        }
        fn complete_partial(
            &mut self,
            reason: PartialCompletion,
        ) -> Result<RecordCompletion, ReassemblyError> {
            assert_eq!(reason, PartialCompletion::Idle);
            self.idle_step += 1;
            match self.idle_step {
                1 => Ok(RecordCompletion {
                    frame: Some(RecordFrame {
                        body: LineBody::Text("c".into()),
                        body_range: SourceRange { start: 3, end: 4 },
                        frame_range: SourceRange { start: 3, end: 4 },
                        ending: RecordEnding::Idle,
                        pattern_not_matched: false,
                        fragment: None,
                        continuation: None,
                        truncated: false,
                        discarded_source_bytes: 0,
                        malformed_units: 0,
                    }),
                    complete: false,
                }),
                _ => Ok(RecordCompletion {
                    frame: Some(RecordFrame {
                        body: LineBody::Text("d\n".into()),
                        body_range: SourceRange { start: 4, end: 6 },
                        frame_range: SourceRange { start: 4, end: 6 },
                        ending: RecordEnding::Idle,
                        pattern_not_matched: false,
                        fragment: None,
                        continuation: None,
                        truncated: false,
                        discarded_source_bytes: 0,
                        malformed_units: 0,
                    }),
                    complete: true,
                }),
            }
        }
        fn pending_source_start(&self) -> Option<u64> {
            if self.idle_step >= 2 { None } else { Some(3) }
        }
        fn retained_capacity(&self) -> usize {
            size_of::<Self>()
        }
    }
    impl FormatReassemblerFactory for DrainFactory {
        fn profile(&self) -> cp::ReassemblerProfile {
            cp::ReassemblerProfile {
                id: "drain-v1".into(),
                config_bytes: Vec::new(),
            }
        }
        fn payload_peak_bytes(&self) -> Result<usize, ReassemblyError> {
            Ok(512)
        }
        fn max_body_bytes(&self) -> usize {
            64
        }
        fn create(
            &self,
            _start: RecordStart,
        ) -> Result<Box<dyn FormatReassembler>, ReassemblyError> {
            Ok(Box::new(DrainReassembler {
                phase: 0,
                idle_step: 0,
            }))
        }
    }
    let t0 = Instant::now();
    let mut sd = scheduler_with_timers(
        &[b"ab\ncd\n"],
        64,
        32,
        1,
        1,
        FramingConfig::reassembler(Arc::new(DrainFactory)).unwrap(),
        Duration::from_millis(200),
        Duration::from_millis(50),
    );
    let clock = attach_clock(&mut sd, t0);
    let mut sink = Sink::default();
    while sd.deadlines.is_empty() {
        let t = tick(&mut sd, &mut sink, t0);
        assert!(matches!(t.reason, Reason::Progress | Reason::Eof), "{t:?}");
    }
    assert_eq!(sink.frames.len(), 1);
    assert_eq!(body(&sink.frames[0]), b"ab");
    assert_eq!(sd.slots, 1);

    // Pause right after the first idle-completion frame (complete=false) to verify the slot stays held.
    let due = t0 + Duration::from_millis(50);
    clock.set(due);
    sink.stop_at = Some(2);
    let paused = tick(&mut sd, &mut sink, due);
    assert!(matches!(paused.reason, Reason::Paused), "{paused:?}");
    assert_eq!(sink.frames.len(), 2);
    assert_eq!(body(&sink.frames[1]), b"c");
    assert_eq!(sd.slots, 1);

    sink.stop_at = None;
    sink.blocked = false;
    sd.resume_sink();
    let t = tick(&mut sd, &mut sink, due);
    assert!(matches!(t.reason, Reason::Eof), "{t:?}");
    assert_eq!(sink.frames.len(), 3);
    assert_eq!(body(&sink.frames[2]), b"d\n");
    assert_eq!(sd.slots, 0);
}
