# Regression cases

Each case links an operator-visible failure to a check in the [catalog](checks.yaml).
Use the [review instructions](../ai/ai-assisted-pr-review.md) and
[design principles](../design-principles.md) to assess risks beyond these checks.

| Case | Why it mattered | How to recognize a recurrence |
| --- | --- | --- |
| [Receiver context declarations][4814] | Adding a receiver that declared new context keys could require an engine restart. Changing a Kafka client ID left the declarations unchanged and missed the regression. | The [syslog fixture][live] adds, changes and removes the receiver while the observer keeps serving. [Rejected updates][rejection] must preserve the committed pipeline. See [the correction][4860]. |

[4814]: https://github.com/open-telemetry/otel-arrow/pull/4814#issuecomment-7050737097
[4860]: https://github.com/open-telemetry/otel-arrow/pull/4860
[live]: ../../crates/conformance/src/live.rs
[rejection]: ../../crates/conformance/src/reconfiguration.rs
