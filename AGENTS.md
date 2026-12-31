# Agent Instructions

If working on Rust code (i.e., the `rust/` directory), read and follow all
instructions in [rust/otap-dataflow/AGENTS.md](rust/otap-dataflow/AGENTS.md).

You can find other available skills at [.github/skills/](.github/skills/).

## Before starting work

Unless the person you are working for has write access or the change is
exempt, do not write code or open a pull request for an issue unless it has
**Triage: Accepted** and is **assigned to that person**. Filing an issue does
not reserve it. This protects contributors from wasted or duplicate work on
unagreed scope. If either condition is not met, stop and tell the user to
volunteer on the issue and wait for a triager to assign them. See
[Work Only on Accepted, Assigned Issues](CONTRIBUTING.md#work-only-on-accepted-assigned-issues)
for exemptions.

## Reviewing changes

When reviewing a pull request, follow
[rust/otap-dataflow/docs/ai/ai-assisted-pr-review.md](rust/otap-dataflow/docs/ai/ai-assisted-pr-review.md).
It describes what matters in an OTAP Dataflow review for both human and agent
reviewers: architectural invariants, runtime and performance characteristics,
bounded resources, backpressure, correctness, semantic fidelity, test adequacy,
and security.

## GitHub issues, PR descriptions, and comments

Write GitHub text for human readers. Follow
[Keep Issues, PR Descriptions, and Comments Concise](CONTRIBUTING.md#keep-issues-pr-descriptions-and-comments-concise)
and the
[OpenTelemetry Generative AI Contribution Policy](https://github.com/open-telemetry/community/blob/main/policies/genai.md):

- Keep the visible body of an issue description, PR description, or comment to
  1 to 2 short paragraphs.
- Move supporting tables, benchmark outputs, logs, or file-by-file breakdowns
  into `<details><summary>...</summary></details>` blocks.
- Do not paste multi-section design specs, RFCs, or agent-oriented context into
  issue bodies, PR descriptions, or comments. Write substantial proposals and
  supporting evidence as Markdown files reviewed in PRs
  ([`rust/otap-dataflow/rfcs/`](rust/otap-dataflow/rfcs/README.md), `docs/`, or
  an OTEP for cross-SIG spec changes) and link to them from a short tracking
  issue.

## ASCII-only source

Rust source under `rust/otap-dataflow` must be ASCII-only; CI
(`tools/sanitycheck.py`) rejects non-ASCII bytes in those `.rs` files. See
[rust/otap-dataflow/AGENTS.md](rust/otap-dataflow/AGENTS.md#ascii-only-rust-source).

## Tests

Document every test immediately above its declaration using the language's
customary comment syntax:

```text
<comment> Scenario: <the behavior or condition under test>
<comment> Guarantees: <the observable invariant protected by the test>
```

Make both statements specific enough for a reviewer to understand the test's
intent and the behavior that must not regress without reading its implementation.

Author tests that pass independently and alongside other tests, without relying
on execution order, machine speed, or unrelated global state. Follow
[Writing Reliable Tests](CONTRIBUTING.md#writing-reliable-tests) and, for Rust,
the detailed
[reliable test guidelines](rust/otap-dataflow/CONTRIBUTING.md#reliable-tests).

## Changelog entries

If your change is user-facing, add a changelog entry by **copying
`TEMPLATE.yaml`** in the appropriate `.chloggen/` directory to a new `.yaml`
file (e.g. `arrow-encoder-fix-null-handling.yaml`) and filling in the fields.

- Go changes: copy [`go/.chloggen/TEMPLATE.yaml`](go/.chloggen/TEMPLATE.yaml)
  to a new file in [`go/.chloggen/`](go/.chloggen/).
- Rust changes: copy
  [`rust/otap-dataflow/.chloggen/TEMPLATE.yaml`](rust/otap-dataflow/.chloggen/TEMPLATE.yaml)
  to a new file in
  [`rust/otap-dataflow/.chloggen/`](rust/otap-dataflow/.chloggen/).

Required fields: `change_type` (one of `breaking`, `deprecation`,
`new_component`, `enhancement`, `bug_fix`), `component` (must be listed in the
directory's `config.yaml`), `note`, and `issues`.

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

Skip the entry only when the change is not user-facing (build chores, internal
refactors, dev-only dependency bumps). In that case include
`chore` in the PR title.

Doc-only PRs are also excluded from the changelog requirement.

See [`CONTRIBUTING.md`](CONTRIBUTING.md#changelog-entries) for full details.
