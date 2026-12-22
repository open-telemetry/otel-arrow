# Readme

TBD

## Conformance checks

Run `cargo xtask conformance` for native pipeline checks and the telemetry
registry preflight. Add `--base <ref>` to compare coverage and pinned release
inputs with a local revision. Use `--check semconv` to check declarations,
`--check embedded-ui` to observe dashboard signals or `--check retry-recovery`
to verify recovery after a transient export refusal.
See the [conformance guide](../docs/conformance/README.md).
