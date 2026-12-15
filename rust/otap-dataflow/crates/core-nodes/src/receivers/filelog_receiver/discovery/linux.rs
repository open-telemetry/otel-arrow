// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

mod bindings;
pub use bindings::BindingBatch;

use super::batch::{Batch, deliver};
use super::probe::{ProbeContext, ProbeScratch};
use super::roots::{ExclusionRoot, resolve_exclusion, resolve_include_root};
use super::walk::Walker;
use super::*;
#[cfg(feature = "experimental-filelog")]
use crate::receivers::filelog_receiver::source::{FileAccessError, PinnedSource, SourceFile};
use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
use std::mem::MaybeUninit;

const OPEN_ROOT: &str = "openat2(/) with RESOLVE_NO_SYMLINKS";
const READ_PINNED_PATH: &str = "readlinkat(/proc/self/fd/<fd>)";

/// Receiver-local cache shared by startup and subsequent scans.
#[derive(Default)]
pub(crate) struct VerificationProbe(Option<Result<(), (&'static str, i32)>>);

impl VerificationProbe {
    #[cfg(test)]
    pub(crate) fn inject_capability_result(&mut self, result: Result<(), i32>) {
        self.0 = Some(result.map_err(|errno| (OPEN_ROOT, errno)));
    }

    pub(crate) fn check(&mut self) -> Result<(), VerificationError> {
        self.check_with_pinned_path(|root| {
            probe::pinned_path(root, &mut [0; libc::PATH_MAX as usize]).map(|_| ())
        })
    }

    pub(in crate::receivers::filelog_receiver) fn check_with_pinned_path(
        &mut self,
        lookup: impl FnOnce(&std::fs::File) -> std::io::Result<()>,
    ) -> Result<(), VerificationError> {
        let result = match self.0.take() {
            Some(cached) => cached.map_err(|(op, errno)| {
                VerificationError::classify(op, std::io::Error::from_raw_os_error(errno))
            }),
            None => openat2(
                CWD,
                c"/",
                OFlags::PATH | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            )
            .map_err(|e| VerificationError::classify(OPEN_ROOT, e.into()))
            .and_then(|fd| {
                lookup(&fd.into()).map_err(|e| VerificationError::classify(READ_PINNED_PATH, e))
            }),
        };
        self.0 = match &result {
            Ok(()) => Some(Ok(())),
            Err(VerificationError::Unsupported(op, e) | VerificationError::Denied(op, e)) => {
                e.raw_os_error().map(|errno| Err((*op, errno)))
            }
            Err(_) => None,
        };
        result
    }
}

/// Linux scanner with bounded reusable scratch and root baselines.
///
/// `scan` emits observations, not reconciliation transitions. Matching policy
/// is supplied precompiled; include-root baselines reset when this scanner is recreated. Expected
/// roots returning after an outage may be used again. A changed root does not
/// become the new baseline automatically.
pub struct Scanner<P> {
    config: ScanConfig,
    matcher: P,
    include_baselines: Vec<Option<FileLocator>>,
    exclusions: Vec<ExclusionRoot>,
    capability: VerificationProbe,
    scratch: ProbeScratch,
    target: Vec<u8>,
    directory_buffer: Vec<MaybeUninit<u8>>,
    walker: Walker,
    batch: Batch,
    binding_roots: Vec<PathBuf>,
    binding_parent: PathBuf,
}

impl<P: MatchPolicy> Scanner<P> {
    /// Checks all explicit bounds before allocating scratch.
    pub fn new(config: ScanConfig, matcher: P) -> Result<Self, InvalidScanConfig> {
        Self::with_probe(config, matcher, VerificationProbe::default())
    }

    pub(crate) fn with_probe(
        mut config: ScanConfig,
        matcher: P,
        capability: VerificationProbe,
    ) -> Result<Self, InvalidScanConfig> {
        let limits = config.limits;
        if !(1..=1024).contains(&limits.depth)
            || !valid_evidence_limits(limits.path_bytes, limits.fingerprint_bytes)
            || !(1..=1024).contains(&limits.roots)
            || !(1..=1024).contains(&limits.batch)
            || limits.work_units == 0
            || config.include_roots.is_empty()
            || config.include_roots.len() > limits.roots
            || config.exclusion_roots.len() > limits.roots
            || limits
                .ignored_header_bytes
                .checked_add(limits.fingerprint_bytes as u64)
                .is_none_or(|end| end > i64::MAX as u64)
            || config
                .include_roots
                .iter()
                .chain(&config.exclusion_roots)
                .any(|root| !native_path::valid_absolute_path(root, limits.path_bytes))
        {
            return Err(InvalidScanConfig);
        }
        // Normalize only exclusion lookup prefixes, once and after validation.
        // Trailing "/" or "/." must not hide a final alias from no-follow checks.
        // Include spellings remain unchanged because matchers see those paths.
        for root in &mut config.exclusion_roots {
            let mut normalized = PathBuf::with_capacity(root.as_os_str().len());
            normalized.extend(root.components());
            *root = normalized;
        }
        let binding_roots = (0..config.include_roots.len())
            .map(|_| PathBuf::new())
            .collect();
        Ok(Self {
            binding_roots,
            binding_parent: PathBuf::with_capacity(limits.path_bytes),
            include_baselines: vec![None; config.include_roots.len()],
            exclusions: config
                .exclusion_roots
                .iter()
                .enumerate()
                .map(|(index, _)| ExclusionRoot {
                    index,
                    locator: FileLocator {
                        device: 0,
                        inode: 0,
                    },
                    missing_suffix: PathBuf::new(),
                })
                .collect(),
            capability,
            scratch: ProbeScratch::new(limits),
            target: vec![0; limits.path_bytes],
            directory_buffer: vec![MaybeUninit::uninit(); 8192],
            walker: Walker::new(limits),
            batch: Batch::new(limits),
            config,
            matcher,
        })
    }

    #[cfg(test)]
    pub(super) fn inject_capability_result(&mut self, result: Result<(), i32>) {
        self.capability.inject_capability_result(result);
    }

    /// Checks the required kernel operation independently of the configured roots.
    pub fn check_verification(&mut self) -> Result<(), VerificationError> {
        self.capability.check()
    }

    /// Independent worker-local policy and validation scratch.
    /// This instance is used for read opens, never concurrent traversal.
    #[cfg(feature = "experimental-filelog")]
    pub(crate) fn reader_validator(&self, matcher: P) -> Result<Self, InvalidScanConfig> {
        Self::with_probe(self.config.clone(), matcher, VerificationProbe::default())
    }

    #[cfg(feature = "experimental-filelog")]
    pub(crate) fn literal_target(&self, pattern: &str) -> Option<PathBuf> {
        super::super::config::literal_include_target(&self.config.include_roots[0], pattern)
    }

    fn refresh_exclusions(
        &mut self,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<(), (usize, ScanReason, std::io::Error)> {
        for (index, root) in self.config.exclusion_roots.iter().enumerate() {
            resolve_exclusion(
                root,
                &mut self.target,
                &mut self.scratch.native,
                &mut self.exclusions[index],
                cancelled,
            )
            .map_err(|(reason, error)| (index, reason, error))?;
        }
        Ok(())
    }

    /// Open under the admission or scheduler caller's existing transient reservation.
    /// Refresh mappings before pinning; keep the approved leaf pinned through read-open.
    #[cfg(feature = "experimental-filelog")]
    pub(crate) fn open_reserved(
        &mut self,
        lexical: &Path,
        pin: impl FnOnce() -> Result<PinnedSource, FileAccessError>,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<SourceFile, FileAccessError> {
        let policy_error = |error: std::io::Error| {
            if error.raw_os_error() == Some(libc::ECANCELED) {
                FileAccessError::Cancelled
            } else {
                FileAccessError::PolicyUnavailable(error)
            }
        };
        if cancelled() {
            return Err(FileAccessError::Cancelled);
        }
        self.refresh_exclusions(&mut cancelled)
            .map_err(|(_, _, e)| policy_error(e))?;
        if !self.matcher.includes(lexical) || self.matcher.excludes(lexical) {
            return Err(FileAccessError::Excluded);
        }
        let pin = pin()?;
        let (allowed, _) = probe::policy(
            &pin,
            &self.matcher,
            &self.exclusions,
            self.config.checkpoint_namespace,
            &mut self.target,
            &mut self.scratch.native,
            &mut cancelled,
        )
        .map_err(policy_error)?;
        if !allowed {
            return Err(FileAccessError::Excluded);
        }
        pin.into_source(cancelled)
    }

    /// Accounts for scanner-owned storage, including spare capacity.
    ///
    /// Matcher-owned heap belongs to configuration accounting. Consumer copies
    /// belong to the caller. Call only between synchronous scans; traversal
    /// peak adds at most `depth` frames with two bounded native paths each.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        size_of::<Self>()
            + self.binding_roots.capacity() * size_of::<PathBuf>()
            + self
                .binding_roots
                .iter()
                .map(|path| path.capacity())
                .sum::<usize>()
            + self.binding_parent.capacity()
            + self.include_baselines.capacity() * size_of::<Option<FileLocator>>()
            + self.exclusions.capacity() * size_of::<ExclusionRoot>()
            + self
                .exclusions
                .iter()
                .map(|r| r.missing_suffix.capacity())
                .sum::<usize>()
            + self.config.include_roots.capacity() * size_of::<PathBuf>()
            + self.config.exclusion_roots.capacity() * size_of::<PathBuf>()
            + self
                .config
                .include_roots
                .iter()
                .chain(&self.config.exclusion_roots)
                .map(|p| p.capacity())
                .sum::<usize>()
            + self.scratch.retained_bytes()
            + self.target.capacity()
            + self.directory_buffer.capacity()
            + self.walker.heap_bytes()
            + self.batch.heap_bytes()
    }

    /// Scans roots in configuration order and delivers batches synchronously.
    ///
    /// Returning false from `consume` cancels the pass. Consumers must bound any
    /// copying and check cancellation while blocked. No directory or source
    /// descriptor is held during delivery. Filesystem errors are not retried;
    /// registered reader contention waits for fair permit handoff with a 10 ms
    /// cancellation-check timeout. Handoff expiry ends the pass as incomplete
    /// after delivering collected observations. Unregistered pressure skips only
    /// the busy candidate, without waiting.
    /// Environmental backoff and scheduling belong to the worker.
    pub fn scan(
        &mut self,
        generation: u64,
        budget: &ProbeBudget,
        cancelled: impl FnMut() -> bool,
        consume: impl FnMut(&[Observation]) -> bool,
    ) -> ScanCompletion {
        self.scan_with_requests(
            generation,
            budget,
            |_| ProbeRequest::Full,
            cancelled,
            consume,
        )
    }

    /// Scans using a caller-owned bounded lookup to request presence-only evidence.
    /// Request full validation whenever admission or lifecycle validation is needed.
    pub fn scan_with_requests(
        &mut self,
        generation: u64,
        budget: &ProbeBudget,
        mut request: impl FnMut(&Path) -> ProbeRequest,
        mut cancelled: impl FnMut() -> bool,
        mut consume: impl FnMut(&[Observation]) -> bool,
    ) -> ScanCompletion {
        let mut completion = ScanCompletion {
            generation,
            complete: true,
            cancelled: false,
            observations: 0,
        };
        self.walker.clear();
        self.batch.clear();
        if cancelled() {
            completion.complete = false;
            completion.cancelled = true;
            return completion;
        }
        if let Err(error) = self.check_verification() {
            let reason = match error {
                VerificationError::Descriptors(..) => ScanReason::DescriptorExhausted,
                _ => ScanReason::VerificationUnavailable,
            };
            self.batch
                .emit(Path::new("/"), reason, error.source_error().raw_os_error());
            let _ = deliver(&mut self.batch, &mut completion, &mut consume);
            return completion;
        }
        let mut work_left = self.config.limits.work_units;
        let mut policy_available = true;
        for (index, root) in self.config.exclusion_roots.iter().enumerate() {
            if cancelled() {
                completion.cancelled = true;
                break;
            }
            match resolve_exclusion(
                root,
                &mut self.target,
                &mut self.scratch.native,
                &mut self.exclusions[index],
                &mut cancelled,
            ) {
                Ok(()) => (),
                Err((reason, error)) => {
                    policy_available = false;
                    completion.complete = false;
                    self.batch.emit(root, reason, error.raw_os_error());
                    if (reason == ScanReason::Cancelled || self.batch.is_full())
                        && !deliver(&mut self.batch, &mut completion, &mut consume)
                    {
                        break;
                    }
                }
            }
        }
        // Failed mappings never enter policy evaluation, preserving root indexes.
        let context = ProbeContext {
            config: &self.config,
            matcher: &self.matcher,
            roots: &self.exclusions,
            budget,
            policy_available,
        };
        'roots: for index in 0..self.config.include_roots.len() {
            if work_left == 0 {
                self.batch
                    .emit(&self.config.include_roots[index], ScanReason::Limit, None);
                completion.complete = false;
                break;
            }
            if completion.cancelled || cancelled() {
                completion.cancelled = true;
                break;
            }
            let root = &self.config.include_roots[index];
            match resolve_include_root(
                root,
                &mut self.target,
                &mut self.scratch.native,
                &mut self.include_baselines[index],
                self.config.checkpoint_namespace,
            ) {
                Ok((physical, locator, changed)) => {
                    if changed {
                        self.batch.emit(root, ScanReason::RootChanged, None);
                        self.batch.last_mut().locator = Some(locator);
                        completion.complete = false;
                        if self.batch.is_full()
                            && !deliver(&mut self.batch, &mut completion, &mut consume)
                        {
                            break;
                        }
                    }
                    if self.matcher.excludes_subtree(root) {
                        continue;
                    }
                    self.walker
                        .start(root, physical, locator, self.config.limits);
                }
                Err((reason, error)) => {
                    self.batch.emit(root, reason, error.raw_os_error());
                    completion.complete = false;
                }
            }
            while !self.walker.is_empty() && !completion.cancelled {
                if work_left == 0 {
                    self.batch
                        .emit(self.walker.current_path(), ScanReason::Limit, None);
                    completion.complete = false;
                    break;
                }
                if cancelled() {
                    completion.cancelled = true;
                    break;
                }
                let progress = self.walker.step(
                    &context,
                    &mut self.batch,
                    &mut self.scratch,
                    &mut self.directory_buffer,
                    &mut work_left,
                    &mut request,
                    &mut cancelled,
                );
                // Deliver positive observations and the ProbeBusy evidence before
                // ending this pass. Do not pay another handoff wait in later roots.
                if !deliver(&mut self.batch, &mut completion, &mut consume) || progress.is_break() {
                    break 'roots;
                }
            }
            if !completion.cancelled && !deliver(&mut self.batch, &mut completion, &mut consume) {
                break;
            }
        }
        if !completion.cancelled {
            let _ = deliver(&mut self.batch, &mut completion, &mut consume);
        }
        if completion.cancelled {
            completion.complete = false;
        }
        self.walker.clear();
        self.batch.clear();
        completion
    }
}
