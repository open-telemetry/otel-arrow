# Issue Triage

Triage and track issues in the [OTel-Arrow Project][project]. See
[CONTRIBUTING.md](./CONTRIBUTING.md) for contribution guidelines, the
[PR dashboard][pr-dashboard] for reviews, and [SECURITY.md](./SECURITY.md)
for private security reports.

## Fields and lifecycle

Triage records decisions; workflow status records progress:

```mermaid
flowchart TB
    subgraph Triage["Triage: what should we do?"]
        Undecided["Blank (awaiting a decision)"] --> Review{"Review"}
        Review -->|Decision still open| Undecided
        Review --> Pending["Needs information / discussion"]
        Pending --> Review
        Review --> Accepted
        Review --> Deferred
        Deferred --> Review
    end

    subgraph Workflow["Native status: mirrored in Project Status"]
        Backlog --> Todo --> Progress["In progress"]
        Backlog --> Progress
        Progress --> InReview["In review"] --> Done
    end
```

**Accepted + Backlog is valid:** acceptance is not a commitment to start.
Contributors without write access must be assigned to a scoped, unblocked
Accepted issue before starting work; Todo is optional. See
[Work Only on Accepted, Assigned Issues][accepted-assigned].

### Triage

Use the Project's single-select **Triage** field, not `triage:*` labels:

| Triage | Meaning |
| --- | --- |
| (blank) | Awaiting a scope or accept/defer/decline decision. |
| Needs information | Awaiting reproduction details or clarification. |
| Needs discussion | Needs design discussion or maintainer/SIG input. |
| Accepted | Work we want, without a delivery commitment. |
| Deferred | Postponed; record why and when to revisit. |

- Project auto-add brings new issues into the Project with Triage unset. Leave
  Triage blank while a decision is pending unless another value fits.
- Issues must belong to the Project to have a Triage value.
- Triagers update Triage manually. Reopening an issue or author replies don't
  reset it.
- Repository issue searches don't show Project Triage.

### Workflow status

**Native issue status is authoritative.** With **Sync with issue status**
enabled, edits in either the issue or Project synchronize matching names.
Backlog means not selected for near-term work, not necessarily Accepted;
Todo signals near-term pickup.

**Done closes an issue; an open status can reopen it.** Use Not planned or
Duplicate for other closure outcomes; duplicates require a target issue.

GitHub can set Todo on assignment, In progress on a linked draft PR, and
In review on a linked ready PR. None establishes acceptance or readiness.
Assignees identify drivers, not area owners or proof that work has started.
Link blockers through issue relationships and explain the next action.
See [GitHub's status documentation][statuses].

### Other metadata

- **Priority:** use the organization issue field (Urgent, High, Medium, Low),
  separate from Status.
- **Type and scope:** keep issue Type, `area:*`, language, and `ci-repo`
  labels. Multiple area labels are allowed.
- **Discovery:** `help wanted` invites contributions; Todo does not imply it.
  `good first issue` also requires clear scope and suitable support.
- **Planning:** Workstream is an optional primary lane, not a replacement
  for area labels. Milestones are optional.

### Sub-issues

Break larger Accepted work into independently deliverable sub-issues with
clear scope and acceptance criteria. Keep the parent focused on the outcome;
label suitable unassigned sub-issues `help wanted` or `good first issue`.
Managing parent/sub-issue links requires repository Triage access; ask a
triager if needed.

## Shared views

These views share the same Project items:

| View | Configuration |
| --- | --- |
| [Issue Triage][triage-view] | Board grouped by Triage; `is:issue is:open -triage:Deferred`; keep the **No Triage** column visible as the decision queue. |
| [Stale][stale-view] | Table; `is:issue is:open label:stale`; Updated descending. |
| [Active Work][active-view] | Board grouped by Status; `is:issue is:open status:Todo,"In progress","In review"`; optional Workstream swimlanes. |
| [Open backlog][backlog-view] | Table; `is:issue is:open`; show assignees, labels, Priority, Triage, Status, Parent issue, Sub-issue progress, Created, Updated. |

Triage cards show Assignees, Priority, and Updated; active-work cards show
Assignees, Priority, and Linked pull requests. Updated includes comments and
edits, not just implementation activity.

## Roles and cadence

### Triagers

Review the **No Triage** column, aiming for a first response within a week.
Set metadata, request information, record decisions, and escalate design/scope
questions. Revisit replies, reopened/stale issues, and quiet work.

**Triagers need repository Triage access and Project write access.**
Repository access alone does not permit editing Project fields. See the
[triager roster](./CONTRIBUTING.md#triagers) and
[membership guide][membership].

The optional [issue-triage skill][triage-skill] can gather implementation
evidence and suggest Priority, Triage, Status, Workstream, Type, labels, and
a next action. Treat its output as hints, not decisions. **Human judgement is
required:** triagers must verify the evidence and recommendations before
changing fields, commenting, or closing an issue. The skill is read-only.

### Approvers and maintainers

Resolve proposal scope and disputed priorities, sponsor substantial work,
and own Project configuration and issue coverage.

### Contributors

Reproduce bugs, suggest scope, or volunteer in comments; triagers can set
fields and assignment. Find work among Accepted, unassigned issues or through
`help wanted` and `good first issue`.

**Pull requests require an Accepted issue assigned to the author.** This avoids
wasted and duplicate work and keeps review capacity focused on agreed scope.
Filing an issue does not reserve it. Comment to volunteer and wait for a
triager to assign you before starting. Triagers should only assign Accepted
issues, and may close pull requests that don't meet this requirement without
review. See [Work Only on Accepted, Assigned Issues][accepted-assigned] for
the full rationale and exemptions.

### SIG meeting triage

Triage asynchronously where possible. Time-box SIG discussion to pending
decisions, design questions, urgent work, and blockers. Summarize questions
beforehand; record decisions in Triage and explain them on the issue.

## Stale policy

The [stale workflow](./.github/workflows/stale.yml) marks issues after
180 inactive days and closes them 30 days later. **Accepted and Deferred
are not exemptions:** use `do-not-stale` to preserve an issue. Review the
Stale view to revive, preserve, consolidate, or close inactive work.

[project]: https://github.com/orgs/open-telemetry/projects/139
[triage-view]: https://github.com/orgs/open-telemetry/projects/139/views/4
[active-view]: https://github.com/orgs/open-telemetry/projects/139/views/5
[stale-view]: https://github.com/orgs/open-telemetry/projects/139/views/6
[backlog-view]: https://github.com/orgs/open-telemetry/projects/139/views/1
[pr-dashboard]: https://github.com/open-telemetry/otel-arrow/issues/3493
[statuses]: https://docs.github.com/en/issues/tracking-your-work-with-issues/learning-about-issues/about-issue-statuses
[membership]: https://github.com/open-telemetry/community/blob/main/guides/contributor/membership.md
[triage-skill]: ./.github/skills/issue-triage/SKILL.md
[accepted-assigned]: ./CONTRIBUTING.md#work-only-on-accepted-assigned-issues
