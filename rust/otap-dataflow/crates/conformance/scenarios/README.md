# Authoring a conformance scenario

A scenario describes a deployment, the workload, and the evidence that must
survive a specific operating condition. The [catalog](../../../docs/conformance/checks.yaml)
names each check and the component URNs that select it. The same deployment runs
in the full suite, in component runs, and when selected with `--check`.

For live reconfiguration, use the [fixture guide](../fixtures/README.md).

## Behavior checks

The catalog selects a Rust runner with `scenario`. Its key selects a file in
this directory. For example, `wire-fidelity` loads [wire-fidelity.yaml](wire-fidelity.yaml).
Run it with `cargo xtask conformance --check wire-fidelity --open` from
`rust/otap-dataflow`.

| YAML field | Meaning |
| --- | --- |
| `services` | Private OTLP/HTTP sinks. A sink accepts immediately, follows a finite `responses` sequence per log or holds replies with `behavior: hold-response`. |
| `pipeline` | A DFE pipeline. Use the reserved `{{ input_address }}` for the OTLP/HTTP listener. Service URLs, the OTAP listener and the working directory are supplied at deployment. |
| `traffic` | A count of marked logs or a list of typed records. The client sends each request once. Pressure checks submit one concurrent wave. |
| `establish` | Required operating conditions. The runner needs evidence that the workload exercised the intended case. |
| `expect` | Required assertions about the engine under those conditions. Each assertion has its own outcome. |
| `observe` | Optional readings that help diagnose the run. Removing this section or changing a sampled value leaves the verdict unchanged. |

### Reading a result

Start with `establish`. If the experiment never reached the required state,
the result is **inconclusive**. A witnessed violation of `expect` is **failed**,
even if it prevented setup from completing. For example, a router refusing a
request before the queue fills violates `no-upstream-nack`. Both outcomes
block a passing run. Later rules that the runner never reached are
**unexercised**. A **pass** needs every condition established and every
assertion passed.

`observe` uses the samples the runner already collected. A missing reading
appears as `Unavailable` in the terminal and HTML, or `null` in JSON.
A measured zero is a real value. No diagnostic adds a wait or a threshold.

The phase names identify when the Rust runner collects evidence. Within
a phase YAML order has no effect. The runner rejects missing required rules,
duplicates, unknown phases and invalid targets before deployment. It also
rejects a predicate such as `equals: 2` on a diagnostic. Moving a required
assertion into `observe` cannot weaken the check.

### Example with the type router

Run `cargo xtask conformance --check backpressure-type-router --open`.
The [recipe](backpressure-type-router.yaml) sends eight logs through two
receivers to a router with a four-slot output queue. The logs destination
holds its response. The metrics destination stays available.

```yaml
establish:
  saturated:
    - {kind: response-held, service: slow}
    - {kind: upstream-backlog, node: subject, minimum: 1}
    - {kind: route-full, node: slow}

expect:
  saturated:
    - {kind: route-idle, node: healthy}
    - {kind: admission-paused, node: subject}
    - {kind: control-responsive, node: subject}
    - {kind: no-upstream-nack}
    - {kind: no-premature-ack}
  recovered:
    - {kind: all-inputs-acknowledged}
    - {kind: admission-resumed, node: subject}
    - {kind: accepted-records, service: slow, delivery: exactly-once}
    - {kind: accepted-records, service: healthy, delivery: none}

observe:
  saturated:
    - {kind: queue-depth, node: subject}
    - {kind: queue-depth, node: slow}
    - {kind: admitted-records, node: subject}
    - {kind: pending-requests, service: slow}
  recovered:
    - {kind: recovery-duration}
    - {kind: queue-depth, node: subject}
```

`upstream-backlog` needs at least one waiting input. `queue-depth` shows
how many were waiting. Two or three waiting inputs can both satisfy this
scenario. There is no assumption about how many logs a router buffers
internally. The key evidence is that admission stays paused while control
messages advance, and resumes after release.

| Example run | Result | Next step |
| --- | --- | --- |
| The logs queue fills but no input is left waiting. | Inconclusive | Check the traffic volume, channel capacity and ingress concurrency. |
| The router refuses a log while the destination is blocked. | Failed | Inspect the admission policy and upstream response. |
| All rules pass and the measured queue depth differs from a previous run. | Passed | Use the readings to explain the change if needed. |

The same split applies to all six behavior recipes. Live rollouts keep
their per-operation expectations described above.

### Add a workload without changing Rust

1. Copy [retry-recovery.yaml](retry-recovery.yaml) to `retry-repeated.yaml`.
2. Set `records: 2` and use `[429, 503, 200]` for both `responses` and `statuses`.
3. Copy the `retry-recovery` entry in the [catalog](../../../docs/conformance/checks.yaml)
   to the key `retry-repeated`. Keep `scenario: retry-recovery`, the URN
   and the source reference. Describe the new workload in `method`.
4. Run `cargo xtask conformance --check retry-repeated`. Both logs should be
   accepted once. Both cases run in full and retry component checks.

A new workload can change the input and operating conditions. Each runner
also checks its required evidence before deploying. For example, removing
the recovered counter makes the retry recipe invalid. Add new kinds to
the [shared vocabulary](../model/src/experiment.rs), implement the measurement
in the [runner](../src/scenario.rs) and describe it in the
[report formatter](../../../xtask/src/conformance/experiment.rs).
[Rule validation](../src/scenario/expect.rs) checks the required set and
the allowed diagnostic readings for each phase.

### Evidence in the other scenarios

- [Content router](backpressure-content-router.yaml) uses the same two phases
  as the type router. The content match selects the blocked route. No log
  may reach the default destination.
- [Fan-out](backpressure-fanout.yaml) establishes `saturated` at the configured
  in-flight limit with pending input and a held export. The parallel healthy
  destination must receive traffic. The processor must report throttling,
  pause admission and keep processing control messages. At `recovered`,
  both destinations must have each ID exactly once and the active and
  throttled gauges must return to zero.
- [Retry](retry-recovery.yaml) establishes `refused` from an actual transient
  backend response. At `recovered`, the same log must be retried and accepted
  once, and the retry counters must advance by the expected amounts.
  Total request count is diagnostic.
- [Wire fidelity](wire-fidelity.yaml) establishes a `ready` pipeline with an
  OTAP gRPC hop. At `delivered`, ingress must acknowledge the structured
  batch and the backend must have each ID once. Maps may reorder keys and
  logs may arrive in different batches. Array order, scalar types, attributes,
  resource and scope must match. The export request count is diagnostic.
- [Drain](finite-id-drain.yaml) establishes that batch received every log
  `before_shutdown`. The sink must still be empty. At `after_shutdown`
  graceful shutdown must have completed, the original observer generation
  must still deliver and the sink must have each ID once. Shutdown time is
  diagnostic.
