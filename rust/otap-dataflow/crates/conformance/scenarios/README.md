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
| `expect` | Required observations, grouped by phase for pressure and shutdown. Order within a phase is immaterial. Missing, duplicate and unsupported rules fail the check. |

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
the recovered counter would weaken the retry test. A new type of observation
requires a Rust implementation in the [scenario runner](../src/scenario.rs)
and the [expectation vocabulary](../src/scenario/expect.rs).

### How saturation is established

[Fan-out](backpressure-fanout.yaml) sends eight logs with a two-message
in-flight limit. One backend responds and the other holds its response.
The processor must throttle at two active messages with six still queued.

The [content router](backpressure-content-router.yaml) and
[type router](backpressure-type-router.yaml) share one experiment. Each
OTLP receiver limits concurrent requests to the channel capacity. Two
receivers let eight requests reach a router with a four-slot output queue.
One request is held by the exporter, four are queued, one is parked in
the router and two wait upstream. The other output must remain idle.

In both experiments, the control-message count must advance while the
admission count and backlog stay fixed. The runner then releases the held
response, waits for all ingress acknowledgements, verifies empty queues
and compares every record ID after shutdown. A timeout fails the check.

### How fidelity and drain are established

The [wire workload](wire-fidelity.yaml) mixes maps, arrays and nested
values in one OTLP batch. The only connection between writer and reader
is OTAP over gRPC. IDs match records across batches. Map key order may
change. Array order, scalar types, attributes, resource and scope must match.

The [drain workload](finite-id-drain.yaml) keeps the record count below
the batch minimum. The runner verifies admission at the batch node and
an empty sink before shutdown. It then compares the delivered IDs with
multiplicity and checks delivery through the original observer generation.
