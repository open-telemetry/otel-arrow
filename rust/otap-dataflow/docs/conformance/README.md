# Engine conformance

From `rust/otap-dataflow`, run the candidate on your working tree:

```sh
cargo xtask conformance --open
cargo xtask conformance --check semconv
cargo xtask conformance --check retry-recovery
cargo xtask conformance --check wire-fidelity
cargo xtask conformance --check backpressure-fanout
cargo xtask conformance --component urn:otel:receiver:syslog_cef
cargo xtask conformance --base origin/main --metrics target/live.json --html target/live.html
```

## What a passing check means

Start with the [change you are making](../../CONTRIBUTING.md#engine-conformance)
and the outcome an operator can verify. A pass covers the inputs and conditions
the check exercised. For example, a released configuration can still parse
after a default changes. To verify the default, omit the setting and observe
the resulting behavior in a running pipeline.

- A missing fixture or unmet prerequisite leaves behavior **untested**.
  Describe a feature as **unsupported** only when the component documents
  that limitation. Check the [support table](live-support.md) for known gaps.
- In a behavior scenario, use `establish` for the required conditions,
  `expect` for contractual assertions and `observe` for diagnostics. A missed
  condition makes the result **inconclusive**. An observed violation takes
  precedence and makes the result **failed**.
- When adding a regression test, describe the original failure and link its
  issue or PR in the YAML next to the fixture or scenario. Explain which
  condition would expose a recurrence, as in the
  [fan-out scenario](../../crates/conformance/scenarios/backpressure-fanout.yaml).
  Before weakening an expectation, explain why the contract should change
  and what affected operators should do.

Use the [smallest test layer](../testing-guide.md#when-to-use-what) that can
prove the behavior. Apply the [review instructions](../ai/ai-assisted-pr-review.md)
and [design principles](../design-principles.md) to assess architecture and
security. Use benchmarks for performance claims.

## How the checker works

The full run checks the telemetry registry in parallel with the native suite.
The validation library starts a native engine. The conformance driver discovers
registered factories through linkme and selects the same YAML rollout fixture
for a full run or a single URN. Each fixture changes a running pipeline and
checks its effect on traffic. An independent observer delivers a marker
after submission and another after commit on its original generation.
The `observer-continuity` check holds a separate replacement at startup
until the observer delivers. It verifies the same rollout is running on
both sides of that delivery. The suite also checks identical updates,
rejected configurations and rollback after an accepted replacement fails to start.

The report names failed operations first. A failure stops later stages of that
fixture. Unlinked components, missing fixtures and unmet prerequisites remain
visible. Controller extensions get startup configuration preflight. The
[check catalog](checks.yaml) describes each observation. The generated
[support table](live-support.md) lists known gaps and their required environment.

Use `--base REF` to compare the current working tree, including uncommitted
changes, with any revision that resolves locally to a commit. For example,
`--base origin/main` uses your local remote-tracking branch. A tag or a commit
SHA also works. The comparison identifies new nodes without rollout evidence
and lost coverage. It flags missing or replaced scenarios, removal from the
full suite and lost role or component coverage in focused runs.
An eligible fixture whose factory disappears from the
driver fails the comparison. Fixtures with unmet platform prerequisites
remain visible. The command writes
requested reports before exiting unsuccessfully for a regression. Local runs
require the normal Rust build prerequisites. Python and Docker are unnecessary.

The Linux `filelog` fixture needs a [trusted parent directory](../state-directory.md)
for temporary checkpoints. Set `OTAP_STATE_DIR_TEST_PARENT` if the default
(`HOME`) is unsuitable.

The Linux coverage job runs this same native suite alongside the workspace
tests so Codecov includes the paths exercised by a live deployment.

### Telemetry registry

Run the source preflight alone with `cargo xtask conformance --check semconv`.
It calls the same [Rust checker](../../xtask/src/semconv.rs) as
`cargo xtask semconv-check`. It reads production declarations, the
[metric-set catalog](../../semconv-codegen/metric-sets.yaml) and the
[Weaver v2 registry](../../semconv/registry/). It needs neither a running engine
nor the Weaver executable. The [observability workflow][observability] continues
to run the standalone check and its own Weaver validation.

For example, renaming `channel.sender.messages` only in the registry produces
a missing definition for the old name and a stale definition for the new one.
Drift fails the command. The full run still completes its deployment checks
and writes the requested reports. A successful `semconv` row shows
`preflight passed` and the counts of metrics, attribute sets and events.
In JSON these counts appear under `registry` on that row in `checks`.

Only the [dashboard deployment](#embedded-dashboard) checks whether the UI
can observe its signals. Both checks run by default and with `--base`.
Component runs and support table generation skip the registry scan.

[observability]: ../../../../.github/workflows/df-engine-internal-observability.yml

### Checking one component

Use the full registered URN to check its factory's rejection of invalid
configuration and its add, change, and remove fixture. The observer pipeline
and delivery checks run at each stage. Focused JSON reports include
`behavior_checks` and `deployment_gaps` with an owner and follow-up.

```sh
cargo xtask conformance --component urn:otel:processor:transform
cargo xtask conformance --component urn:otel:exporter:otlp_http --metrics target/otlp-http.json
```

A controller extension receives startup configuration validation. For a
pipeline component, a missing fixture, missing prerequisite or unlinked
factory makes the focused check exit unsuccessfully and explains the gap.
Unknown URNs are rejected against the source inventory. Use the full suite
to review a change against a base revision.

Each catalog fixture also reapplies the changed configuration with the subject
installed. The admin operation must complete as a no-op, retain the committed
generation and pass the normal delivery probe. A focused report records
`reconfiguration-noop` when the fixture reaches this step. A failed add leaves
the no-op in `unexercised_checks` and later operations unexercised.
Independent behavior checks still run.

### Add a live fixture for a component

The live rollout command and fixtures can be used on their own.
Use the [fixture guide](../../crates/conformance/fixtures/README.md) to
configure a component, prepare its input files, and choose an observable result
for each rollout.
It includes a complete processor fixture and follows the host-metrics receiver
from its checked-in assets to the two running pipelines. The generated
[support table](live-support.md) shows which components have a fixture and
what each remaining gap needs.

The [rollout runner](../../crates/conformance/src/live.rs) checks the behavior
specified by each fixture's probe. For example, the
[Syslog/CEF receiver fixture](../../crates/conformance/fixtures/fixtures.yaml)
exercises changes to context declarations during a live rollout. Separately,
the [rejected-update check](../../crates/conformance/src/reconfiguration.rs)
verifies that the committed generation keeps serving after an invalid graph
or an attempt to change startup-owned settings, such as the observability
pipeline. Controller extensions receive startup checks.

### Embedded dashboard

Run the dashboard deployment alone, or omit `--check embedded-ui` to run the
full suite. Both paths use the same Rust probe and [YAML signal catalog][ui-signals].

```sh
cargo xtask conformance --check embedded-ui --html target/dashboard.html
```

The probe loads the dashboard at `/` and `/dashboard`, follows its local
asset references and module imports, and checks their content types. It compares
the API paths referenced by those modules with the endpoints it exercises.

The Rust [reader check](../../crates/conformance/src/dashboard/readers.rs)
also compares explicit telemetry reads in the served modules with the
hand-maintained YAML catalog. It recognizes the dashboard's metric and
set comparisons, channel counters, control card keys, dimensions, status
conditions, event kinds and live log fields. It reports unknown literals
and catalog metrics with no recognized reader, including platform-specific
metrics. Legacy channel and identity fallbacks are excluded.

This check runs without a JavaScript runtime. Review dynamic lookups,
aggregation logic and new reader patterns when changing the dashboard.
Add a reader test when introducing a new way to access telemetry.

The fixture needs two available engine cores. A marked syslog record crosses a
topic and reaches the file exporter. The probe checks the following observations.

| Dashboard surface | Evidence from the running engine |
| --- | --- |
| Channel charts and DAG | Both metrics routes expose scoped senders and receivers for data and control channels. Each pair joins on a channel ID. Sent and received counts increase during the workload. Idle gauges and error counters can be zero. |
| Charts and tooltips | Each applicable instrument has the expected unit, instrument kind and temporality, and a nonempty brief in the live schema and both metrics responses. The catalog identifies platform-specific instruments. |
| All-core selector | Two reader instances supply distinct core IDs. Removing the core, thread and NUMA dimensions leaves one series. Worker counts sum to two and the mean of the two 32-slot channel capacities is 32. |
| Status overlay | A held receiver port must produce a runtime error, 0/1 running cores and a failed ready quorum. The probe also requires a Ready event on the main pipeline and a shutdown request on the observer. |
| Live logs | A slow WebSocket subscriber falls behind while the fixture generates local audit events. The error supplies the last delivered sequence in `lag_before_seq`. The ingest drop counter must stay unchanged. The probe backfills from the cursor, verifies contiguous pages against the retained HTTP logs and recovers the missed events. |

The probe creates a valid pipeline to sample `Pending`. A separate deployment
starts a receiver on an occupied port. Its admin API stays live while the
pipeline waits for recovery, so the probe can observe `Unhealthy` and the
runtime error together. Each deployment must shut down cleanly.

The controller can start the first runtime between two HTTP requests. When
the probe sees a pipeline with 0/0 cores, both `Accepted` and `Ready` must be
`Unknown` with reason `NoPipelineRuntime` and a nonempty message. An invalid
snapshot fails the check. If the first snapshot already includes a runtime,
the report labels `Pending` as `not observed (transient state)`. A separate
[controller test](../../crates/controller/src/live_control_tests.rs) verifies
the 0/0 snapshot before startup. It supplies no deployment evidence.

The topic topology uses an empty string when a process ID is absent, matching
the UI's single-process behavior. The log viewer renders arbitrary event names.
The probe checks the fields on real entries and observes any explicitly named
events in the stream or retained snapshot.

Terminal, HTML and JSON reports list each UI consumer and signal. The
[signal evaluator][evaluator] checks schema declarations, usable samples and
scoped traffic increases. The checker uses the same catalog to reject incomplete
observations from the deployment runner.

When a dashboard change adds, renames, or removes a telemetry dependency,
update `telemetry-signals.yaml` in the same change. Reviewers check that the
list matches what the UI reads. Under `sets`, each metric maps a catalog key
to its wire name and metadata. Use `dimensions` for
scope, `series` for required label values, and `traffic: true` when the marked
workload must increment the series. Use `channel` to identify endpoint roles and
`allCores` for the per-core and aggregate values. Under `events`, list status
kinds, conditions and expected pipeline states, the lag cursor, log fields,
and any explicitly named logs. Give a newly required event a
reproducible trigger in the deployment if the existing workload does not emit it.

[ui-signals]: telemetry-signals.yaml
[evaluator]: ../../crates/conformance/model/src/ui.rs

### Released configurations

The candidate engine runs `--validate-and-exit` on the pipelines pinned in
[`crates/conformance/fixtures/releases/`][release-inputs]. Each result names
the release and file. The full report groups them by component URN, including
registered components with **No released configuration checked**. A focused
`--component` run validates the whole pipelines that declare that component.
A failure identifies the pipeline and engine diagnostic. It can come from any
node in that pipeline. A passing file covers only the settings it exercises.

The v0.60.0 YAML files are copies of the tagged syslog and batch examples.
The full run converts the syslog input to JSON once, checks acceptance, then
points an edge at a missing node and checks the rejection diagnostic.
Together the two releases cover the syslog and OTLP receivers, the gRPC and
HTTP OTLP exporters, and both ends of OTAP and Kafka. Processor coverage
includes batch, temporal reaggregation, type router, content router, retry,
attribute, filter and transform.

Seven fixtures are exact copies from the [v0.60.0][release60] and
[v0.66.0][release66] configuration directories and retain their filenames.
Three v0.66.0 fixtures adapt tagged examples for standalone validation:

- `temporal-reaggregation.yaml` wraps the graph from
  `crates/validation/validation_pipelines/temporal-reaggregation-processor.yaml`.
- `kafka.yaml` uses the Kafka receiver and exporter README examples with a
  distinct output topic.
- `content-router-otlp-http.yaml` connects the content router and OTLP HTTP
  exporter Getting Started examples to an OTLP receiver.

Add a tagged input that exercises the documented setting when reviewing a
change to that setting. With `--base REF`, changing, renaming or deleting a
previously pinned input fails the comparison, even if the same components
remain covered. Add replacements alongside the original files.
Use a deployment observation
for a change to a default or behavior that still parses successfully.
To retire an accepted input at the approved release boundary,
add an entry to `release-migrations.json` in this guide's directory. Key it
by the old release-relative filename (for example, `v0.60.0/example.yaml`).
Set `replacement` to an accepted fixture and `diagnostic` to the expected
rejection text. The local preflight exercises the old input and the proposed
replacement on the same binary. Maintainers review the rationale, release
timing and operator migration instructions in the change.

[release-inputs]: ../../crates/conformance/fixtures/releases/
[release60]: https://github.com/open-telemetry/otel-arrow/tree/c9d3a4d507c7a2aced1148eb9a6eca9cf34b5981/rust/otap-dataflow/configs
[release66]: https://github.com/open-telemetry/otel-arrow/tree/c65b8c8195258da5eb0742c939e641b07dc9dccf/rust/otap-dataflow/configs

### YAML behavior checks

Use `--check ID` to isolate any of the following deployments. Each also
runs in the full suite and under `--component` for the listed subjects.
The [scenario guide](../../crates/conformance/scenarios/README.md) explains
the observations and how to add a new workload using only YAML.

Read the report in three parts. `establish` shows whether the deployment
reached the required conditions, `expect` shows which promises held, and
`observe` gives optional diagnostic readings. An unmet condition is
**inconclusive**. A witnessed violation is **failed**, even if it happened
before the intended condition was reached. Both produce a nonzero exit.
Unreached rules stay **unexercised**. A diagnostic value never decides
the result.

The HTML report opens the evidence for blocking findings. To inspect the
same data programmatically, use `--metrics target/report.json` and look
under `experiments[check_id]`. Each entry contains `verdict`, `establish`,
`expect` and `observe`. Rules carry a phase, target where applicable and
status. Diagnostic values are counts or milliseconds, with `null` for an
unavailable sample. The [type router example](../../crates/conformance/scenarios/README.md#example-with-the-type-router)
shows how the same queue can provide evidence of a backlog and a diagnostic
depth reading.

| Check ID | Subjects | Required observation |
| --- | --- | --- |
| `wire-fidelity` | OTAP exporter and receiver | Structured logs survive the gRPC hop with their IDs, typed values, ordered arrays, attributes, resource and scope. |
| `backpressure-fanout` | Fan-out | One destination stalls. Admission pauses at the configured limit, control traffic progresses and both destinations recover every ID. |
| `backpressure-content-router` | Content router | The matching route fills while the default stays idle. Pending logs resume without an upstream refusal. |
| `backpressure-type-router` | Type router | The logs route fills while the metrics route stays idle. Pending logs resume without an upstream refusal. |
| `retry-recovery` | Retry | A transient refusal is recovered with no client resend. |
| `finite-id-drain` | Batch and durable buffer | Every ID from a buffered partial batch reaches the sink once during graceful shutdown. |

### Retry recovery

The [retry recipe](../../crates/conformance/scenarios/retry-recovery.yaml)
drives a separate deployment. The live rollout fixture checks whether a retry
processor can be added, reconfigured and removed. This experiment checks
whether that processor actually recovers a refused log.

```sh
cargo xtask conformance --check retry-recovery --html target/retry.html
cargo xtask conformance --component urn:otel:processor:retry
```

The first command runs recovery alone. The second includes the existing
component checks. The full suite runs the same recovery experiment.

| YAML section | What the runner does |
| --- | --- |
| `services` | Start a private loopback backend. Its response sequence for each log is HTTP 503 followed by 200. |
| `pipeline` | Render `{{ input_address }}` and `{{ backend.url }}` in a DFE pipeline connecting an OTLP receiver, the retry processor and an OTLP HTTP exporter. |
| `traffic` | Send each uniquely marked log once, with client retries disabled. Wait for downstream acknowledgement before sending the next log. |
| `establish` | Confirm the backend recorded the initial transient refusal. |
| `expect` | Compare the decoded logs across attempts, verify the response sequence and check that the processor scheduled retries and recovered messages for the logs signal. |
| `observe` | Record the total number of export requests for diagnosis. |

The runner takes a counter baseline before sending traffic. After recovery it
shuts down the pipeline and counts all attempts, including late duplicates.
Exactly one acceptance refers to this controlled experiment. It makes no
general delivery guarantee when a backend accepts data and loses its response.

To exercise two refusals, use `[429, 503, 200]` for the backend responses.
The checker derives the expected attempts from that sequence.
To see a failure, set `max_elapsed_time` below
`initial_interval`. The retry budget expires before the second attempt.
The report includes the backend responses and the failed observation.

### Graceful drain

The `finite-id-drain` check sends seven distinct OTLP log IDs through batch
and durable buffer. It waits until batch has received all seven and checks
that the sink is still empty. It then shuts down just that pipeline, verifies
each ID arrived exactly once in any order, and checks that the observer
still delivers. This covers graceful shutdown of a partial batch. Crash
recovery needs a separate scenario.

Run it with `--check finite-id-drain`, `--component urn:otel:processor:batch`,
`--component urn:otel:processor:durable_buffer`, or as part of the full suite.
