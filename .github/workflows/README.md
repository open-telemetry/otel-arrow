# CI strategy

This directory contains the repository's main CI workflows:

- [`rust-ci.yml`](rust-ci.yml): Rust validation.
- [`contrib-integration.yml`](contrib-integration.yml): Path-aware contrib
  integration tests called by Rust CI.
- [`go-ci.yml`](go-ci.yml): Go validation and CodeQL.
- [`repo-lint.yaml`](repo-lint.yaml): Repository lint, cargo-deny, and sanity checks.
- [`rust-audit.yml`](rust-audit.yml): Default-branch cargo-deny monitoring and
  automated dependency tracking issues for both Rust workspaces.
- [`changelog.yml`](changelog.yml): Changelog validation.
- [`owner-coverage.yml`](owner-coverage.yml): Advisory contrib-owner coverage
  through owner-authorship or approval; red when missing, but not required.
  Snapshots refresh on PR updates or write-access manual dispatch, not reviews.
  Keeping branches current with `main` is good practice; pushing the resulting
  commits also refreshes coverage. See [owner coverage](../../CODE_REVIEW.md#advisory-owner-coverage).
- [`post-merge-actions.yml`](post-merge-actions.yml): Shared Rust cache warming.

## Event model

| Event | Rust | Go | Repository |
| --- | --- | --- | --- |
| Pull request | Required and non-required jobs | Required jobs | Lint, cargo-deny, and changelog |
| Merge queue | Required jobs and coverage | Required jobs | Lint, cargo-deny, and changelog |
| Merge to `main` | Shared-cache maintenance and dependency monitoring | CodeQL | - |
| Daily schedule | Dependency monitoring | - | - |

Pull requests provide broad feedback. Merge-queue runs validate what is
required for merging and upload complete Rust and Go coverage for the commit
that will reach `main`. Post-merge workflows avoid repeating validation that
already passed in the merge queue.

## Required checks

The aggregate Rust and Go status jobs define required validation through their
`needs` lists. Treat those lists as the source of truth when adding or removing
required jobs. New external integration jobs can remain non-required while
their reliability is established.

Repo Lint's `deny` jobs provide non-blocking dependency feedback for both Rust
workspaces. The required `sanity` check runs independently; `skipdeny` is no
longer needed.

Rust-Audit runs cargo-deny daily, after dependency or audit configuration changes
on `main`, and on manual dispatch. It checks advisories,
licenses, bans, and sources, maintaining one open tracking issue per failing
workspace rather than blocking unrelated PRs. Repeated failures refresh the
issue body without posting comments; passing checks close the issue. A later
regression creates a new issue. Audit failures still make Rust-Audit red.
Manual audits can run on any branch and update or close the same tracking issues
as scheduled audits. PR runs remain read-only.

Tracking issues include per-check error counts, affected crate
versions, advisory links, upgrade guidance, branch/commit/timestamp context, and
expandable diagnostic notes with dependency paths and CVSS vectors when available.
Reports show up to 20 failing diagnostics and bound issue-body size. When warnings
are present, a link points to their details in the full report. The full JSON diagnostics
and stdout are retained as a workflow artifact
for 30 days. An issue is only resolved after a complete, passing scan.

## SQL checkpoint mount qualification

Partition 1 of the required `test_required_linux` job reuses its ordinary
suite's extracted nextest binaries and metadata to explicitly select the ignored
`checkpoint::tests::same_storage_mounted_at_different_paths_has_one_owner` test.
This adds no archive download or extraction and remains gated by the required
Linux test status. All three partitions retain their ordinary suite coverage.
Ordinary test runs report it as ignored, rather than silently passing without
mount inputs.

`tools/test-sql-checkpoint-mounts.sh` creates two real bind mounts of one fresh
backing directory inside a private mount namespace. It checks distinct mount
IDs and matching device/inode identity, prints mount evidence, and runs the
supplied command as the invoking user. Run the helper directly as a non-root user,
not with `sudo`; root invocation is rejected. Linux util-linux tools and
passwordless sudo for namespace/mount setup and teardown are required. Missing
prerequisites, failed setup, missing test selection, and invalid mount inputs fail
qualification.
Cleanup unmounts only the fixture's two mounts and removes only its temporary
directory. The helper propagates the supplied command's exit status; the test
runner must enforce selection with `--no-tests=fail`.
The local recipe assumes a standard HOME-based Rust installation; sudo does not
preserve custom `CARGO_HOME` or `RUSTUP_HOME` settings.

For local qualification, create a scraper-only nextest archive and run the
same exact selection as CI:

```bash
cd rust/otap-dataflow
cargo nextest archive --locked -p otel-arrow-dfe-scraper \
  --archive-file scraper-tests.tar.zst
mkdir -p target/sql-mount-tests
bash ../../tools/test-sql-checkpoint-mounts.sh \
  cargo nextest run --archive-file scraper-tests.tar.zst \
  --extract-to "$PWD/target/sql-mount-tests" \
  --run-ignored only --no-tests=fail --retries 0 \
  -E 'package(=otel-arrow-dfe-scraper) & test(=checkpoint::tests::same_storage_mounted_at_different_paths_has_one_owner)'
```

The test covers process-level exclusion, durable cursor resume, orphan cleanup,
and ownership generations through local mount aliases. It does not qualify
distributed or NFS fencing; symlinks and independent directories are not valid
substitutes.

## Contrib integration tests

Contrib components declare platform-specific integration tests in a
`ci/integration-test.json` file next to the component. The shared
`contrib-integration.yml` workflow discovers manifests affected by a pull
request, executes each selected component entry point on its declared runner,
uploads failure diagnostics, and reports one stable status to Rust CI.

Each manifest contains:

- a repository-unique `id` and display `name`;
- the GitHub-hosted `runner`, expected `platform`, and `timeout_minutes`;
- whether failures are `required` or advisory;
- component-owned `paths` that select the test; and
- a `command` array executed without a shell wrapper.

The command receives `OTEL_ARROW_INTEGRATION_ARTIFACT_DIR` and should write
diagnostic logs there when useful. Its exit status preserves the component's
existing CI success semantics. An optional `cleanup` command array runs after
the primary command, including on failure.

Supported runner labels are `ubuntu-latest`, `ubuntu-24.04`,
`windows-latest`, and `macos-latest`. Discovery rejects other labels and
runner/platform mismatches.

Changes to the shared workflow, discovery and execution scripts, the
otap-dataflow workspace manifests, lockfile, or contrib-nodes crate manifest
select every registered integration test. Advisory tests run on pull requests
but are omitted from merge-queue runs.

## Caching and artifacts

- Pull-request and merge-queue jobs restore shared Rust caches without writing
  them.
- Post-merge jobs on trusted `main` own required Linux and Windows cache
  updates.
- Exact cache hits skip compilation; misses and fallback restores warm a new
  cache.
- Caches provide reusable inputs across runs.
- Workflow artifacts distribute nextest archives to test partitions within one
  run.
