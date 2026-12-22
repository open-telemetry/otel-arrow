# Readme

TBD

## Conformance checks

Run `cargo xtask conformance` for native pipeline checks and the telemetry
registry preflight. Add `--base <ref>` to compare coverage and pinned release
inputs with a local revision. Use `--check semconv` to check declarations,
`--check embedded-ui` to observe dashboard signals or `--check retry-recovery`
to verify recovery after a transient export refusal.
The [YAML scenarios](../crates/conformance/scenarios/README.md) also cover
OTAP wire fidelity, backpressure on fan-out and both routers, and graceful drain.
Reports separate required conditions (`establish`), assertions (`expect`)
and optional diagnostics (`observe`). Inconclusive and failed checks both
exit unsuccessfully.
Use `cargo xtask conformance --help` for individual check IDs.
See the [conformance guide](../docs/conformance/README.md).
