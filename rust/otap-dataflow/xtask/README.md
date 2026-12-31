# Readme

TBD

## Conformance checks

Run `cargo xtask conformance` for native pipeline checks and the telemetry
registry preflight. Add `--base <ref>` to compare coverage and pinned release
inputs with a local revision. Use `--check semconv` to check declarations alone
or `--check embedded-ui` to observe dashboard signals on a running engine.
See the [conformance guide](../docs/conformance/README.md).
