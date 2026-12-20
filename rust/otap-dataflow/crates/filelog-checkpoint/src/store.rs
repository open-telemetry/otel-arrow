// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Blocking Linux checkpoint storage. Call only from the dedicated checkpoint
//! worker. The caller supplies a provisioned state-root capability,
//! source/Ack authorization, retry deadlines, and periodic/drain sync scheduling.
//! Reaching append admission returns `CompactionRequired`; the worker compacts
//! before retrying the still-authorized transaction.

mod compaction;
mod filesystem;
mod telemetry;

use compaction::CompactionAttempt;
pub use compaction::CompactionReceipt;

use std::io::{Read, Seek, SeekFrom};

use crate::{
    CHECKPOINT_HEADER_BYTES, DecodeError, EncodeError, Operation, ReplayConfig, ReplayError,
    ReplayState, ReplayStep, SNAPSHOT_FOOTER_BYTES, SNAPSHOT_HEADER_BYTES, TX_HEADER_BYTES,
    Transaction, TransactionScan, WAL_MAX_TX_FRAME_BYTES, decode_checkpoint_header,
    encode_checkpoint, encode_transaction, scan_next_transaction,
};
pub use filesystem::StateRoot;
use filesystem::{DataFile, Io, Namespace};
use telemetry::TransactionKind;
pub use telemetry::{WalIoStats, WalStats};

const DB: &str = "checkpoint.db";
const CREATE: &str = "checkpoint.db.create.tmp";
const COMPACT: &str = "checkpoint.db.compact.tmp";
const MAX_BYTES: u64 = crate::CHECKPOINT_MAX_BYTES;

/// Failures never authorize automatic salvage or source progress.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// Invalid namespace ID or resource admission.
    #[error("invalid checkpoint store configuration: {0}")]
    InvalidConfig(&'static str),
    /// Resource admission failed; retain every contributing configured value.
    #[error(
        "invalid checkpoint limits: {reason}; max_tracked_files={max_tracked_files}, max_snapshot_bytes={max_snapshot_bytes}, max_wal_bytes={max_wal_bytes}, max_wal_transactions={max_wal_transactions}"
    )]
    InvalidLimits {
        /// Rejected bound or arithmetic operation.
        reason: &'static str,
        /// Configured record limit.
        max_tracked_files: u32,
        /// Configured snapshot byte budget.
        max_snapshot_bytes: u64,
        /// Configured append byte threshold.
        max_wal_bytes: u64,
        /// Configured append transaction threshold.
        max_wal_transactions: u64,
    },
    /// Portable file/recovery admission rejected the configured bounds.
    #[error(
        "{source}; max_tracked_files={max_tracked_files}, max_snapshot_bytes={max_snapshot_bytes}, max_wal_bytes={max_wal_bytes}, max_wal_transactions={max_wal_transactions}"
    )]
    Admission {
        /// Exact overflowing formula or calculated value and ceiling.
        #[source]
        source: crate::AdmissionError,
        /// Contributing population limit.
        max_tracked_files: u32,
        /// Configured snapshot limit.
        max_snapshot_bytes: u64,
        /// Configured WAL byte threshold.
        max_wal_bytes: u64,
        /// Configured WAL transaction threshold.
        max_wal_transactions: u64,
    },
    /// A failed durability barrier is terminal, even if a later fsync would succeed.
    #[error(
        "checkpoint {operation} failed; durability is unknown and sync-only retry is unsafe: {source}"
    )]
    SyncFailed {
        /// Failed barrier.
        operation: &'static str,
        /// Original error, which may be reported by the kernel only once.
        #[source]
        source: std::io::Error,
    },
    /// A prior failed barrier permanently prevents this store from certifying durability.
    #[error("checkpoint store poisoned by failed {operation}; storage remediation required")]
    SyncPoisoned {
        /// First failed barrier.
        operation: &'static str,
    },
    /// The caller cancelled startup at a recovery boundary.
    #[error("checkpoint recovery cancelled")]
    Cancelled,
    /// Another store owns this exact namespace, including in this process.
    #[error("checkpoint namespace is already locked")]
    Locked,
    /// A filesystem artifact violated the namespace trust contract.
    #[error("untrusted checkpoint artifact: {0}")]
    Untrusted(&'static str),
    /// No authority exists and this is not interrupted first publication.
    #[error("authoritative checkpoint generation is missing")]
    AuthoritativeGenerationMissing,
    /// The immutable prefix is physically incomplete; it cannot be repaired.
    #[error("authoritative checkpoint generation is incomplete")]
    AuthoritativeGenerationIncomplete,
    /// The authoritative file cannot be opened or read.
    #[error("authoritative checkpoint generation is unreadable: {0}")]
    AuthoritativeGenerationUnreadable(#[source] std::io::Error),
    /// Required filesystem work failed. An append may be pending resolution.
    #[error("checkpoint {operation}: {source}")]
    Io {
        /// Failed operation without path or source content.
        operation: &'static str,
        /// Original operating-system error.
        #[source]
        source: std::io::Error,
    },
    /// A wire validation failure is corruption, not repair permission.
    #[error(transparent)]
    Decode(#[from] DecodeError),
    /// A locally produced transaction could not be encoded.
    #[error(transparent)]
    Encode(#[from] EncodeError),
    /// Stored-state preconditions or replay failed.
    #[error(transparent)]
    Replay(#[from] ReplayError),
    /// WAL admission would be exceeded; no bytes or live state changed.
    #[error("checkpoint compaction required before append")]
    CompactionRequired,
    /// The prospective logical snapshot exceeds admission; no write was attempted.
    #[error(
        "checkpoint snapshot size {size} exceeds max_snapshot_bytes={max}; reduce retained state through vetted retention or use admitted larger bounds; compaction alone cannot free live-state space"
    )]
    SnapshotLimit {
        /// Exact encoded snapshot section size after the proposed operation.
        size: u64,
        /// Configured snapshot section limit.
        max: u64,
    },
    /// A compaction generation cannot wrap or reuse a published number.
    #[error("checkpoint compaction generation exhausted")]
    GenerationExhausted,
    /// The entire proposed ordinary-retention set was rejected before writing.
    #[error("invalid checkpoint retention set: {0}")]
    InvalidRetention(&'static str),
    /// A failed compaction must pass guarded recovery under the retained lock.
    #[error("checkpoint compaction requires recovery under the held namespace lock")]
    CompactionRecoveryRequired,
    /// The temporary checkpoint failed validation before replacing the active file.
    /// Recovery can validate the active file and clean up the failed temporary.
    #[error("invalid compaction temporary: {reason}")]
    CompactionStagingInvalid {
        /// The validation that failed, without checkpoint contents.
        reason: &'static str,
        /// Original codec or replay error, when decoding failed.
        #[source]
        source: Option<ReplayError>,
    },
    /// Hard file or configured replay admission was exceeded during recovery.
    #[error("checkpoint recovery exceeds {0}")]
    RecoveryLimit(&'static str),
    /// An uncertain append must be resolved before further use.
    #[error("checkpoint append requires recovery under the held namespace lock")]
    RecoveryRequired,
    /// The authoritative file changed unexpectedly under exclusive ownership.
    #[error("checkpoint authority changed under namespace ownership")]
    AuthorityChanged,
}

fn io(operation: &'static str, source: impl Into<std::io::Error>) -> StoreError {
    StoreError::Io {
        operation,
        source: source.into(),
    }
}

/// Store admission. The receiver must additionally admit its aggregate memory.
///
/// Set `replay.max_snapshot_bytes` large enough for the full retained table,
/// including older fingerprint evidence. Receiver callers should use
/// [`crate::CheckpointBounds::for_population`] to size this budget.
/// `validate()` checks resource ceilings, but does not prove that every table
/// allowed by `max_tracked_files` fits. Appends reject prospective snapshot growth
/// above this budget before writing. Historical WAL replay remains readable;
/// already-over-budget tables permit only size-neutral or reducing appends.
#[derive(Debug, Clone, Copy)]
pub struct StoreConfig {
    /// Record, snapshot, and framing-profile admission.
    pub replay: ReplayConfig,
    /// Maximum WAL bytes, excluding header and snapshot; at least one maximum frame.
    pub max_wal_bytes: u64,
    /// Maximum complete transactions in a generation; must be positive.
    pub max_wal_transactions: u64,
}

impl StoreConfig {
    fn invalid(self, reason: &'static str) -> StoreError {
        StoreError::InvalidLimits {
            reason,
            max_tracked_files: self.replay.max_tracked_files,
            max_snapshot_bytes: self.replay.max_snapshot_bytes,
            max_wal_bytes: self.max_wal_bytes,
            max_wal_transactions: self.max_wal_transactions,
        }
    }

    /// Validate configured bounds without opening a namespace or allocating recovery state.
    pub fn validate(self) -> Result<Self, StoreError> {
        if self.replay.max_tracked_files == 0
            || self.replay.max_snapshot_bytes
                < (SNAPSHOT_HEADER_BYTES + SNAPSHOT_FOOTER_BYTES) as u64
            || self.max_wal_bytes < WAL_MAX_TX_FRAME_BYTES
            || self.max_wal_transactions == 0
        {
            return Err(self.invalid(
                "nonzero records/count, complete snapshot, and maximum WAL frame required",
            ));
        }
        let _ = crate::CheckpointBounds::new(
            self.replay.max_snapshot_bytes,
            self.max_wal_bytes,
            self.max_wal_transactions,
        )
        .map_err(|source| StoreError::Admission {
            source,
            max_tracked_files: self.replay.max_tracked_files,
            max_snapshot_bytes: self.replay.max_snapshot_bytes,
            max_wal_bytes: self.max_wal_bytes,
            max_wal_transactions: self.max_wal_transactions,
        })?;
        Ok(self)
    }
}

/// Ordinary progress durability requested by the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// Append, apply, and synchronize before success (the default receiver policy).
    Sync,
    /// Ordinary progress may be applied before the worker's next sync deadline.
    Deferred,
}

/// Successful append receipt. No source/Ack authorization is inferred by storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppendReceipt {
    /// Sequence applied exactly once in this generation.
    pub sequence: u64,
    /// Whether this sequence has passed a file synchronization barrier.
    pub synced: bool,
}

/// Result of a preflighted append. A full WAL returns the untouched logical work.
#[derive(Debug)]
pub enum AppendOutcome {
    /// The transaction was applied successfully.
    Applied(AppendReceipt),
    /// No bytes of this transaction were written. The owner can compact and retry it.
    NeedsCompaction(Vec<Operation>),
}

/// Startup recovery facts for caller-owned health reporting.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryReport {
    /// An existing namespace lacked authority in a recognized initial state.
    pub interrupted_creation: bool,
    /// Proven incomplete final WAL bytes removed after the publication barrier.
    pub repaired_tail_bytes: u64,
    /// A recognized, non-authoritative temporary was removed.
    pub cleaned_temporary: bool,
}

struct Recovered {
    file: Option<DataFile>,
    state: ReplayState,
    wal_offset: u64,
    end: u64,
    report: RecoveryReport,
}

impl Recovered {
    // Ready/append-recovery states always own a data handle. Compaction closes
    // it only while CompactionRecoveryRequired blocks those paths.
    fn file(&self) -> &DataFile {
        self.file.as_ref().expect("available checkpoint handle")
    }

    fn file_mut(&mut self) -> &mut DataFile {
        self.file.as_mut().expect("available checkpoint handle")
    }
}

struct Pending {
    frame: Vec<u8>,
    boundary: u64,
    sequence: u64,
    kind: TransactionKind,
}

/// Exclusive ownership of the namespace before any checkpoint artifact is opened.
pub struct LockedNamespace {
    namespace: Namespace,
    checkpoint_id: String,
    config: StoreConfig,
    io: Io,
}

impl LockedNamespace {
    /// Acquire ownership without creating, repairing, or cleaning up checkpoint artifacts.
    pub fn acquire(
        root: &StateRoot,
        checkpoint_id: &str,
        config: StoreConfig,
    ) -> Result<Self, StoreError> {
        Self::acquire_with_io(root, checkpoint_id, config, Io::default())
    }

    fn acquire_with_io(
        root: &StateRoot,
        checkpoint_id: &str,
        config: StoreConfig,
        mut io: Io,
    ) -> Result<Self, StoreError> {
        let config = config.validate()?;
        let namespace = Namespace::open(root, checkpoint_id, &mut io)?;
        Ok(Self {
            namespace,
            checkpoint_id: checkpoint_id.to_owned(),
            config,
            io,
        })
    }

    /// Query the locked directory's identity for include validation.
    pub fn locator(&self) -> Result<crate::Locator, StoreError> {
        self.namespace.locator()
    }

    /// Create or recover the store, transferring the lock to it on success.
    /// On descriptor exhaustion the lock stays held while the caller waits.
    /// A wait error, cancellation, or terminal storage error releases ownership.
    pub fn recover<E: From<StoreError>>(
        mut self,
        cancelled: impl FnMut() -> bool,
        mut wait_for_descriptors: impl FnMut(StoreError) -> Result<(), E>,
    ) -> Result<CheckpointStore, E> {
        let mut progress = RecoveryProgress::new(cancelled);
        let recovered = loop {
            match self.open_database(&mut progress) {
                Ok(recovered) => break recovered,
                Err(error) if error.is_descriptor_exhaustion() => wait_for_descriptors(error)?,
                Err(error) => return Err(error.into()),
            }
        };
        Ok(CheckpointStore {
            namespace: self.namespace,
            checkpoint_id: self.checkpoint_id,
            config: self.config,
            synced_sequence: recovered.state.last_sequence(),
            recovered,
            pending: None,
            compaction: None,
            authority_failed: false,
            io: self.io,
            wal_stats: WalStats::default(),
        })
    }

    /// Inject a one-shot database open error for startup integration tests.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn inject_database_open_error(&mut self, errno: i32) {
        self.io.database_open_error = Some(errno);
    }

    fn open_database(
        &mut self,
        progress: &mut RecoveryProgress<impl FnMut() -> bool>,
    ) -> Result<Recovered, StoreError> {
        let namespace = &self.namespace;
        let io = &mut self.io;
        let checkpoint_id = &self.checkpoint_id;
        let config = self.config;
        progress.check_cancelled()?;
        let artifacts = namespace.inventory()?;
        if !artifacts.database {
            if artifacts.compact {
                return Err(StoreError::AuthoritativeGenerationMissing);
            }
            progress.report.interrupted_creation |= !namespace.created;
            // Establish a namespace barrier before deleting an interrupted temp.
            namespace.sync_directory(io, "initial recovery directory sync")?;
            if artifacts.create {
                progress.check_cancelled()?;
                namespace.remove(CREATE)?;
                namespace.sync_directory(io, "initial cleanup directory sync")?;
                progress.report.cleaned_temporary = true;
            }
            let prefix = encode_checkpoint(0, checkpoint_id, &[])?;
            let _ = ReplayState::from_checkpoint(&prefix, checkpoint_id, config.replay)?;
            progress.check_cancelled()?;
            let mut temp = namespace.create(CREATE)?;
            io.write_all(&mut temp, &prefix)?;
            io.sync(&temp, "creation file sync")?;
            namespace.verify(CREATE, &temp)?;
            drop(temp);
            namespace.publish_no_replace()?;
            namespace.sync_directory(io, "publication directory sync")?;
        }
        recover(namespace, checkpoint_id, config, io, None, None, progress)
    }
}

// Keep completed repairs in the report when descriptor pressure interrupts a later step.
struct RecoveryProgress<F> {
    cancelled: F,
    report: RecoveryReport,
}

impl<F: FnMut() -> bool> RecoveryProgress<F> {
    fn new(cancelled: F) -> Self {
        Self {
            cancelled,
            report: RecoveryReport::default(),
        }
    }

    fn check_cancelled(&mut self) -> Result<(), StoreError> {
        if (self.cancelled)() {
            Err(StoreError::Cancelled)
        } else {
            Ok(())
        }
    }
}

impl StoreError {
    /// Whether opening a descriptor can be retried after backoff. Failed barriers are terminal.
    #[must_use]
    pub fn is_descriptor_exhaustion(&self) -> bool {
        matches!(self, Self::Io { source, .. } | Self::AuthoritativeGenerationUnreadable(source)
            if matches!(source.raw_os_error(), Some(nix::libc::EMFILE | nix::libc::ENFILE)))
    }
}

/// Exclusive owner of one checkpoint namespace. Drop releases ownership but
/// does not imply a successful drain; callers must explicitly call `sync`.
/// A recoverable failed append retains its frame and lock until
/// `resolve_pending` succeeds or the store is dropped. Failed synchronization
/// permanently poisons this instance and requires explicit storage remediation.
/// Poison is not shared with newly opened instances; callers must enforce the
/// no-automatic-reopen policy. Never retry the logical transaction after
/// resolution returns its receipt: it has already been applied.
pub struct CheckpointStore {
    checkpoint_id: String,
    config: StoreConfig,
    recovered: Recovered,
    synced_sequence: u64,
    pending: Option<Pending>,
    compaction: Option<CompactionAttempt>,
    authority_failed: bool,
    io: Io,
    wal_stats: WalStats,
    // Rust drops fields in declaration order: ownership outlives every data handle.
    namespace: Namespace,
}

impl CheckpointStore {
    /// Returns the opened checkpoint namespace's locator for discovery exclusion.
    ///
    /// This identifies only this namespace, not the entire state root. It exposes
    /// no directory descriptor and authorizes no source or checkpoint progress.
    /// A changed namespace ancestry fails closed instead of returning a stale mapping.
    pub fn namespace_locator(&self) -> Result<crate::Locator, StoreError> {
        self.namespace.locator()
    }

    /// Opens relative to the engine's already provisioned, trusted state root.
    /// Passing an arbitrary directory does not fulfill engine provisioning.
    /// Lock contention returns immediately; the worker owns bounded retries.
    /// A known prior sync failure requires storage remediation, not automatic
    /// reopen: a new handle may not observe another process's writeback error.
    /// This method cannot check prior instances' failure history. The lifecycle
    /// caller must prevent retry/reconfiguration from bypassing a known failure,
    /// including SyncFailed returned before a store instance was constructed.
    pub fn open(
        root: &StateRoot,
        checkpoint_id: &str,
        config: StoreConfig,
    ) -> Result<Self, StoreError> {
        Self::open_with_io(root, checkpoint_id, config, Io::default())
    }

    fn open_with_io(
        root: &StateRoot,
        checkpoint_id: &str,
        config: StoreConfig,
        io: Io,
    ) -> Result<Self, StoreError> {
        LockedNamespace::acquire_with_io(root, checkpoint_id, config, io)?.recover(|| false, Err)
    }

    /// Whether an append crossed the write-attempt boundary without a settled outcome.
    /// Inspect immediately after an append error: true requires retaining ownership
    /// until resolution or teardown. False means that attempted append wrote nothing;
    /// it does not clear authority or sync failures, nor make every error retryable.
    #[must_use]
    pub fn has_unresolved_append(&self) -> bool {
        self.pending.is_some()
    }

    /// Whether this instance can attempt pending recovery without bypassing a
    /// latched authority or sync failure. The caller must also classify the error.
    #[must_use]
    pub fn can_resolve_pending(&self) -> bool {
        self.pending.is_some() && self.usable().is_ok()
    }

    /// Inject a one-shot failure after writing this many bytes of the next frame.
    /// `usize::MAX` writes the complete frame and then reports failure.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn inject_write_failure_after(&mut self, bytes: usize) {
        self.io.fail_write_after = Some(bytes);
    }

    /// Inject a one-shot failure at a named synchronization barrier.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn inject_sync_failure(&mut self, operation: &'static str) {
        self.io.fail_sync = Some(operation);
    }

    /// Immutable applied state, unavailable while a write outcome is unresolved.
    pub fn state(&self) -> Result<&ReplayState, StoreError> {
        self.ready()?;
        Ok(&self.recovered.state)
    }

    /// Facts from the most recent successful recovery.
    #[must_use]
    pub fn recovery_report(&self) -> RecoveryReport {
        self.recovered.report
    }

    /// Last sequence covered by a successful file sync in this generation.
    /// Successful compaction makes earlier applied progress durable and resets
    /// this value to zero. Do not compare sequences from different generations.
    /// Startup assumes the caller has excluded unresolved prior writeback errors;
    /// a new handle cannot establish that history from a successful fsync.
    #[must_use]
    pub fn synced_sequence(&self) -> u64 {
        self.synced_sequence
    }

    /// Applied WAL bytes, excluding the immutable prefix.
    #[must_use]
    pub fn wal_bytes(&self) -> u64 {
        self.recovered.end - self.recovered.wal_offset
    }

    /// Measurements for the live WAL, excluding startup and compaction I/O.
    #[must_use]
    pub fn wal_stats(&self) -> WalStats {
        self.wal_stats
    }

    fn usable(&self) -> Result<(), StoreError> {
        self.io.check_sync_health()?;
        if self.authority_failed {
            return Err(StoreError::AuthorityChanged);
        }
        Ok(())
    }

    // Conservatively latch a failed authority check, including unreadable metadata.
    // This instance must never resume after observing namespace substitution.
    fn verify_authority(&mut self) -> Result<(), StoreError> {
        self.authority_failed = true;
        self.namespace.verify_database(self.recovered.file())?;
        self.authority_failed = false;
        Ok(())
    }

    // Only used without a pending attempt: the accepted append boundary must
    // still be physical EOF before appending or certifying deferred progress.
    fn verify_length(&mut self) -> Result<(), StoreError> {
        self.authority_failed = true;
        let length = self
            .recovered
            .file()
            .len()
            .map_err(|e| io("stat checkpoint length", e))?;
        if length != self.recovered.end {
            return Err(StoreError::AuthorityChanged);
        }
        self.authority_failed = false;
        Ok(())
    }

    fn ready(&self) -> Result<(), StoreError> {
        self.usable()?;
        if self.compaction.is_some() {
            return Err(StoreError::CompactionRecoveryRequired);
        }
        if self.pending.is_some() {
            Err(StoreError::RecoveryRequired)
        } else {
            Ok(())
        }
    }

    /// Encodes and preflights the complete transaction before writing. All
    /// non-progress operations and rotation finalization force synchronization.
    /// On a recoverable write failure, resolve the retained attempt instead of
    /// submitting again. A failed synchronization barrier permanently poisons
    /// the store; neither resolution nor another sync can clear that condition.
    pub fn append(
        &mut self,
        operations: Vec<Operation>,
        durability: Durability,
    ) -> Result<AppendReceipt, StoreError> {
        match self.try_append(operations, durability)? {
            AppendOutcome::Applied(receipt) => Ok(receipt),
            AppendOutcome::NeedsCompaction(_) => Err(StoreError::CompactionRequired),
        }
    }

    /// Like [`Self::append`], but return the original operations on WAL capacity
    /// rejection so the checkpoint owner can retry without cloning each hot-path append.
    pub fn try_append(
        &mut self,
        operations: Vec<Operation>,
        durability: Durability,
    ) -> Result<AppendOutcome, StoreError> {
        self.ready()?;
        let Some(sequence) = self.recovered.state.last_sequence().checked_add(1) else {
            return Ok(AppendOutcome::NeedsCompaction(operations));
        };
        let (kind, ordinary_progress) = if operations.iter().all(Operation::is_ordinary_progress) {
            (TransactionKind::Progress, true)
        } else if operations
            .iter()
            .any(|op| matches!(op, Operation::RegisterFile(_)))
        {
            (TransactionKind::Registration, false)
        } else {
            (TransactionKind::Other, false)
        };
        let must_sync = durability == Durability::Sync || !ordinary_progress;
        let transaction = Transaction {
            sequence,
            operations,
        };
        let frame = encode_transaction(&transaction)?;
        if sequence > self.config.max_wal_transactions
            || self
                .wal_bytes()
                .checked_add(frame.len() as u64)
                .is_none_or(|size| size > self.config.max_wal_bytes)
        {
            return Ok(AppendOutcome::NeedsCompaction(transaction.operations));
        }
        drop(transaction);
        let Some(TransactionScan::Complete { transaction, .. }) =
            scan_next_transaction(&frame, sequence)?
        else {
            unreachable!("encoder produced a complete transaction");
        };
        let prepared = self.recovered.state.prepare(transaction)?;
        if prepared.snapshot_bytes > self.config.replay.max_snapshot_bytes
            && prepared.snapshot_bytes > self.recovered.state.snapshot_bytes()
        {
            return Err(StoreError::SnapshotLimit {
                size: prepared.snapshot_bytes,
                max: self.config.replay.max_snapshot_bytes,
            });
        }
        self.verify_authority()?;
        self.verify_length()?;
        // Install the retained attempt before any fallible write. A returned
        // write/sync error cannot permit another logical append to pass it.
        self.pending = Some(Pending {
            frame,
            boundary: self.recovered.end,
            sequence,
            kind,
        });
        let pending = self.pending.as_ref().expect("installed pending append");
        self.wal_stats.append.measure(|| {
            self.recovered
                .file_mut()
                .append(&mut self.io, &pending.frame)
        })?;
        self.recovered.state.commit(prepared);
        self.recovered.end += pending.frame.len() as u64;
        if must_sync {
            self.wal_stats
                .sync
                .measure(|| self.recovered.file().sync(&mut self.io, "append file sync"))?;
            self.synced_sequence = sequence;
        }
        self.wal_stats.applied(kind);
        self.pending = None;
        Ok(AppendOutcome::Applied(AppendReceipt {
            sequence,
            synced: must_sync,
        }))
    }

    /// Syncs all applied progress, including while sources are idle and on drain.
    /// Any failed barrier permanently poisons the store and blocks release.
    /// A later fsync success cannot prove persistence of previously failed writes.
    pub fn sync(&mut self) -> Result<(), StoreError> {
        self.ready()?;
        self.verify_authority()?;
        self.verify_length()?;
        self.wal_stats.sync.measure(|| {
            self.recovered
                .file()
                .sync(&mut self.io, "explicit file sync")
        })?;
        self.synced_sequence = self.recovered.state.last_sequence();
        Ok(())
    }

    /// Reopens under the retained lock and resolves precisely the failed attempt.
    /// First syncs the original handle after checking its identity and size.
    /// A complete matching frame is synced without duplication; a proven torn
    /// suffix is repaired, then the retained transaction is appended once.
    /// Any failure keeps the store unavailable and the frame retained. This is
    /// never available after a failed sync; reopening is not a writeback repair.
    pub fn resolve_pending(&mut self) -> Result<AppendReceipt, StoreError> {
        self.usable()?;
        if self.compaction.is_some() {
            return Err(StoreError::CompactionRecoveryRequired);
        }
        if self.pending.is_none() {
            return Err(StoreError::InvalidConfig("no pending append"));
        }
        self.verify_authority()?;
        let pending = self.pending.as_ref().expect("pending attempt was checked");
        self.authority_failed = true;
        // Validate before repair that disk cannot extend beyond this attempt.
        let size = self
            .recovered
            .file()
            .len()
            .map_err(|e| io("stat pending append", e))?;
        if size < pending.boundary || size > pending.boundary + pending.frame.len() as u64 {
            return Err(StoreError::AuthorityChanged);
        }
        self.authority_failed = false;
        // Preserve the original open description's writeback-error history.
        // A newly opened handle need not report an already-observed error.
        // This covers both earlier deferred progress and this failed attempt.
        self.wal_stats.sync.measure(|| {
            self.recovered
                .file()
                .sync(&mut self.io, "pre-resolution file sync")
        })?;
        let recovery = recover(
            &self.namespace,
            &self.checkpoint_id,
            self.config,
            &mut self.io,
            Some((
                pending,
                self.recovered.state.generation(),
                self.recovered.wal_offset,
            )),
            None,
            &mut RecoveryProgress::new(|| false),
        );
        if matches!(
            &recovery,
            Err(StoreError::AuthorityChanged | StoreError::Untrusted(_))
        ) {
            self.authority_failed = true;
        }
        let mut recovered = recovery?;
        // Recovery checked generation, immutable boundary, and the exact
        // retained frame before it was allowed to repair or clean anything.
        if recovered.state.last_sequence() != pending.sequence {
            // Preflight again against recovered authority before retrying bytes.
            let Some(TransactionScan::Complete { transaction, .. }) =
                scan_next_transaction(&pending.frame, pending.sequence)?
            else {
                unreachable!("retained frame is complete");
            };
            let prepared = recovered.state.prepare(transaction)?;
            self.wal_stats
                .append
                .measure(|| recovered.file_mut().append(&mut self.io, &pending.frame))?;
            recovered.state.commit(prepared);
            recovered.end += pending.frame.len() as u64;
        }
        self.wal_stats
            .sync
            .measure(|| recovered.file().sync(&mut self.io, "resolved append sync"))?;
        let receipt = AppendReceipt {
            sequence: pending.sequence,
            synced: true,
        };
        self.synced_sequence = pending.sequence;
        self.wal_stats.applied(pending.kind);
        self.recovered = recovered;
        self.pending = None;
        Ok(receipt)
    }
}

// Shared by startup and live resolution of a failed append:
// - Startup passes no pending guard and reconstructs state from validated disk
//   contents, repairing only a proven incomplete final WAL transaction.
// - Live resolution first syncs the original handle, then supplies the retained
//   attempt, generation, and WAL offset. Recovery checks these before repair or
//   cleanup so it cannot roll back accepted progress or accept a different
//   attempt. The caller re-appends the retained transaction if it is absent.
// Both paths run under the namespace lock and require the recovery barriers
// before returning state. Neither path remediates a known sync failure.
fn recover(
    namespace: &Namespace,
    checkpoint_id: &str,
    config: StoreConfig,
    io_ops: &mut Io,
    pending_guard: Option<(&Pending, u64, u64)>,
    compaction_guard: Option<(&Recovered, &CompactionAttempt)>,
    progress: &mut RecoveryProgress<impl FnMut() -> bool>,
) -> Result<Recovered, StoreError> {
    let artifacts = namespace.inventory()?;
    if !artifacts.database {
        return Err(StoreError::AuthoritativeGenerationMissing);
    }
    #[cfg(any(test, feature = "test-utils"))]
    if let Some(errno) = io_ops.database_open_error.take() {
        return Err(StoreError::AuthoritativeGenerationUnreadable(
            std::io::Error::from_raw_os_error(errno),
        ));
    }
    let mut file = namespace.open_database()?;
    let length = file
        .len()
        .map_err(StoreError::AuthoritativeGenerationUnreadable)?;
    if length > MAX_BYTES {
        return Err(StoreError::RecoveryLimit("1 GiB checkpoint file ceiling"));
    }
    let mut header = [0; CHECKPOINT_HEADER_BYTES];
    read_prefix(&mut file, &mut header)?;
    let boundary = decode_checkpoint_header(&header, config.replay.max_snapshot_bytes)?.wal_offset;
    if length < boundary {
        return Err(StoreError::AuthoritativeGenerationIncomplete);
    }
    let prefix_len = usize::try_from(boundary)
        .map_err(|_| StoreError::RecoveryLimit("platform snapshot size"))?;
    let mut prefix = vec![0; prefix_len];
    prefix[..CHECKPOINT_HEADER_BYTES].copy_from_slice(&header);
    read_prefix(&mut file, &mut prefix[CHECKPOINT_HEADER_BYTES..])?;
    let (mut state, _) = ReplayState::from_checkpoint(&prefix, checkpoint_id, config.replay)?;
    drop(prefix);
    let mut end = boundary;
    let mut frame = Vec::new();
    while end < length {
        progress.check_cancelled()?;
        let sequence = state
            .last_sequence()
            .checked_add(1)
            .ok_or(ReplayError::SequenceExhausted)?;
        let header_len = (length - end).min(TX_HEADER_BYTES as u64) as usize;
        frame.resize(header_len, 0);
        file.read_exact(&mut frame)
            .map_err(StoreError::AuthoritativeGenerationUnreadable)?;
        let Some(TransactionScan::Incomplete { total_len, .. }) =
            scan_next_transaction(&frame, sequence)?
        else {
            unreachable!("header alone cannot contain a complete frame");
        };
        let Some(total) = total_len else {
            break;
        };
        let available = (length - end).min(total as u64) as usize;
        frame.resize(available, 0);
        file.read_exact(&mut frame[header_len..])
            .map_err(StoreError::AuthoritativeGenerationUnreadable)?;
        if available < total {
            break;
        }
        match state.replay_next(&frame)? {
            ReplayStep::Applied { consumed, .. } => end += consumed as u64,
            _ => unreachable!("complete validated frame must apply or fail"),
        }
    }
    drop(frame);
    // Live repair must first validate the entire previously accepted prefix.
    // Never let a newly incomplete earlier frame move the repair boundary back.
    if let Some((pending, generation, wal_offset)) = pending_guard {
        if state.generation() != generation || boundary != wal_offset {
            return Err(StoreError::AuthorityChanged);
        }
        if state.last_sequence() == pending.sequence {
            if end != pending.boundary + pending.frame.len() as u64 || end != length {
                return Err(StoreError::AuthorityChanged);
            }
            let mut actual = vec![0; pending.frame.len()];
            let _ = file
                .seek(SeekFrom::Start(pending.boundary))
                .map_err(|e| io("seek pending validation", e))?;
            file.read_exact(&mut actual)
                .map_err(|e| io("read pending validation", e))?;
            if actual != pending.frame {
                return Err(StoreError::AuthorityChanged);
            }
        } else {
            if state.last_sequence().checked_add(1) != Some(pending.sequence)
                || end != pending.boundary
            {
                return Err(StoreError::AuthorityChanged);
            }
            // A mechanically torn suffix must also be this exact retained attempt.
            let suffix_len =
                usize::try_from(length - end).map_err(|_| StoreError::AuthorityChanged)?;
            let expected = pending
                .frame
                .get(..suffix_len)
                .ok_or(StoreError::AuthorityChanged)?;
            let mut actual = vec![0; suffix_len];
            let _ = file
                .seek(SeekFrom::Start(end))
                .map_err(|e| io("seek torn attempt", e))?;
            file.read_exact(&mut actual)
                .map_err(|e| io("read torn attempt", e))?;
            if actual != expected {
                return Err(StoreError::AuthorityChanged);
            }
        }
    }
    if let Some((previous, attempt)) = compaction_guard {
        attempt.validate_recovery(previous, &state, boundary, end, length)?;
    }
    // Recheck opened authority before any mutation; the directory barrier must
    // precede both torn-tail truncation and temporary cleanup.
    namespace.verify_database(&file)?;
    if file
        .len()
        .map_err(StoreError::AuthoritativeGenerationUnreadable)?
        != length
    {
        return Err(StoreError::AuthorityChanged);
    }
    namespace.sync_directory(io_ops, "recovery directory sync")?;
    progress.check_cancelled()?;
    if end != length {
        file.truncate(end)
            .map_err(|e| io("truncate torn WAL tail", e))?;
    }
    // This barrier covers normal startup and truncation. It cannot certify bytes
    // affected by a previous process's writeback failure: a newly opened handle
    // may not report that failure. Callers must not automatically reopen after
    // SyncFailed/SyncPoisoned; see the storage remediation contract.
    file.sync(io_ops, "recovery file sync")?;
    progress.report.repaired_tail_bytes += length - end;
    let mut cleaned = false;
    for (exists, name) in [(artifacts.create, CREATE), (artifacts.compact, COMPACT)] {
        if exists {
            progress.check_cancelled()?;
            namespace.remove_with_io(name, io_ops)?;
            cleaned = true;
        }
    }
    if cleaned {
        namespace.sync_directory(io_ops, "cleanup directory sync")?;
        progress.report.cleaned_temporary = true;
    }
    progress.check_cancelled()?;
    Ok(Recovered {
        file: Some(file),
        state,
        wal_offset: boundary,
        end,
        report: progress.report,
    })
}

fn read_prefix(file: &mut impl Read, bytes: &mut [u8]) -> Result<(), StoreError> {
    file.read_exact(bytes).map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            StoreError::AuthoritativeGenerationIncomplete
        } else {
            StoreError::AuthoritativeGenerationUnreadable(e)
        }
    })
}

#[cfg(test)]
mod tests;
