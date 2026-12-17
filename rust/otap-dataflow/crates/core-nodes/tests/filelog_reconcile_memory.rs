// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Isolated reconciliation heap measurements without filesystem or background work.
#[cfg(target_os = "linux")]
#[path = "support/allocation.rs"]
mod allocation;

fn main() {
    #[cfg(target_os = "linux")]
    allocation::run(
        "worst_case_tracked_path_storage_is_charged",
        linux::worst_case_tracked_path_storage_is_charged,
    );
}

#[cfg(target_os = "linux")]
mod linux {
    use super::allocation;

    use otel_arrow_dfe_core_nodes::receivers::filelog_receiver::{
        discovery::{Observation, ScanCompletion, reconcile::*},
        source::FileLocator,
    };
    use std::{path::PathBuf, time::Duration};

    #[global_allocator]
    static ALLOC: dhat::Alloc = dhat::Alloc;

    fn path(inode: u64, prefix: char, bytes: usize) -> PathBuf {
        let mut value = format!("/{prefix}/{inode:05}/");
        while value.len() + 201 < bytes - 2 {
            value.push_str(&"x".repeat(200));
            value.push('/');
        }
        value.push_str(&"x".repeat(bytes - 2 - value.len()));
        value.push_str("/f");
        assert_eq!(value.len(), bytes);
        value.into()
    }

    const N: usize = 10_000;
    const L: usize = 4096;
    const F: usize = 1000;
    const O: usize = 512;

    fn file(id: u64, binding: Option<PathBuf>) -> TrackedFile {
        TrackedFile {
            id: TrackedId(id),
            locator: FileLocator {
                device: 1,
                inode: id,
            },
            binding,
            role: BindingRole::Live,
            active: true,
            resident: true,
        }
    }

    fn observation(id: u64, name: char, bytes: usize, prefix: usize) -> Observation {
        Observation {
            path: path(id, name, bytes),
            locator: Some(FileLocator {
                device: 1,
                inode: id,
            }),
            size: Some(prefix as u64),
            modified: None,
            fingerprint: vec![42; prefix],
            reason: None,
            errno: None,
        }
    }

    fn finish(r: &mut Reconciler, generation: u64, count: usize, complete: bool) {
        let summary = r
            .finish(
                ScanCompletion {
                    generation,
                    complete,
                    cancelled: false,
                    observations: count as u64,
                },
                Duration::ZERO,
                |_| {},
            )
            .expect("finish the active scan");
        assert_eq!(summary.complete, complete);
    }

    struct Sample {
        name: &'static str,
        live: usize,
        peak: usize,
        retained: usize,
        allowance: usize,
    }

    fn sample(name: &'static str, r: &Reconciler, limits: ReconcileLimits) -> Sample {
        let stats = dhat::HeapStats::get();
        let retained = r.retained_bytes();
        let allowance =
            usize::try_from(limits.storage_bound().expect("representable storage bound"))
                .expect("storage bound fits the target");
        assert!(
            stats.curr_bytes <= retained,
            "{name}: live exceeds retained estimate"
        );
        assert!(
            retained <= allowance && stats.max_bytes <= allowance,
            "{name}: exceeds admission"
        );
        Sample {
            name,
            live: stats.curr_bytes,
            peak: stats.max_bytes,
            retained,
            allowance,
        }
    }

    // One profiler per workload so the alias peak cannot mask short-path or candidate peaks.
    fn measure<const S: usize>(
        label: &str,
        limits: ReconcileLimits,
        run: impl FnOnce(&mut Reconciler) -> [Sample; S],
    ) {
        let profiler = allocation::profiler("filelog_reconcile_memory", label);
        let mut r = Reconciler::new(limits).expect("admit fixture limits");
        let samples = run(&mut r);
        drop(r);
        assert_eq!(dhat::HeapStats::get().curr_bytes, 0);
        drop(profiler);
        use std::io::Write;
        for s in samples {
            writeln!(
                std::io::stdout().lock(),
                "{} live={} peak={} retained={} allowance={}",
                s.name,
                s.live,
                s.peak,
                s.retained,
                s.allowance
            )
            .expect("write heap measurement");
        }
    }

    fn long_aliases() {
        let limits = ReconcileLimits {
            tracked: N,
            pending: 1,
            offers: 1,
            path_bytes: L,
            fingerprint_bytes: 16,
        };
        let files: Vec<_> = (1..=N as u64)
            .map(|id| file(id, Some(path(id, 'm', L - 1))))
            .collect();
        let aliases: Vec<_> = (1..=N as u64)
            .map(|id| {
                (
                    observation(id, 'z', L - 2, 16),
                    observation(id, 'a', L - 1, 16),
                )
            })
            .collect();
        measure("long-aliases", limits, |r| {
            for f in files {
                r.track(f).expect("track long binding");
            }
            for generation in 1..=2 {
                r.begin(generation, Duration::ZERO, generation)
                    .expect("begin alias pass");
                for (small, large) in &aliases {
                    r.observe(generation, small, Duration::ZERO, |_| {})
                        .expect("observe first alias");
                    r.observe(generation, large, Duration::ZERO, |_| {})
                        .expect("observe growing alias");
                }
                finish(r, generation, 2 * N, true);
            }
            assert_eq!(r.stats(Duration::ZERO).tracked, N);
            let full = sample("long-aliases", r, limits);
            for (_, alias) in &aliases {
                let id = TrackedId(alias.locator.expect("fixture locator").inode);
                assert!(
                    r.rebind(2, id, |p| p == alias.path)
                        .expect("publish validated alias")
                );
                assert_eq!(
                    r.tracked(id).expect("retained identity").binding.as_ref(),
                    Some(&alias.path)
                );
            }
            let rebound = sample("rebind", r, limits);
            assert!(rebound.peak <= full.live + L + 16);
            [full, rebound]
        });
    }

    fn short_churn(with_paths: bool) {
        let limits = ReconcileLimits {
            tracked: N,
            pending: 1,
            offers: 1,
            path_bytes: if with_paths { 32 } else { 3 },
            fingerprint_bytes: 16,
        };
        let files: Vec<_> = (1..=5 * N as u64)
            .map(|id| file(id, with_paths.then(|| format!("/d{id:08}/f").into())))
            .collect();
        measure(
            if with_paths {
                "short-paths"
            } else {
                "locators"
            },
            limits,
            |r| {
                let mut files = files.into_iter();
                for f in files.by_ref().take(N) {
                    r.track(f).expect("fill tracked slots");
                }
                let before = r.retained_bytes();
                for (id, f) in (1..).zip(files) {
                    drop(r.untrack(TrackedId(id)).expect("remove oldest identity"));
                    r.track(f).expect("reuse tracked slot");
                }
                assert_eq!(r.retained_bytes(), before);
                assert_eq!(r.stats(Duration::ZERO).tracked, N);
                [sample(
                    if with_paths {
                        "populated-index-churn"
                    } else {
                        "locator-churn"
                    },
                    r,
                    limits,
                )]
            },
        );
    }

    fn candidates() {
        let limits = ReconcileLimits {
            tracked: N,
            pending: N,
            offers: O,
            path_bytes: L,
            fingerprint_bytes: F,
        };
        let inputs: Vec<_> = (1..=(N + 2 * O) as u64)
            .map(|id| {
                (
                    observation(id, 'z', L - 2, F - 1),
                    observation(id, 'a', L - 1, F),
                )
            })
            .collect();
        let mut changes = Vec::with_capacity(O);
        let mut bindings: Vec<_> = inputs
            .iter()
            .map(|(_, large)| Some(large.path.clone()))
            .collect();
        measure("candidates", limits, |r| {
            assert_eq!(r.stats(Duration::ZERO).tracked, 0);
            assert_eq!(r.stats(Duration::ZERO).pending, 0);
            let empty = sample("construction", r, limits);
            r.begin(1, Duration::ZERO, 1).expect("begin pending pass");
            r.observe(1, &inputs[0].0, Duration::ZERO, |_| {})
                .expect("retain first candidate");
            assert_eq!(r.stats(Duration::ZERO).pending, 1);
            let sparse = sample("sparse", r, limits);
            for (small, _) in &inputs[1..N] {
                r.observe(1, small, Duration::ZERO, |_| {})
                    .expect("fill pending slots");
            }
            finish(r, 1, N, true);

            // Only overflow locators are seen in this incomplete pass. Every offered
            // slot must therefore come from the sample while all N old slots survive.
            r.begin(2, Duration::ZERO, 2).expect("begin overflow pass");
            for (small, _) in &inputs[N..] {
                r.observe(2, small, Duration::ZERO, |_| {})
                    .expect("sample overflowing candidate");
            }
            finish(r, 2, 2 * O, false);
            assert_eq!(r.stats(Duration::ZERO).pending, N);
            assert_eq!(
                r.offers()
                    .expect("offers after incomplete pass")
                    .filter(|o| o.candidate.locator.inode > N as u64)
                    .count(),
                O
            );

            r.begin(3, Duration::ZERO, 3).expect("begin refresh pass");
            for (small, large) in &inputs {
                r.observe(3, small, Duration::ZERO, |_| {})
                    .expect("refresh candidate");
                r.observe(3, large, Duration::ZERO, |_| {})
                    .expect("grow candidate buffers");
            }
            finish(r, 3, 2 * inputs.len(), true);
            assert_eq!(r.stats(Duration::ZERO).pending, N);
            assert!(r.stats(Duration::ZERO).overflow_observations >= (4 * O) as u64);
            for offer in r.offers().expect("offers after complete pass") {
                let id = offer.candidate.locator.inode;
                assert_eq!(offer.candidate.fingerprint.len(), F);
                assert_eq!(offer.candidate.path, inputs[id as usize - 1].1.path);
                changes.push(AdmissionChange {
                    token: offer.token,
                    file: file(id, bindings[id as usize - 1].take()),
                    replace_id: None,
                });
            }
            assert_eq!(changes.len(), O);
            let full = sample("full-pending-and-overflow", r, limits);
            // Reserved tracked slots must not hide excess candidate payload growth.
            let slot_payload = (N + O) * 2 * (L + F);
            assert!(
                full.live <= empty.live + slot_payload,
                "candidate payload exceeds its slot allowance"
            );
            assert!(
                r.admit_batch(changes, |borrowed| {
                    assert_eq!(borrowed.len(), O);
                    Ok::<_, ()>(Some(Duration::ZERO))
                })
                .expect("commit selected admissions")
            );
            assert_eq!(r.stats(Duration::ZERO).tracked, O);
            let published = sample("group-publication", r, limits);
            // Unused tracked-path capacity must not conceal excessive preflight scratch.
            assert!(published.peak <= full.live + O * (L + 1024) + 4096 + L + F);
            [empty, sparse, full, published]
        });
    }

    /// Scenario: An isolated Linux test environment exercises reserved capacity, alias growth, churn, overflow and preflight.
    /// Guarantees: Each reached population fits retained and peak storage bounds and releases all component heap.
    pub(super) fn worst_case_tracked_path_storage_is_charged() {
        long_aliases();
        short_churn(false);
        short_churn(true);
        candidates();
    }
}
