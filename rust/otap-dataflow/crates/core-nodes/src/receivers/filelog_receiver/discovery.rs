// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Bounded synchronous discovery. Run on a blocking worker; no receiver wiring.
//!
//! Matching is supplied precompiled by configuration. Filesystem observations
//! never establish durable identity, disappearance, or reader lifecycle. Delivery
//! is synchronous and ordered; a slow consumer stops traversal, with no handles
//! retained across delivery. Cancellation cannot interrupt a blocked kernel call.

mod batch;
mod budget;
mod linux;
mod native_path;
mod probe;
/// Bounded observation reconciliation and candidate selection.
pub mod reconcile;
mod roots;
mod walk;

pub use budget::{ProbeBudget, ProbeReservation, ReaderProbeRequest};
pub(super) use linux::VerificationProbe;
pub use linux::{BindingBatch, Scanner};

use super::source::{FileLocator, SymlinkPolicy};
use std::path::{Path, PathBuf};

/// Precompiled configuration policy. Implementations must not accumulate paths.
///
/// Prefixes are supplied separately to [`Scanner::new`]. Mapping an exclusion
/// root must evaluate the full pattern, not exclude all descendants of its prefix.
pub trait MatchPolicy {
    /// Whether this lexical native path is a file candidate.
    fn includes(&self, path: &Path) -> bool;
    /// Whether traversal below this path can find a configured include.
    fn may_descend(&self, path: &Path) -> bool;
    /// Whether the lexical or verified target path matches an exclusion.
    fn excludes(&self, path: &Path) -> bool;
    /// Whether an entire subtree is excluded (not merely its root name).
    fn excludes_subtree(&self, path: &Path) -> bool;
    /// Evaluate a suffix through an exclusion root's canonical mapping.
    fn excludes_mapped(&self, root_index: usize, suffix: &Path) -> bool;
}

impl MatchPolicy for super::config::PathPolicy {
    fn includes(&self, path: &Path) -> bool {
        self.includes(path)
    }

    fn may_descend(&self, path: &Path) -> bool {
        self.may_descend(path)
    }

    fn excludes(&self, path: &Path) -> bool {
        self.excludes(path)
    }

    fn excludes_subtree(&self, path: &Path) -> bool {
        self.excludes_subtree(path)
    }

    fn excludes_mapped(&self, root_index: usize, suffix: &Path) -> bool {
        self.excludes_mapped(root_index, suffix)
    }
}

/// Hard bounds checked before scan storage is allocated.
#[derive(Clone, Copy, Debug)]
pub struct ScanLimits {
    /// Maximum directory stack depth, including the traversal root (1..=1024).
    pub depth: usize,
    /// Maximum bytes in a native path, including verification scratch (1..=65536).
    pub path_bytes: usize,
    /// Maximum root count for each include/exclude input (1..=1024).
    pub roots: usize,
    /// Maximum observations delivered in one batch (1..=1024).
    pub batch: usize,
    /// Raw fingerprint window after the ignored header (16..=65535).
    pub fingerprint_bytes: usize,
    /// Bytes skipped before the fingerprint.
    pub ignored_header_bytes: u64,
    /// Maximum enumeration/replay steps and traversal-directory opens per pass; nonzero.
    /// Bounds alias fan-out and replay work, not wall time inside kernel calls.
    pub work_units: u64,
}

impl Default for ScanLimits {
    fn default() -> Self {
        Self {
            depth: 64,
            path_bytes: super::discovery_memory::NATIVE_PATH_BYTES,
            roots: 128,
            batch: super::discovery_memory::SCAN_BATCH,
            fingerprint_bytes: 1000,
            ignored_header_bytes: 0,
            work_units: 1_000_000,
        }
    }
}

/// Immutable scanner inputs; roots are absolute lexical directory prefixes.
#[derive(Clone, Debug)]
pub struct ScanConfig {
    /// Descend into eligible subdirectories below each configured include root.
    pub recursive: bool,
    /// Includes may overlap; observations are not globally deduplicated here.
    pub include_roots: Vec<PathBuf>,
    /// Fixed exclusion prefixes, in the order used by `excludes_mapped`.
    pub exclusion_roots: Vec<PathBuf>,
    /// Final-entry and descendant-directory link policy.
    pub symlinks: SymlinkPolicy,
    /// Actual checkpoint namespace directory identity, not the whole state root.
    pub checkpoint_namespace: FileLocator,
    /// Storage and traversal bounds.
    pub limits: ScanLimits,
}

/// Failure of the startup probe for handle-bound source verification.
#[derive(Debug, thiserror::Error)]
pub enum VerificationError {
    /// The kernel cannot provide the required verification operation.
    #[error("filelog requires {0}: {1}")]
    Unsupported(&'static str, #[source] std::io::Error),
    /// Access policy denied the capability probe.
    #[error("{0} denied; check receiver permissions and security policy: {1}")]
    Denied(&'static str, #[source] std::io::Error),
    /// Descriptor pressure; retry with cancellable backoff capped at 30 seconds.
    #[error("insufficient file descriptors for {0}: {1}")]
    Descriptors(&'static str, #[source] std::io::Error),
    /// Interrupted probe or temporary kernel resource pressure; retry with backoff.
    #[error("{0} temporarily unavailable: {1}")]
    Transient(&'static str, #[source] std::io::Error),
    /// Unexpected probe failure. Startup reports the original error to the operator.
    #[error("{0} failed: {1}")]
    Other(&'static str, #[source] std::io::Error),
}

impl VerificationError {
    fn classify(operation: &'static str, error: std::io::Error) -> Self {
        match error.raw_os_error() {
            Some(libc::ENOSYS | libc::EINVAL) => Self::Unsupported(operation, error),
            Some(libc::EPERM | libc::EACCES) => Self::Denied(operation, error),
            Some(libc::EMFILE | libc::ENFILE) => Self::Descriptors(operation, error),
            Some(libc::EINTR | libc::EAGAIN | libc::ENOMEM) => Self::Transient(operation, error),
            _ => Self::Other(operation, error),
        }
    }

    pub(super) fn source_error(&self) -> &std::io::Error {
        match self {
            Self::Unsupported(_, error)
            | Self::Denied(_, error)
            | Self::Descriptors(_, error)
            | Self::Transient(_, error)
            | Self::Other(_, error) => error,
        }
    }
}

/// Evidence requested by the caller's bounded retained-state lookup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProbeRequest {
    /// Required for admission, reconnection, or validated reappearance.
    Full,
    /// Observe a known locator and policy without reading source content.
    /// A different locator automatically requires full candidate validation.
    PresenceOnly {
        /// Expected runtime locator, not a durable identity assertion.
        expected: FileLocator,
    },
}

/// Bounded outcome reason. Original errno is carried separately on observations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScanReason {
    /// Successfully inspected directory; supports retained binding-parent checks.
    Directory,
    /// A single policy-checked pin matched the requested locator. No admission,
    /// reconnection, or cancellation of pending disappearance is authorized.
    PresenceOnly,
    /// The required openat2 probe failed for this pass. Transient failures are retried on the next scan.
    VerificationUnavailable,
    /// Individual name no longer resolves in otherwise valid traversal context.
    Missing,
    /// Ordinary leaf link chain cannot resolve; no absence assertion.
    LeafLoop,
    /// Object is not a permitted regular source.
    Unsupported,
    /// An include root could not be established.
    RootUnavailable,
    /// An established include root now names a different directory.
    RootChanged,
    /// Required directory could not be enumerated or resumed reliably.
    Coverage,
    /// Saved enumeration evidence changed or a seek could not be completed.
    Resumption,
    /// This backend has not been qualified for close/reopen cookie resumption.
    UnqualifiedResumption,
    /// Directory cycle in the current ancestor stack.
    Cycle,
    /// A configured resource bound was reached.
    Limit,
    /// A required exclusion-root mapping could not be established.
    ExclusionUnavailable,
    /// Required resolved-target policy could not be evaluated.
    Policy,
    /// Positive exclusion without opening content.
    Excluded,
    /// Pinned source could not be read; presence remains usable.
    Content,
    /// Sequential observations disagree.
    Unstable,
    /// Shared transient allowance was unavailable; retry later.
    ProbeBusy,
    /// Required open failed because the OS descriptor pool was exhausted.
    DescriptorExhausted,
    /// Caller cancelled; the pass cannot authorize negative conclusions.
    Cancelled,
}

impl ScanReason {
    /// Whether this outcome invalidates required scan coverage or policy evidence.
    ///
    /// Classify the operation's context before assigning a reason. A false result
    /// does not authorize admission or prove absence. Locator presence is separate
    /// evidence and can accompany both coverage failures and candidate-local failures.
    #[must_use]
    pub const fn invalidates_coverage(self) -> bool {
        match self {
            Self::VerificationUnavailable
            | Self::RootUnavailable
            | Self::RootChanged
            | Self::Coverage
            | Self::Resumption
            | Self::UnqualifiedResumption
            | Self::Cycle
            | Self::Limit
            | Self::ExclusionUnavailable
            | Self::Policy
            | Self::Unstable
            | Self::ProbeBusy
            | Self::DescriptorExhausted
            | Self::Cancelled => true,
            Self::Directory
            | Self::PresenceOnly
            | Self::Missing
            | Self::LeafLoop
            | Self::Unsupported
            | Self::Excluded
            | Self::Content => false,
        }
    }
}

/// Evidence from a single name. Contains no handles, leases, or durable identity.
#[derive(Debug)]
pub struct Observation {
    /// Native lexical name, bounded by `path_bytes`.
    pub path: PathBuf,
    /// Consistent locator evidence; never a durable identity assertion.
    pub locator: Option<FileLocator>,
    /// Handle-derived size, published only for fully validated candidates.
    pub size: Option<u64>,
    /// Same-handle modification time for a fully validated candidate, if supported.
    pub modified: Option<std::time::SystemTime>,
    /// Validated raw fingerprint prefix; empty for noneligible observations.
    pub fingerprint: Vec<u8>,
    /// `None` indicates a candidate that passed both probes and policy.
    pub reason: Option<ScanReason>,
    /// Original OS error number when present.
    pub errno: Option<i32>,
}

/// Which evidence a targeted lookup could establish.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BindingScope {
    /// Optional binding-local evidence; locator-less lookup uncertainty permits fallback.
    Binding,
    /// Positive change to this binding's expected parent directory identity.
    ParentChanged,
    /// Required root, environment or target-policy coverage failed.
    Coverage,
}

/// Required root context could not be refreshed before targeted checks.
/// Deliver this independently of individual bindings, including an empty batch.
#[derive(Debug, thiserror::Error)]
#[error("binding root refresh failed: {reason:?} (errno {errno:?})")]
pub struct BindingBatchError<'a> {
    /// Required coverage/policy failure, or cancellation.
    pub reason: ScanReason,
    /// Original OS error, when available.
    pub errno: Option<i32>,
    /// Configured root that failed; None for cancellation before root resolution.
    pub root: Option<&'a Path>,
}

/// A targeted request is not a valid complete native filename.
#[derive(Debug, thiserror::Error)]
#[error("invalid or oversized complete binding path")]
pub struct InvalidBindingPath;

/// Fresh evidence from a targeted distinguished-binding check. This does not
/// count toward the scanner's traversal completion marker.
#[derive(Debug)]
pub struct BindingCheck<'a> {
    /// Outcome from the same pin-bound checks used by the scanner.
    pub observation: &'a Observation,
    /// Fresh validated parent identity, if available.
    pub parent: Option<FileLocator>,
    /// Include roots and expected parent were validated without environment change.
    /// Only this context permits a missing binding to authorize fast exclusion.
    pub context_valid: bool,
    /// Distinguishes optional lookup uncertainty from receiver-wide evidence loss.
    pub scope: BindingScope,
    /// Bounded path identifying the failed root, changed parent, or checked binding.
    pub diagnostic_path: &'a Path,
}

/// Ordered end-of-pass marker, emitted only after all batches are consumed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScanCompletion {
    /// Caller-supplied pass generation, echoed without scheduling policy.
    pub generation: u64,
    /// Required coverage and policy succeeded; not a snapshot or identity proof.
    pub complete: bool,
    /// Pass was stopped before traversal finished.
    pub cancelled: bool,
    /// Total names emitted, using saturating accounting.
    pub observations: u64,
}

/// Invalid setup is rejected before scanning or allocating bounded scratch.
#[derive(Debug, thiserror::Error)]
#[error("invalid discovery limits or nonabsolute/oversized root")]
pub struct InvalidScanConfig;

#[cfg(test)]
mod tests;

fn valid_evidence_limits(path_bytes: usize, fingerprint_bytes: usize) -> bool {
    (1..=65536).contains(&path_bytes) && (16..=65535).contains(&fingerprint_bytes)
}
