// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Synchronous thread-scoped measurements; allocation headers attribute frees to the operation.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    hint::black_box,
    path::Path,
    rc::Rc,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use otel_arrow_dfe_core_nodes::receivers::filelog_receiver::{
    batch::{BatchBuilder, Flow, Frame, Record},
    config::{Config, FileMetadata},
    decoder::SourceRange,
    framer::{LineBody, LineEnding, LineFrame},
    metadata::FileMetadataAttributes,
};
use otel_arrow_dfe_filelog_checkpoint::{AdvisoryPath, CommittedFrontierWindow, FileId};
use otel_arrow_dfe_pdata::encode::record::logs::LogsRecordBatchBuilder;

#[global_allocator]
static ALLOC: ScopedAlloc = ScopedAlloc;
static EVENTS: AtomicUsize = AtomicUsize::new(0);
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static TEST_LOCK: Mutex<()> = Mutex::new(());
thread_local! {
    static MEASURING: Cell<bool> = const { Cell::new(false) };
}

struct ScopedAlloc;

// Only this test's synchronous scopes enable tracking. Headers exclude frees of
// fixtures allocated before the scope and retain attribution after it ends.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for ScopedAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let Ok((allocation, offset)) = Layout::new::<bool>().extend(layout) else {
            return std::ptr::null_mut();
        };
        let ptr = unsafe { System.alloc(allocation.pad_to_align()) };
        if ptr.is_null() {
            return ptr;
        }
        let tracked = MEASURING.try_with(Cell::get).unwrap_or(false);
        unsafe { ptr.cast::<bool>().write(tracked) };
        if tracked {
            let _ = EVENTS.fetch_add(1, Ordering::Relaxed);
            let _ = LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { ptr.add(offset) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let (allocation, offset) = Layout::new::<bool>()
            .extend(layout)
            .expect("allocated layout");
        let base = unsafe { ptr.sub(offset) };
        if unsafe { base.cast::<bool>().read() } {
            let _ = LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.dealloc(base, allocation.pad_to_align()) };
    }
}

struct Measurement;

impl Drop for Measurement {
    fn drop(&mut self) {
        MEASURING.with(|active| active.set(false));
    }
}

fn measure<T>(operation: impl FnOnce() -> T) -> (T, usize) {
    MEASURING.with(|active| {
        assert!(!active.replace(true), "measurement must not nest");
    });
    let scope = Measurement;
    let before = EVENTS.load(Ordering::Relaxed);
    let result = operation();
    let events = EVENTS.load(Ordering::Relaxed) - before;
    drop(scope);
    (result, events)
}

/// Scenario: A worker appends and seals records, then repeatedly seals and releases same-typed batches.
/// Guarantees: Append and seal allocation budgets hold, and omitted-column prefixes do not accumulate retained memory.
#[test]
fn append_and_seal_have_no_per_record_staging_allocations() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
    config.framing.max_line_bytes = 512;
    config.framing.max_record_bytes = 512;
    config.include_file_metadata = FileMetadata::Name;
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
    let metadata = Rc::new(FileMetadataAttributes::project(
        FileMetadata::Name,
        &AdvisoryPath::from_unix_bytes(b"/logs/app.log").unwrap(),
    ));
    let make_record = |row: u64| {
        let start = row * 257;
        let end = start + 257;
        Record {
            file_id: FileId::from_bytes([1; 16]),
            epoch: 1,
            frame: Frame::Line(LineFrame {
                body: LineBody::Text("x".repeat(256)),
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
            frontier: CommittedFrontierWindow::new(end, &[0; 64]).unwrap(),
            observed_time_unix_nano: 123,
            metadata: Rc::clone(&metadata),
        }
    };
    let records: Vec<_> = (0..128).map(make_record).collect();
    let mut records = records.into_iter();
    // Exclude initial Arrow dictionary/buffer creation, not the measured append/seal work.
    for record in records.by_ref().take(64) {
        assert_eq!(builder.offer(record, now).unwrap(), Flow::Continue);
    }
    let (_, appended) = measure(|| {
        for record in records {
            let _ = black_box(builder.offer(black_box(record), now).unwrap());
        }
    });
    assert!(appended < 32, "{appended} append allocations");
    let (_, sealed) = measure(|| builder.seal().unwrap());
    assert!(sealed <= 256, "{sealed} seal allocations");
    assert_eq!(builder.retained().unwrap().record_count, 128);
    assert_eq!(builder.retained().unwrap().progress.len(), 1);
    let (canary, counted) = measure(|| black_box(Box::new(black_box([0; 16]))));
    assert_eq!(counted, 1);
    drop(canary);
    drop(builder);
    assert_eq!(LIVE_BYTES.load(Ordering::Relaxed), 0);

    let (mut builder, _) = measure(|| BatchBuilder::new(&inputs));
    let mut baseline = 0;
    let mut maximum = 0;
    for batch in 0..128 {
        let _ = measure(|| {
            for row in 0..128 {
                let _ = black_box(builder.offer(make_record(row), now).unwrap());
            }
            builder.seal().unwrap();
            let applied = builder.retained().unwrap().progress.clone();
            builder.release_applied(&applied, now).unwrap();
        });
        let live = LIVE_BYTES.load(Ordering::Relaxed);
        if batch == 0 {
            baseline = live;
        }
        maximum = maximum.max(live);
    }
    assert!(
        maximum <= baseline + 1024,
        "released batch memory grew from {baseline} to {maximum} bytes"
    );
    drop(builder);
    assert_eq!(LIVE_BYTES.load(Ordering::Relaxed), 0);
}

/// Scenario: A multi-in-flight builder seals concurrent batches, drops payload on out-of-order Ack, and runs steady-state pipelined cycles with an active open batch.
/// Guarantees: `release_records` immediately frees Arrow payload and provenance bytes before checkpoint release, and pipelined cycles keep live memory bounded and return to zero on drop.
#[test]
fn multi_in_flight_release_records_frees_memory_and_pipelining_stays_bounded() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
    config.framing.max_line_bytes = 512;
    config.framing.max_record_bytes = 512;
    config.batch.max_in_flight = 4;
    config.include_file_metadata = FileMetadata::Name;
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
    let now = Instant::now();
    let metadata = Rc::new(FileMetadataAttributes::project(
        FileMetadata::Name,
        &AdvisoryPath::from_unix_bytes(b"/logs/app.log").unwrap(),
    ));
    let make_record = |row: u64| {
        let start = row * 257;
        let end = start + 257;
        Record {
            file_id: FileId::from_bytes([2; 16]),
            epoch: 1,
            frame: Frame::Line(LineFrame {
                body: LineBody::Text("y".repeat(256)),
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
            frontier: CommittedFrontierWindow::new(end, &[0; 64]).unwrap(),
            observed_time_unix_nano: 123,
            metadata: Rc::clone(&metadata),
        }
    };

    // Warm up one-time process-global lazy allocations (such as hasher/Arrow statics) outside
    // `measure` so standalone execution under `nextest` does not attribute them to `LIVE_BYTES`.
    {
        let mut warmup = BatchBuilder::new(&inputs);
        let _ = warmup.offer(make_record(0), now).unwrap();
        warmup.seal().unwrap();
        let applied = warmup.retained().unwrap().progress.clone();
        warmup.release_applied(&applied, now).unwrap();
    }

    let (mut builder, _) = measure(|| BatchBuilder::new(&inputs));
    let mut next_row = 0u64;
    // Fill two retained batches of 128 records each (~32 KiB body payload per batch).
    for _ in 0..2 {
        let _ = measure(|| {
            for _ in 0..128 {
                let _ = black_box(builder.offer(make_record(next_row), now).unwrap());
                next_row += 1;
            }
            builder.seal().unwrap();
        });
    }
    let before_release = LIVE_BYTES.load(Ordering::Relaxed);
    let ((), release_allocs) = measure(|| builder.release_records(1));
    assert_eq!(
        release_allocs, 0,
        "release_records must clear payload buffers without allocating"
    );
    let after_release = LIVE_BYTES.load(Ordering::Relaxed);
    assert!(
        before_release.saturating_sub(after_release) >= 32 * 1024,
        "expected release_records to free >= 32 KiB immediately, dropped from {before_release} to {after_release}"
    );
    for _ in 0..2 {
        let applied = builder.retained().unwrap().progress.clone();
        let _ = measure(|| builder.release_applied(&applied, now).unwrap());
    }

    // Prime a 2-in-flight pipeline with an active open batch and run 64 steady-state cycles.
    let mut baseline = 0;
    let mut maximum = 0;
    for cycle in 0..64 {
        let _ = measure(|| {
            for _ in 0..64 {
                let _ = black_box(builder.offer(make_record(next_row), now).unwrap());
                next_row += 1;
            }
            if builder.retained_len() >= 2 {
                // Release oldest while an open batch (count == 64) is populated.
                builder.release_records(0);
                let applied = builder.retained().unwrap().progress.clone();
                builder.release_applied(&applied, now).unwrap();
            }
            for _ in 0..64 {
                let _ = black_box(builder.offer(make_record(next_row), now).unwrap());
                next_row += 1;
            }
            builder.seal().unwrap();
        });
        let live = LIVE_BYTES.load(Ordering::Relaxed);
        if cycle == 3 {
            baseline = live;
        } else if cycle > 3 {
            maximum = maximum.max(live);
        }
    }
    assert!(
        maximum <= baseline + 4096,
        "pipelined batch memory grew from {baseline} to {maximum} bytes"
    );
    while let Some(batch) = builder.retained() {
        let applied = batch.progress.clone();
        builder.release_applied(&applied, now).unwrap();
    }
    drop(builder);
    assert_eq!(LIVE_BYTES.load(Ordering::Relaxed), 0);
}

/// Scenario: Equal batches of distinct messages follow a repetitive batch and then a batch of the same cardinality.
/// Guarantees: Sizing the dictionary from the previous batch removes growth allocations and adds no per-record allocations.
#[test]
fn repeated_cardinality_avoids_dictionary_growth_allocations() {
    const ROWS: u64 = 4096;
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
    config.batch.max_records = ROWS;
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
    let now = Instant::now();
    let metadata = Rc::new(FileMetadataAttributes::default());
    let mut builder = BatchBuilder::new(&inputs);
    let mut run = |distinct: u64| {
        let records: Vec<_> = (0..ROWS)
            .map(|row| {
                let (start, end) = (row * 65, row * 65 + 65);
                Record {
                    file_id: FileId::from_bytes([3; 16]),
                    epoch: 1,
                    frame: Frame::Line(LineFrame {
                        body: LineBody::Text(format!("{:064}", row % distinct)),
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
                    frontier: CommittedFrontierWindow::new(end, &[0; 64]).unwrap(),
                    observed_time_unix_nano: 123,
                    metadata: Rc::clone(&metadata),
                }
            })
            .collect();
        let ((), events) = measure(|| {
            for record in records {
                let _ = black_box(builder.offer(record, now).unwrap());
            }
        });
        let batch = builder.retained().expect("full batch seals");
        assert_eq!(batch.record_count as u64, ROWS);
        let applied = batch.progress.clone();
        builder.release_applied(&applied, now).unwrap();
        events
    };
    // The first batches also grow provenance buffers that later batches recycle.
    let _ = run(ROWS);
    let _ = run(1);
    let unsized_events = run(ROWS);
    let sized_events = run(ROWS);
    assert!(
        sized_events < unsized_events,
        "{sized_events} allocations with a matching previous batch, {unsized_events} without"
    );
    assert!(sized_events < 512, "{sized_events} allocations");
}

/// Scenario: A builder that finished a default-sized batch of 1,024 distinct bodies is reset, then builds the same batch again.
/// Guarantees: Resetting and refilling allocate exactly as often as replacing the builder with a new one.
#[test]
fn default_sized_reset_allocates_like_a_new_builder() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bodies: Vec<_> = (0..1024).map(|row| format!("{row:064}")).collect();
    let fill = |logs: &mut LogsRecordBatchBuilder| {
        for body in &bodies {
            logs.append_time_unix_nano(0);
            logs.append_observed_time_unix_nano(0);
            logs.body.append_str(body.as_bytes());
        }
        logs.resource.append_id_n(0, bodies.len());
        logs.scope.append_id_n(0, bodies.len());
        black_box(logs.finish().unwrap())
    };
    let mut logs = LogsRecordBatchBuilder::new();
    let _ = fill(&mut logs);
    let ((), replaced) = measure(|| logs = LogsRecordBatchBuilder::new());
    let (_, refilled) = measure(|| fill(&mut logs));

    let ((), reset) = measure(|| logs.reset_for_next_batch());
    assert_eq!(reset, replaced);
    let (_, refilled_after_reset) = measure(|| fill(&mut logs));
    assert_eq!(refilled_after_reset, refilled);
}
