---
Proposal Name: otel-recording-rules
Start Date: 2026-12-15
RFC PR: https://github.com/open-telemetry/otel-arrow/pull/5150
Tracking Issue: Pending
---

# RFC 0000: OTel-native recording rules and push-based monitoring

## Summary

**Of the SDK instances we expect in this cluster, how many are reporting?**
Use Prometheus service discovery and target relabeling to publish a target
roster. Join it with periodic observations from standard OpenTelemetry SDKs.
Record the result as `up`, an UpDownCounter whose sum counts reporting
instances. The same evaluator can enrich metrics at observation time, drive
alerts and answer historical queries. The [metrics integrator] supplies the
committed observations; [storage-backed placement] makes them available
across shards and over longer time ranges.

## Motivation

A dashboard shows 117 reporting instances. Did three stop reporting, or did
the deployment scale down from 120? The application streams look the same.
One of those three instances may never have started.

A scraper knows which targets to contact before it receives a single sample.
Keep that independent source of expectation in a push pipeline. Run discovery
once for a monitored scope and publish its changes. Applications carry the
identity needed to match those changes. Collectors can forward telemetry
without each watching Kubernetes or assigning today's team to yesterday's
measurements.

## Guide-level explanation

### The target that never started

Take a Prometheus job that discovers Kubernetes pods. Stop after target
relabeling, before the scrape loop. The **target roster** describes the
targets the job selected, including their identifying and descriptive
attributes. An application needs a standard SDK, a matching Resource and
one periodic liveness observation, even while idle.

```text
discovery -> target relabeling -> presence by subject ---+
                                                        | left join at t
SDK -> OTLP -> heartbeat by subject --------------------+
                                                        |
                              up by subject -> sum by cluster or team
```

Suppose discovery selects `a`, `b` and `c` at second 0. Give each instance
30 seconds to report. Only `a` and `b` send a heartbeat, both at second 20.
Discovery and the monitored intake remain covered through second 50.

| Evaluate at | `a` | `b` | `c` | Expected | Reporting |
| --- | --- | --- | --- | --- | --- |
| 29s | 1 | 1 | Pending | 3 | 2 known, 1 pending |
| 30s | 1 | 1 | 0 | 3 | 2 |
| 50s | 0 | 0 | 0 | 3 | 0 |

At 30s we can name `c` and alert on it without ever receiving a point from
it. At 50s the heartbeats at 20s have left the window `(20s,50s]`. A timer
drives both decisions. If discovery instead removes `c` at 40s, the expected
count drops to two and its `up` series ends. If the discovery watch fails,
the affected roster becomes unknown.

Plot the count of distinct selected subjects beside `sum(up)` at each
instant. In a larger cluster the chart might read **120 expected, 117
reporting**. Group by namespace or team to locate the missing three.
Here `up` measures reporting through the push path. [Prometheus `up`][prom-up]
measures scrape success. Distinguish the two when exporting both.

### Who owned the seven errors?

Reverse the left join. Start with observed errors and look up each subject's
description at the time of the errors. Keep unmatched errors unattributed.
A missing heartbeat never discards an error.

Suppose five errors belong to blue, six to green and seven to pod `p`.
Discovery initially places `p` on blue. Later evidence establishes that it
belonged to green before all seven errors. Evaluate the same minute twice:

| Input snapshot | Blue | Green | Fleet | Teams at or above ten errors |
| --- | --- | --- | --- | --- |
| A | 12 | 6 | 18 | Blue |
| B | 5 | 13 | 18 | Green |

Publish the two revised totals together without asking the application to
resend the errors. The first snapshot explains why blue was paged. If a
source only knows when it first observed a new label, the change applies
from that time forward.

## Reference-level explanation

### Two producers, one subject

The **subject** is an expected SDK instance that both sides can name before
the SDK starts. Match within a verified tenant and cluster by `k8s.pod.uid`
for one SDK per pod. For one SDK per participating container, also use
`k8s.container.name`. More instances require an agreed slot per instance.
Report an unsupported mapping if discovery cannot enumerate those slots.
Two jobs or ports selecting the same subject contribute once to the cluster
count. A process restart changes the writer epoch, not the expected slot.

The roster publisher keeps the discovery identity before relabeling removes
`__meta_*`, honors target drops and publishes selected descriptions. It
starts with a complete inventory. Represent `presence` as a cumulative
non-monotonic OTel Sum: `1` opens membership and `0` closes it. A relabel
closes the old description and opens the new one together, preserving the
start of continuous selection. A level holds while its source is covered.
The publisher must distinguish a healthy unchanged inventory from lost
discovery progress. A quiet discovery channel alone cannot do that.

The SDK can observe `1` on a periodic ObservableGauge or report
[`process.uptime`][uptime]. The latter policy requires advancing observations
in the same writer epoch, with a configured tolerance for elapsed time.
Use measurement timestamps; a replayed export cannot refresh liveness.
`presence`, `heartbeat` and `up` here illustrate the proposed conventions.

### The recording rule

A **recording rule** runs a typed computation on a schedule and publishes
its output as an OTAP metric. A fixed rule and a supported query expression
can produce the [same plan][plan]. For example, with allowed silence `D`:

```text
Select    roster and heartbeat for a verified tenant and cluster
Resolve   active memberships at t, one row per subject
Window    evidence in (t-D,t] since continuous selection began
Combine   subjects LEFT JOIN qualifying evidence, at most one match
Map       reporting -> 1; covered silence after grace -> 0
Emit      up: cumulative non-monotonic integer Sum by subject
Aggregate sum levels across distinct subjects at t for the cluster
```

Before the deadline, silence is pending. Missing coverage or ambiguous
identity yields unknown. Keep those states alongside measured values, so a
known subtotal never masquerades as an exact total. An empty covered roster
has population zero. The evaluator never adds successive population levels
over time.

The [OTAP query engine] can supply expressions over batches. A scheduled
reader adds history, deadlines and joins across batches. Give each rule a
generation that fixes its identity mapping, time grid, coverage policy and
output. Check dependencies for cycles. Evaluate a group in dependency order
at one boundary and input snapshot. Start with a whole group on one worker.

### One evaluation, two independent coordinates

```text
evaluate(rule generation, event time t, read token) -> cells and coverage
```

Advancing `t` with the same evidence expires a heartbeat. Advancing the
token at the same `t` corrects team ownership. Pin the inputs once, including
all operands of a join. Keep the token as provenance, not a series label.

Serve scheduled evaluations from committed memory. Restore lookbacks,
opening memberships and counter baselines from Parquet after restart.
For a historical dashboard, read a committed manifest and any required
live suffix by writer commit position. A corrected old minute can occur
in that suffix. At identical input positions and evaluation times, the
live and restored answers must agree.

Retain or recover subject contributions while attribution can change.
For intervals spanning a relabel, use finer observations, explicitly
estimate a split that preserves the total, or flag unresolved attribution.
Reevaluate affected windows and dependent rules. Publish replacements and
withdrawals for the original boundary in one commit. A consumer that only
accepts ordinary final points must wait for the correction horizon to close.

### Alerts and historical reads

An alert evaluates the same cells on a timer. Its policy states what partial
evidence suffices to fire. A gap alone proves neither failure nor recovery.
Preserve pending durations, open incidents and notification history across
restart. After a correction, replay affected decisions and reconcile the
current state once. If team is only the notification route for a pod alert,
changing it keeps the same incident. If team identifies the alert, the two
teams in the example have different decisions.

A dashboard evaluates many instants at one token. Reuse recorded results
when their dimensions, time boundaries and input revisions answer the query.
For a monthly error ratio, sum errors and requests separately before dividing.
Limit interactive scans independently so they cannot starve scheduled rules.

## Drawbacks

The system pays for roster continuity, periodic SDK reports and retained
subject history. An unavailable intake and a silent application can look
alike from downstream. The chart must expose how much of the population
the available evidence covers.

## Rationale and alternatives

Scraping remains useful when endpoint reachability is the question. Counting
recently seen SDKs alone loses subjects that never reported. Enriching every
batch at collection time simplifies immediate export but fixes attribution
before late evidence arrives. A shared roster lets the same observations
support different grouping decisions.

## Prior art

[Promtool's discovery check][promtool] runs discovery and target relabeling
without scraping. [Prometheus recording rules][rules] and [Thanos Ruler]
demonstrate scheduled evaluation against a query interface. The additional
contract here is to reproduce a decision at a particular input revision and
to replace related results together. The [component designs] give concrete
producer, storage and evaluator examples separately from this proposal.

## Unresolved questions

- Which discovery adapters can certify complete inventories and progress
  through an unchanged period? What evidence can each intake supply?
- Which identity and liveness conventions should be portable across SDKs?
- How should readers exchange coverage and withdrawals when a consumer
  understands standard OTLP points but not revision-aware publications?

## Future possibilities

Readers for logs and traces could use the same identifying Resource and
event-time roster. A PromQL frontend, distributed execution and shared
indexes for recurring joins can evolve independently of the first rules.

[metrics integrator]: https://github.com/open-telemetry/otel-arrow/pull/5087
[storage-backed placement]: https://github.com/open-telemetry/otel-arrow/pull/5088
[prom-up]: https://prometheus.io/docs/concepts/jobs_instances/
[uptime]: https://opentelemetry.io/docs/specs/semconv/system/process-metrics/#metric-processuptime
[plan]: https://github.com/jmacd/otel-arrow/blob/527f58dfa2404138c8d2380730fa0be4c37d3312/rust/otap-dataflow/docs/metrics-integrator/queries.md
[OTAP query engine]: ../crates/query-engine/README.md
[promtool]: https://github.com/prometheus/prometheus/blob/main/cmd/promtool/sd.go
[rules]: https://prometheus.io/docs/prometheus/latest/configuration/recording_rules/
[Thanos Ruler]: https://thanos.io/tip/components/rule.md/
[component designs]: https://github.com/jmacd/otel-arrow/blob/789fc7ac21dea794d1b544876981f608ccd91452/rust/otap-dataflow/docs/push-based-up/README.md
