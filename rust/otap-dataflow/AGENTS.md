# AGENTS.md - OTAP-Dataflow

Read and follow [CONTRIBUTING.md](CONTRIBUTING.md) for development guidelines,
coding conventions, and telemetry/logging rules.

All commands below assume the working directory is the repository root
(the directory containing the top-level `Makefile` and `go/`, `rust/`, `proto/`
directories).

## Markdown rules

- After editing Markdown files, run markdownlint on the changed files (requires
  Node.js/npx to be installed):

```bash
npx markdownlint-cli2 <file1.md> <file2.md>
```

## Sanity checks

After modifying any Markdown, YAML, or Python file, run:

```bash
python3 tools/sanitycheck.py
```

Fix any errors before committing.

## ASCII-only Rust source

Rust source under `rust/otap-dataflow` must be pure ASCII (no bytes > 0x7F). CI
enforces this via `tools/sanitycheck.py`, which scans `rust/otap-dataflow/**/*.rs`
and rejects non-ASCII bytes -- em dashes, curly quotes, arrows, box-drawing,
emoji, a UTF-8 BOM, and invisible/bidi Trojan-Source characters. This keeps
diffs reviewable and stops editors/LLMs from silently slipping in confusable
punctuation.

- In comments, use ASCII equivalents: `--` not an em dash, `->` not an arrow,
  `...` not an ellipsis, straight `'`/`"` quotes, and `+`/`-`/`|` for diagrams.
- In a string/char literal that genuinely needs a non-ASCII value, use a
  `\u{XXXX}` escape (e.g. `"\u{25B6}"`); the source stays ASCII while the runtime
  value is byte-identical.
- Escape hatch for a genuinely required raw non-ASCII byte: put
  `sanitycheck: allow-non-ascii-line` in a `//` comment on that line, or
  `sanitycheck: allow-non-ascii-file` in a `//` comment anywhere in the file.

## Tests

Document every test immediately above its declaration with Rust doc comments:

```rust
/// Scenario: <the behavior or condition under test>
/// Guarantees: <the observable invariant protected by the test>
```

Make both statements specific enough for a reviewer to understand the test's
intent and the behavior that must not regress without reading its implementation.

Follow [Reliable tests](CONTRIBUTING.md#reliable-tests) when writing or changing
tests, including its retry-free validation requirements.

## Engine conformance

For operator-visible changes, use the [contributor guide](CONTRIBUTING.md#engine-conformance)
to select a check. From `rust/otap-dataflow`, run `cargo xtask conformance`
with `--component FULL_URN` for one component, `--check ID` for one scenario,
or `--base REF` for the full suite and a coverage comparison.

Report which checks ran and which behaviors remain unverified. If a check
fails, compare the expectation with the documented contract before editing
the fixture. Explain any intentional change to that contract.

## Component naming conventions

When adding a new component, keep public names consistent across the module,
URN, and primary telemetry metric set. Prefer snake_case component names for
consistency. Component IDs in URNs may use lowercase letters, digits,
underscores (`_`), hyphens (`-`), and dots (`.`).

Component URNs should use:

```text
urn:otel:<component_kind>:<component_name>
```

Examples:

```text
urn:otel:receiver:journald
urn:otel:processor:transform
urn:otel:exporter:topic
```

Primary metric set names for new components should generally use:

```text
<component_kind>.<component_name>
```

Examples:

```text
receiver.journald
receiver.host_metrics
processor.transform
processor.filter
exporter.topic
exporter.azure_monitor
```

## Metric instrumentation

When adding or changing metrics, follow the
[system metrics guide](docs/telemetry/metrics-guide.md) and
[item attributes guide](docs/telemetry/item-attributes.md).

## After every Rust code change

After modifying any Rust file, run a quick compile check on the affected crate:

```bash
cd rust/otap-dataflow && cargo check -p <crate_name>
```

For broader iterative validation while you are still working, you can also run:

```bash
cd rust/otap-dataflow && cargo xtask quick-check
```

This is an iterative subset only:

- it runs structure checks, `cargo fmt --all`, and clippy on
  `--workspace --lib --bins --tests`
- it only compiles test targets with `cargo test --workspace --lib --bins
  --tests --no-run`
- it does not replace the final full `cargo xtask check`

If you touched bench targets or bench-only code, you can validate them with:

```bash
cd rust/otap-dataflow && cargo xtask check-benches
```

If you need to troubleshoot slow checks or identify compile and test hotspots,
you can run:

```bash
cd rust/otap-dataflow && cargo xtask check --diagnostics
```

Interpretation guidance for this output is documented in
[`docs/xtask-diagnostics.md`](docs/xtask-diagnostics.md).

## Changelog entries

If your Rust change is user-facing, add a changelog entry by **copying
[`.chloggen/TEMPLATE.yaml`](.chloggen/TEMPLATE.yaml)** to a new `.yaml` file
in [`.chloggen/`](.chloggen/) (e.g. `otlp-exporter-fix-data-loss.yaml`) and
filling in the fields.

Required fields: `change_type` (one of `breaking`, `deprecation`,
`new_component`, `enhancement`, `bug_fix`), `component` (must be listed in
[`.chloggen/config.yaml`](.chloggen/config.yaml)), `note`, and `issues`.

Changelog eligibility currently tracks user-facing behavior, not API
compatibility. The project does not publish crates or make an API stability
promise, so an API change alone is not a `breaking` change. Choose the entry
type that describes the user-facing impact instead.

Changelog entries are release notes for end users. Write `note` and `subtext`
in terms of observable behavior, configuration changes, and actions users must
take. Avoid implementation details such as internal refactors, type names, or
instrumentation mechanisms unless they directly affect users.

Changelog entries must use ASCII characters only. Replace typographic punctuation
and other non-ASCII characters with ASCII equivalents.

Breaking entries must include a `Migration:` section with the consumer action.
Keep `note` values to 200 characters and `subtext` to 300 characters;
`make chlog-validate` enforces these limits.

Skip the entry only when the change is not user-facing. In that case include
`chore` in the PR title.

Doc-only PRs are also excluded from the changelog requirement.

See [`.chloggen/README.md`](.chloggen/README.md) for full details.

## Crypto-provider neutrality

Rust dependencies must not select a cryptographic backend through default
features. TLS and cryptographic dependencies must use provider-neutral features
where available and defer backend selection to the workspace `crypto-*`
features.

When adding or updating crypto-related dependencies:

- disable defaults that implicitly enable Ring, AWS-LC, OpenSSL, or SymCrypt
- preserve support for `crypto-ring`, `crypto-aws-lc`, `crypto-openssl`, and
  `crypto-symcrypt` where the dependency supports them
- forward provider features through affected crates and the root package
- platform-gate provider-specific dependencies when required
- verify the relevant OpenSSL Linux and SymCrypt Windows feature sets
- inspect `cargo tree --edges normal` for unintended crypto providers

## Before finalizing changes

When all changes are ready, run the full check suite:

```bash
cd rust/otap-dataflow && cargo xtask check
```

This is the required full validation path. It runs:

- structure checks
- `cargo fmt --all`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace`

Fix any warnings or errors before committing.
