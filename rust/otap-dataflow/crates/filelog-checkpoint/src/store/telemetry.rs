// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::StoreError;
use std::time::{Duration, Instant};

/// Cumulative measurements of one active WAL I/O operation.
#[derive(Clone, Copy, Debug, Default)]
pub struct WalIoStats {
    /// Calls that completed successfully.
    pub successes: u64,
    /// Calls that returned an error.
    pub failures: u64,
    /// Elapsed time in successful and failed calls.
    pub elapsed: Duration,
}

impl WalIoStats {
    pub(super) fn measure<T>(
        &mut self,
        io: impl FnOnce() -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let start = Instant::now();
        let result = io();
        self.elapsed = self.elapsed.saturating_add(start.elapsed());
        let count = if result.is_ok() {
            &mut self.successes
        } else {
            &mut self.failures
        };
        *count = count.saturating_add(1);
        result
    }
}

/// Cumulative live WAL statistics, not reconstructed from recovered data.
#[derive(Clone, Copy, Debug, Default)]
pub struct WalStats {
    /// Transactions acknowledged by the store containing only ordinary progress.
    pub progress: u64,
    /// Transactions acknowledged by the store containing a file registration.
    pub registration: u64,
    /// Other transactions acknowledged by the store.
    pub other: u64,
    /// WAL frame write calls, including a rewrite during live resolution.
    pub append: WalIoStats,
    /// Inline, explicit, and live-resolution active WAL file sync calls.
    pub sync: WalIoStats,
}

#[derive(Clone, Copy)]
pub(super) enum TransactionKind {
    Progress,
    Registration,
    Other,
}

impl WalStats {
    pub(super) fn applied(&mut self, kind: TransactionKind) {
        let count = match kind {
            TransactionKind::Progress => &mut self.progress,
            TransactionKind::Registration => &mut self.registration,
            TransactionKind::Other => &mut self.other,
        };
        *count = count.saturating_add(1);
    }
}
