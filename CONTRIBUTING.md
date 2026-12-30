# Contributing to OTel-Arrow

## Introduction

Welcome to the OpenTelemetry Protocol with Apache Arrow project! :tada:
This repository defines and supports Golang and Rust libraries for producing and
consuming telemetry data streams using the OpenTelemetry Protocol with Apache
Arrow.

We value all contributions, whether big or small, and encourage you to join us
in improving this project. If you have questions, don't hesitate to reach out to
the OpenTelemetry community - we're here to help!

## Pre-requisites

To work with this repository, you'll need:

- **Golang:** One of the latest two Go releases. [Installation Guide](https://golang.org/doc/install)
- **Rust:** We build using the stable channel. [Installation Guide](https://www.rust-lang.org/tools/install)

## Local Run/Build

Initialize Git submodules so that the OpenTelemetry protocol references
used in building from `.proto` definitions can succeed:

```bash
git submodule update --init --recursive
```

When successful, you will find the directory `proto/opentelemetry-proto/`
populated with the OpenTelemetry protocol definition used in this repository.

### How to set up and run a local OTel-Arrow collector

See [collector/README.md](./collector/README.md) for instructions on running the
examples. See [collector/BUILDING.md](./collector/BUILDING.md) for instructions
on building a collector from local sources.

## Testing

-How to run the test suite for the repository. (TBD)

-Explanation of different types of tests (e.g., unit, integration, or
functional). (TBD)

-Tools and frameworks used for testing (TBD)

-How to interpret test results and resolve common test failures. (TBD)

-Mention code coverage expectations or reporting tools if applicable. (TBD)

### Micro Benchmarks

With certain code changes in the rust code base, running micro benchmarks to
see if there are any issues with the performance could be a good idea. In order
to do this `cargobench` label can be added to the pull request, which will
trigger the [Rust-Benchmarks](.github/workflows/rust-bench.yml) workflow.

## Contribution Guidelines

This guide outlines best practices and requirements to ensure a smooth and
effective contribution process.

### Work Only on Accepted, Assigned Issues

We welcome contributions from everyone. This rule exists to make sure your time
is well spent and your pull request can be reviewed:

- **Avoid wasted effort.** Triage confirms that a problem is real, in scope,
  and has an agreed approach before anyone writes code. Much of this project,
  especially the dataflow engine, depends on invariants (ordering, shutdown,
  backpressure, Ack/Nack) that are easier to discuss on an issue than to fix
  in review.
- **Avoid duplicate work.** Assignment shows who is working on what, so two
  contributors don't open competing pull requests for the same issue.
- **Respect reviewer capacity.** Maintainers and approvers can only review a
  limited number of pull requests. Focusing on accepted work keeps review
  times short for everyone.

Pull requests from contributors without write access must resolve an issue
that:

- has **Triage: Accepted** in the [OTel-Arrow Project](./ISSUE_TRIAGE.md), and
- is **assigned to the pull request author**.

Filing an issue does not reserve it or make it ready to work on. To volunteer,
comment on an Accepted issue and wait for a triager to assign you before
starting. If the issue is not yet Accepted, ask about it in the issue or at the
SIG meeting instead of opening a pull request.

Exempt from this requirement:

- documentation and typo fixes,
- dependency bumps, and
- test-only or CI-only fixes that do not change product behavior.

Pull requests that do not meet this requirement may be closed without review.

### Ready-for-Review Pull Request Limit for New Contributors

New contributors are currently limited to **2 open pull requests marked ready
for review at a time**. **Draft pull requests do not count toward this limit**.
This encourages a focus on quality during your first few contributions and
gives you time to incorporate feedback before submitting more work for review.

If this limit is restricting your contributions, please approach a maintainer
to request being added to the exclusion list.

Contributors with write access, including approvers and maintainers, have no
ready-for-review pull request limit. Becoming an approver or maintainer is
another path to contributing without this limit. See the
[OpenTelemetry community membership guide](https://github.com/open-telemetry/community/blob/main/guides/contributor/membership.md)
for role requirements and how to become an approver or maintainer.

### Adhering to Coding Standards

All contributions must align with the project's coding standards and guidelines.
These standards ensure consistency, readability, and maintainability of the
codebase. Please review the following:

- Use clear and concise naming conventions for variables, functions, and files.
- Run linters or formatters where applicable to maintain consistent code style.

### Writing Meaningful Commit Messages

Commit messages are essential for understanding the history and context of
changes. Follow these tips for writing effective commit messages:

- Use the conventional commit format:

Examples of `<type>`: `feat` (new feature), `fix` (bug fix), `docs`
(documentation updates), `test` (test-related updates), etc.

- Include a brief description of what and why, avoiding overly technical jargon.
- Use present-tense verbs, e.g., "Add" instead of "Added."

### Changelog entries

This repository maintains two changelogs - [`go/CHANGELOG.md`](./go/CHANGELOG.md)
for the Go tree and
[`rust/otap-dataflow/CHANGELOG.md`](./rust/otap-dataflow/CHANGELOG.md) for the
Rust tree. Both are managed with
[`chloggen`](https://github.com/open-telemetry/opentelemetry-go-build-tools/tree/main/chloggen).
Entries live alongside the code they describe:

- Go changes: [`go/.chloggen/`](./go/.chloggen/)
- Rust changes: [`rust/otap-dataflow/.chloggen/`](./rust/otap-dataflow/.chloggen/)

Every PR with a user-facing change must add at least one YAML entry in the
appropriate directory. Copy the `TEMPLATE.yaml` in the appropriate
`.chloggen/` directory to a new `.yaml` file (e.g.
`arrow-encoder-fix-null-handling.yaml`) and fill in the fields
(`change_type`, `component`, `note`, `issues`).

Changelog eligibility currently tracks user-facing behavior, not API
compatibility. The project does not publish crates or make an API stability
promise, so an API change alone is not a `breaking` change. Choose the entry
type that describes the user-facing impact instead.

You can validate or preview entries locally:

```bash
make chlog-install                       # one-time install
make chlog-validate
make chlog-preview                       # optional: render without writing
```

See [`go/.chloggen/README.md`](./go/.chloggen/README.md) and
[`rust/otap-dataflow/.chloggen/README.md`](./rust/otap-dataflow/.chloggen/README.md)
for the full guide and the allowed `component:` values (defined in the
`config.yaml` of each directory).

**Skipping a changelog entry.** Use any of the following when the change is
not user-facing (build chores, internal refactors, doc-only edits, dev-only
dependency bumps):

- Include `chore` in the PR title.
- Apply the `chore` label (for maintainers).
- Apply the `skipchangelog` label (for maintainers).
- Documentation-only PRs (all changed files are under a `docs/` or `rfcs/`
  directory).
- PRs confined to `rust/contrib/` -- those independently scoped projects ship
  no repository changelog, so there is no changelog to write an entry into. A
  PR that also touches a released module (for example `rust/otap-dataflow/`)
  is *not* exempt, even if the bulk of the change is under `rust/contrib/`.
- For dependency-update PRs: Renovate auto-applies the `dependencies` label
  and bot-authored PRs are exempt.

Note: runtime dependency bumps that ship in a released binary or library
should still get a changelog entry, since downstream consumers may care.

The [`changelog` workflow](./.github/workflows/changelog.yml) enforces this on
pull requests targeting `main`.

### Including Tests for New Features or Bug Fixes

Testing is crucial to ensure code reliability. When contributing:

- Write unit tests for new features and bug fixes.
- Document every test immediately above the test declaration with:

  ```text
  <comment> Scenario: <the behavior or condition under test>
  <comment> Guarantees: <the observable invariant protected by the test>
  ```

  Use the language's customary comment syntax. Keep both statements specific
  enough that a reviewer can understand the test's intent and the behavior that
  must not regress without reading its implementation.
- Run the test suite before submitting a pull request to verify changes.
- Ensure test coverage remains high, and add tests for edge cases when applicable.

### Writing Reliable Tests

Tests must pass independently and alongside other tests, without depending on
execution order, machine speed, or unrelated global state.

- Wait for observable readiness and completion, not a fixed sleep or an assumed
  scheduler order. Bound waits so a regression fails rather than hangs.
- Control inputs, clocks, and randomness where possible. Assert the documented
  contract, not incidental ordering or a lucky random outcome.
- Give each test its own resources and measure only the operation under test;
  process-wide counters can include unrelated work.
- Stop and join background work, propagate its failures, and clean up fixtures.
- Fix the cause of intermittent failures. Extra retries, longer sleeps, and
  weaker assertions are not substitutes for a reliable test.

Rust contributors must follow the detailed
[reliable test guidelines](rust/otap-dataflow/CONTRIBUTING.md#reliable-tests).

### Community Standards and Style Guides

This project adheres to the OpenTelemetry community's standards. Please ensure
you:

Follow the [Code of
Conduct](https://github.com/open-telemetry/community/blob/main/code-of-conduct.md).

Follow the [OpenTelemetry Generative AI Contribution
Policy](https://github.com/open-telemetry/community/blob/main/policies/genai.md).

Align with any specific style guides, such as [Go Style
Guide.](https://google.github.io/styleguide/go/)

### Contributor License Agreement (CLA)

Before contributing, you may need to sign a Contributor License Agreement (CLA).
This ensures that the community can freely use your contributions.

Instructions for signing the CLA:

Visit [OpenTelemetry CLA
Portal](https://docs.linuxfoundation.org/lfx/easycla/contributors) and follow
the steps to sign electronically.

## Further Help

If you have any questions or run into issues:

Our Slack channel is [#otel-arrow](https://cloud-native.slack.com/archives/C07S4Q67LTF)
on CNCF Slack. If you are new to the CNCF Slack community, you can
[create an account](https://slack.cncf.io/).

## Filing Issues

We track bugs, feature requests, and project tasks in
[GitHub Issues](https://github.com/open-telemetry/otel-arrow/issues).

 **Please pick the right channel:**

- Bug, feature, or task: file an issue using the appropriate
  [template](https://github.com/open-telemetry/otel-arrow/issues/new/choose).
- Usage question or open-ended discussion: prefer the CNCF Slack channel
  [#otel-arrow](https://cloud-native.slack.com/archives/C07S4Q67LTF)
  over filing an issue.
- Security vulnerability: **DO NOT file a public issue.** Follow
  [SECURITY.md](./SECURITY.md) to report privately.

### Bug reports

Use the
[Bug Report template](https://github.com/open-telemetry/otel-arrow/issues/new?template=bug_report.yaml).
A good bug report lets anyone reproduce the problem without further
back-and-forth. The template prompts for the version, affected
component(s), steps to reproduce, expected vs. actual behavior,
environment, and logs - please fill in as many fields as apply. **Minimal,
self-contained reproductions are required for all bug reports.** If a minimal
repro is not viable, an explanation must be provided in the description.

### Feature requests and proposals

Use the
[Feature Request template](https://github.com/open-telemetry/otel-arrow/issues/new?template=feature_request.yaml).
Focus on the use case and the problem you are solving, not a specific
implementation, and keep the issue concise (see
[Keep Issues, PR Descriptions, and Comments Concise](#keep-issues-pr-descriptions-and-comments-concise)).
For larger changes that need design consensus (new components, protocol
changes, breaking changes), open a design PR instead of pasting a full
specification into an issue body, and link a brief tracking issue. Use the
[RFC process](./rust/otap-dataflow/rfcs/README.md) for OTAP-Dataflow designs,
`docs/` or the relevant component directory for other repository designs, or an
[OTEP](https://github.com/open-telemetry/opentelemetry-specification/blob/main/oteps/README.md)
for cross-SIG specification changes.

### Tasks and other issues

Use the
[Task template](https://github.com/open-telemetry/otel-arrow/issues/new?template=task.yaml)
for internal work items (refactors, CI, tooling), or the
[Other template](https://github.com/open-telemetry/otel-arrow/issues/new?template=other.yaml)
if none of the above fit.

### What happens after you file

New issues are picked up by triagers, who apply labels, ask clarifying
questions if needed, and decide whether the issue is ready to work on or
needs SIG discussion. The full process - including how to volunteer to
work on an open issue - is described in
[ISSUE_TRIAGE.md](./ISSUE_TRIAGE.md).

Do not start work until the issue is Accepted and assigned to you; see
[Work Only on Accepted, Assigned Issues](#work-only-on-accepted-assigned-issues).

## Our Development Process

### Code review is shared work

Reviewing is part of contributing, not work reserved for approvers and
maintainers. Regular contributors should budget time to review peer changes,
and reviews from non-approvers are encouraged and treated as meaningful
technical input.

Component ownership metadata identifies contributors who can provide domain
review for OTAP Dataflow crates and nodes. An approver or maintainer approval
is still required to merge. See the [code review policy](./CODE_REVIEW.md) for
review expectations, role boundaries, and ownership maintenance.

### How to Receive Comments

- If the PR is not ready for review, please put `[WIP]` in the title or mark it
  as draft.
- Make sure CLA is signed and all required CI checks are clear.
- Submit small, focused PRs addressing a single concern/issue. See
  [Keep Pull Requests Small and Incremental](#keep-pull-requests-small-and-incremental)
  below for the expectations this project applies.
- Make sure the PR title reflects the contribution.
- Write a concise summary (1 to 2 paragraphs) that helps understand the change,
  using collapsible `<details>` sections for long logs, tables, or benchmarks.
  See
  [Keep Issues, PR Descriptions, and Comments Concise](#keep-issues-pr-descriptions-and-comments-concise).
- Include usage examples in the summary, where applicable.
- Include benchmarks (before/after) in the summary, for contributions that are
  performance enhancements.

### Keep Pull Requests Small and Incremental

This repository has a limited pool of reviewers and approvers, and PR volume
is high. The guiding rule is **reviewability**: a PR should be small enough
and cohesive enough that a single reviewer can give every part close
attention in one sitting. This expectation applies regardless of whether the
change was authored manually or with AI assistance.

Hard-to-review PRs tend to be approved on the strength of the parts a
reviewer was able to read closely, while the rest receives a pass, which
slowly erodes long-term quality. Small, single-purpose PRs are the default
because they are the easiest to review well; larger PRs are fine when the
change is genuinely cohesive and clearly scoped.

**Guidelines:**

- **One concern per PR.** A PR should do one thing: add a config type, wire
  a no-op, implement one behavior, fix one bug, perform one refactor. If
  the description needs the word "and", consider splitting.
- **Use diff size as a signal, not a limit.** As a rough heuristic, PRs
  beyond ~400 lines of meaningful diff (excluding generated code,
  lockfiles, vendored data, and test fixtures) are worth a second look to
  see whether they can be split. Larger PRs are welcome when the change is
  cohesive (e.g. a single mechanical refactor, or a tightly-coupled set of
  edits that only make sense together); the description should briefly
  explain why the change is best reviewed as one unit.
- **Separate mechanical changes from logic changes.** Renames, reformats,
  file moves, and dependency bumps belong in their own PRs, not bundled
  with behavioral changes.
- **Build new features incrementally.** A typical sequence is:
  1. Introduce the crate / module skeleton in the right location.
  2. Add configuration types (serde, validation, tests) wired as a no-op.
  3. Integrate the no-op into the pipeline / runtime.
  4. Add behavior in small, independently reviewable slices, each with
     tests.
  5. Documentation and examples.
- **Use a tracking issue** for multi-PR features so the overall design and
  progress remain visible to reviewers across the sequence of PRs.

Reviewers may ask authors to split a PR when it is hard to review
thoroughly -- for example, when it bundles unrelated changes or is large
enough that no single reviewer can give every component close attention.
A large but cohesive PR with a clear scope and a description explaining
why it is reviewed as one unit is fine.

### Keep Issues, PR Descriptions, and Comments Concise

GitHub issues, PR descriptions, and comment threads are for human discussion,
whether written manually or with AI assistance. Long documents pasted into
descriptions or comments are hard to read, force excessive scrolling, and lack
inline review or diff history.

**Guidelines:**

- **Lead with 1 to 2 short paragraphs.** State the problem, decision, or change
  up front so a reader can grasp the point without scrolling.
- **Collapse supporting details.** Put logs, benchmark tables, command output,
  and extended breakdowns inside `<details><summary>...</summary></details>`
  blocks instead of expanding them inline.
- **Put large proposals, specs, and evidence in Markdown files.** Review
  substantial designs in pull requests so reviewers can leave line-anchored
  comments and track revisions:
  - OTAP-Dataflow designs: follow the
    [RFC process](./rust/otap-dataflow/rfcs/README.md) in
    `rust/otap-dataflow/rfcs/` and keep the tracking issue brief.
  - Repository-wide proposals, specs, or supporting evidence (such as
    benchmarks or conformance reports): check them in under `docs/` or the
    relevant component directory and link to them from the issue or PR.
  - Cross-SIG OpenTelemetry specification changes: use the
    [OTEP process](https://github.com/open-telemetry/opentelemetry-specification/blob/main/oteps/README.md).
- **Keep agent-oriented artifacts in files.** Detailed context, checklists, or
  specs meant primarily for AI agents belong in checked-in files (for example
  under `docs/`, `rfcs/`, or `.github/skills/`), not in GitHub issue or PR
  descriptions.

### How to Get PRs Merged

A PR is considered to be ready to merge when:

- It has received approval from at least one Approver / Maintainer.
- Major feedback is resolved.

Any Maintainer can merge the PR once it is ready to merge. Note, that some PRs
may not be merged immediately if the repo is in the process of a release and the
maintainers decided to defer the PR to the next release train. Also, maintainers
may decide to wait for more than one approval for certain PRs, particularly ones
that are affecting multiple areas, or topics that may warrant more discussion.

### Using Stacked pull requests

Stacked pull requests are a [github feature](https://docs.github.com/en/pull-requests/how-tos/stacked-pull-requests)
for managing a series of related changes that need to be merged in sequence.
Stacked PRs allow fast navigation between related PRs which helps reviewers and
also automates workflows like rebasing multiple branches in a stack at one time.

At the time of writing, Stacked PRs cannot be built from branches in a fork,
and so this feature can only be used by contributors with access to create
branches in open-telemetry/otel-arrow. Contributors with access are encouraged
to try them.

Before using, be aware of the following rules regarding branches:

- Even users with access can only push to branches prefixed with their github
  user. Two patterns are accepted: `<user>/**/*` and `<user>-*`".
- Branches must be published to open-telemetry/otel-arrow to create a stack
- Branch names are case sensitive, so github user `JohnDoe` cannot create
  `johndoe/mystack`

Some tips:

- Group branches in a stack via a common prefix for easy garbage collection
  later e.g. `johndoe/feature1/pr1` and `johndoe/feature1/pr2`.
- Use the gh cli to work with stacks
  - The `--remote` flag is available on most commands to set the remote to your
    upstream
  - `gh stack rebase` will rebase all branches in the stack so that the tip of
    each branch is in the history of the next one in the stack
  - `gh stack modify` can rename, reorder, add, or remove branches in the stack
  - `gh stack submit` opens a TUI to submit PRs. Be aware that data provided in
      the TUI is ephemeral and if the command fails for any reason it will be
      lost. It is recommended to write PR desccriptions out of the TUI and copy
      them in or open PRs in draft first with the default template/commit
      message and then fill descriptions in the UI.

### Repository background

The OpenTelemetry Protocol with Apache Arrow project was initially developed in
the `github.com/f5/otel-arrow-adapter` repository.  At the time of the
[OpenTelemetry donation][DONATION], this repository was a construction of
original code and code copied from the [OpenTelemetry Protocol with Apache Arrow
Collector][OACGH], which is a fork of the [OpenTelemetry Collector][OTCGH], as
part of [our development process][DEVPROCESS].

### Source locations

This repository contains the OpenTelemetry Protocol with Apache Arrow
definition and our Rust and Golang reference implementations.

Exporter and receiver components for the [OpenTelemetry Collector][OTCDOCS] were
developed in parallel, maintained in this repository through release v0.24.0,
and now they are included in release of the OpenTelemetry Collector-Contrib
repository.

- [Exporter][EXPORTER]: Send telemetry data using OpenTelemetry Protocol with
      Apache Arrow
- [Receiver][RECEIVER]: Receive telemetry data using OpenTelemetry Protocol with
      Apache Arrow.

Historically, the exporter and receiver components were forked from the
Collector's core [OTLP Exporter][OTLPEXPORTER] and [OTLP
Receiver][OTLPRECEIVER], and the original branch history is now archived in the
[OpenTelemetry Protocol with Apache Arrow Collector][OACGH] repository.

### How to change the protobuf specification

To (re)generate the ArrowStreamService gRPC service, you need to install the
`protoc` compiler and the `protoc-gen-grpc` plugin.

```shell
go install google.golang.org/protobuf/cmd/protoc-gen-go@v1.28
go install google.golang.org/grpc/cmd/protoc-gen-go-grpc@v1.2
export PATH="$PATH:$(go env GOPATH)/bin"
./proto/generate.sh
```

Once the `*.pb.go` files are generated, you need to replace the content of the
`api/collector/arrow/v1` directory by the generated files present in the
`./proto/api/collector/arrow/v1` directory.

### Releasing this repository

See the instructions in [RELEASING.md][].

### Local development issues: Rust

See the `otap-dataflow`-specific [CONTRIBUTING][OTAPDATAFLOWCONTRIBUTING].

[OTAPDATAFLOWCONTRIBUTING]: ./rust/otap-dataflow/CONTRIBUTING.md

### Local development issues: Golang

This repository contains a top-level `go.work` file.  This enables the Go
modules defined here to avoid relative replace statements, which interfere with
the ability to run them via simple `go install` and `go run` commands.  The
`go.work` file names all the module definitions inside this repository and
allows them all to be used at once during local development.

### Upgrading the collector used for testing

The OTAP components are tested using the upstream OpenTelemetry Collector
Contrib distribution rather than a collector generated in this repository. The
distribution version is pinned in the top-level `Dockerfile`
(`FROM otel/opentelemetry-collector-contrib:<tag>@sha256:<digest>`) and is kept
up to date automatically by Renovate (see
[`.github/renovate.json5`](./.github/renovate.json5), which enables
`docker:pinDigests`). To upgrade manually, edit the tag and digest on that
`FROM` line. See [collector/BUILDING.md](./collector/BUILDING.md) for details.

## Project Team

### Maintainers

- [Albert Lockett](https://github.com/albertlockett), F5
- [Drew Relmas](https://github.com/drewrelmas), Microsoft
- [Jake Dern](https://github.com/JakeDern), F5
- [Joshua MacDonald](https://github.com/jmacd), Microsoft
- [Lalit Kumar Bhasin](https://github.com/lalitb), Microsoft
- [Laurent Qu&#xE9;rel](https://github.com/lquerel), F5
- [Utkarsh Umesan Pillai](https://github.com/utpilla), Microsoft

For more information about the maintainer role, see the [community
repository](https://github.com/open-telemetry/community/blob/main/guides/contributor/membership.md#maintainer).

### Approvers

- [Aaron Marten](https://github.com/AaronRM), Microsoft
- [Cijo Thomas](https://github.com/cijothomas), Microsoft
- [Gokhan Uslu](https://github.com/gouslu), Microsoft

For more information about the approver role, see the [community
repository](https://github.com/open-telemetry/community/blob/main/guides/contributor/membership.md#approver).

### Triagers

- [Ben Du](https://github.com/bendu), Microsoft
- [Chanly Ly](https://github.com/c1ly), F5
- [Dipanshu Singh](https://github.com/Dipanshusinghh)
- [Maksat Maratov](https://github.com/maksmara), Microsoft
- [Pierre Mariani](https://github.com/pmariani), Microsoft

For more information about the triager role, see the [community
repository](https://github.com/open-telemetry/community/blob/main/guides/contributor/membership.md#triager).

### Emeritus

- [Alex Boten](https://github.com/codeboten), Approver
- [Lei Huang](https://github.com/v0y4g3r), Approver
- [Moh Osman](https://github.com/moh-osman3), Approver
- [Tom Tan](https://github.com/ThomsonTan), Triager

[RELEASING.md]: ./RELEASING.md
[OTCDOCS]: https://opentelemetry.io/docs/collector/
[OTCGH]: https://github.com/open-telemetry/opentelemetry-collector
[OACGH]: https://github.com/open-telemetry/otel-arrow-collector
[EXPORTER]:
    https://github.com/open-telemetry/opentelemetry-collector-contrib/blob/main/exporter/otelarrowexporter/README.md
[RECEIVER]:
    https://github.com/open-telemetry/opentelemetry-collector-contrib/blob/main/receiver/otelarrowreceiver/README.md
[DONATION]: https://github.com/open-telemetry/community/issues/1332
[DEVPROCESS]: https://github.com/open-telemetry/otel-arrow-collector/issues/48
[OTLPRECEIVER]:
    https://github.com/open-telemetry/opentelemetry-collector/receiver/otlpreceiver
[OTLPEXPORTER]:
    https://github.com/open-telemetry/opentelemetry-collector/exporter/otlpexporter
