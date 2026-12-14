// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Allocation budget for the standalone UTF-8 line scheduler on Linux.
#[cfg(target_os = "linux")]
#[path = "support/allocation.rs"]
mod allocation;
fn main() {
    #[cfg(target_os = "linux")]
    linux::run();
}

#[cfg(target_os = "linux")]
mod linux {
    use super::allocation;
    use otel_arrow_dfe_core_nodes::receivers::filelog_receiver::{
        allocation_test_reader, framer::LineBody,
    };

    #[global_allocator]
    static ALLOC: dhat::Alloc = dhat::Alloc;

    pub(super) fn run() {
        allocation::run_many(&[
            (
                "one_owned_body_per_short_record",
                one_owned_body_per_short_record,
            ),
            (
                "one_owned_body_per_utf8_record",
                one_owned_body_per_utf8_record,
            ),
        ]);
    }

    /// Scenario: A warmed standalone UTF-8 reader emits equal-length lines under PreserveRaw.
    /// Guarantees: Each line allocates only its owned text body; a later malformed record retains its original bytes.
    fn one_owned_body_per_short_record() {
        let _profiler = allocation::profiler("filelog_shadow_allocations", "short_lines");
        let mut read = allocation_test_reader();
        let mut input = [b'x'; 128];
        input[127] = b'\n';
        drop(read(&input));
        let before = dhat::HeapStats::get();
        for i in 1..=4096 {
            let frame = read(std::hint::black_box(&input));
            assert!(matches!(&frame.body, LineBody::Text(s) if s.as_bytes() == &input[..127]));
            assert!(frame.source_body.is_none());
            assert_eq!(frame.frame_range.start, i * 128);
            assert_eq!(frame.frame_range.end, (i + 1) * 128);
        }
        let after = dhat::HeapStats::get();
        let events = after.total_blocks - before.total_blocks;
        let bytes = after.total_bytes - before.total_bytes;
        dhat::assert_eq!(events, 4096);
        dhat::assert_eq!(bytes, 4096 * 127);
        dhat::assert_eq!(after.curr_bytes, before.curr_bytes);
        let clean = read(b"held\n");
        let bad = read(b"bad\xff\n");
        assert!(matches!(bad.body, LineBody::Bytes(ref b) if b == b"bad\xff"));
        assert!(matches!(clean.body, LineBody::Text(ref s) if s == "held"));
    }

    /// Scenario: Complete UTF-8 lines span the old ASCII limit and are interleaved with short records.
    /// Guarantees: Each bounded complete line allocates only its exact text body, without retained raw capacity.
    fn one_owned_body_per_utf8_record() {
        let _profiler = allocation::profiler("filelog_shadow_allocations", "utf8_lines");
        let mut read = allocation_test_reader();
        let inputs: Vec<_> = [128, 511, 512, 513, 1024, 4096]
            .into_iter()
            .map(|len| {
                let mut bytes = vec![b'x'; len];
                bytes[0..4].copy_from_slice("\u{1f600}".as_bytes());
                bytes[len - 1] = b'\n';
                bytes
            })
            .collect();
        drop(read(b"warm\n"));
        let before = dhat::HeapStats::get();
        for _ in 0..128 {
            for input in &inputs {
                let frame = read(std::hint::black_box(input));
                assert!(
                    matches!(&frame.body, LineBody::Text(s) if s.as_bytes() == &input[..input.len() - 1])
                );
                assert!(frame.source_body.is_none());
            }
        }
        let after = dhat::HeapStats::get();
        dhat::assert_eq!(
            after.total_blocks - before.total_blocks,
            128 * inputs.len() as u64
        );
        dhat::assert_eq!(
            after.total_bytes - before.total_bytes,
            128 * inputs
                .iter()
                .map(|input| input.len() as u64 - 1)
                .sum::<u64>()
        );
        dhat::assert_eq!(after.curr_bytes, before.curr_bytes);
    }
}
