// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Configuration and construction bounds. See the Filelog conformance budget.

pub(super) const NATIVE_PATH_BYTES: usize = 4096;
pub(super) const SCAN_BATCH: usize = 64;
pub(super) const CEILING: u64 = 1 << 30;

/// Both callers charge reserved slots, even when their current occupancy is zero.
pub(super) fn standalone(
    tracked: u64,
    pending: u64,
    offers: u64,
    path: u64,
    fingerprint: u64,
) -> Option<u64> {
    let tracked_bytes = path
        .checked_mul(3)?
        .checked_add(512)?
        .checked_mul(tracked)?;
    let slot = path
        .checked_add(fingerprint)?
        .checked_mul(2)?
        .checked_add(512)?;
    let slots = pending.checked_add(offers)?.checked_mul(slot)?;
    // admit_batch normalizes bindings and builds temporary indexes before commit.
    let preflight = path.checked_add(1024)?.checked_mul(offers)?;
    let replacement = 4096u64.checked_add(path)?.checked_add(fingerprint)?;
    tracked_bytes
        .checked_add(slots)?
        .checked_add(preflight)?
        .checked_add(replacement)
}
