# Regression cases

Each case links an operator-visible failure to a check in the [catalog](checks.yaml).
Use the [review instructions](../ai/ai-assisted-pr-review.md) and
[design principles](../design-principles.md) to assess risks beyond these checks.

| Case | Why it mattered | How to recognize a recurrence |
| --- | --- | --- |
| [Receiver context declarations][4814] | Adding a receiver that declared new context keys could require an engine restart. Changing a Kafka client ID left the declarations unchanged and missed the regression. | The [syslog fixture][live] adds, changes and removes the receiver while the observer keeps serving. [Rejected updates][rejection] must preserve the committed pipeline. See [the correction][4860]. |
| [Fan-out under load][2225] | Refusing data at the in-flight limit could lose a record that ingress would never retry. | The [fan-out scenario][fanout] holds one backend, observes throttling and counts each ID at both destinations after release. |
| [One saturated route][4536] | A busy destination could refuse data while other routes stayed idle. Saturating all routes missed the asymmetric case. | The [content][content] and [type][signal] router scenarios require admission to pause with one full route and pending input while control traffic continues. Every ID must arrive once after release. |
| [Structured log bodies][4218] | Arrays and maps could disappear during serialization. In-memory tests skipped the wire path. | The [wire scenario][logs] compares typed logs before and after a real OTAP exporter and receiver. |

[4814]: https://github.com/open-telemetry/otel-arrow/pull/4814#issuecomment-7050737097
[4860]: https://github.com/open-telemetry/otel-arrow/pull/4860
[2225]: https://github.com/open-telemetry/otel-arrow/pull/2225
[4536]: https://github.com/open-telemetry/otel-arrow/pull/4536
[4218]: https://github.com/open-telemetry/otel-arrow/pull/4218
[live]: ../../crates/conformance/src/live.rs
[rejection]: ../../crates/conformance/src/reconfiguration.rs
[fanout]: ../../crates/conformance/scenarios/backpressure-fanout.yaml
[content]: ../../crates/conformance/scenarios/backpressure-content-router.yaml
[signal]: ../../crates/conformance/scenarios/backpressure-type-router.yaml
[logs]: ../../crates/conformance/scenarios/wire-fidelity.yaml
