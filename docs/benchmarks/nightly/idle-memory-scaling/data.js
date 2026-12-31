window.BENCHMARK_DATA = {
  "lastUpdate": 1798681586426,
  "repoUrl": "https://github.com/open-telemetry/otel-arrow",
  "entries": {
    "Benchmark": [
      {
        "commit": {
          "author": {
            "name": "Lalit Kumar Bhasin",
            "username": "lalitb",
            "email": "lalit_fin@yahoo.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "b163b4888f8faef824a428dae32f4c82c041048b",
          "message": "[Attributes Processor] Add attribute update action (#3084)\n\n# Change Summary\n\nAdds support for the attributes processor `update` action.\n\n`update` replaces existing attribute values for matching keys without\ninserting missing attributes. This provides the generic primitive needed\nfor redaction-style replacements while preserving existing-only\nsemantics.\n\nThe implementation reuses the existing attribute mutation path and\nhandles transport-optimized attribute batches by materializing\n`parent_id` before value changes that can alter equality runs.\n\n\n## What issue does this PR close?\n\n* Closes #3054 \n\n## How are these changes tested?\n\n - `cargo +1.95 fmt --all`\n  - `cargo +1.95 check -p otap-df-pdata`\n\n## Are there any user-facing changes?\n\nYes. Users can configure a new attributes processor `update` action to\nreplace existing attribute values for matching keys without inserting\nmissing attributes.\n\n```yaml\nprocessors:\n  attributes/update:\n    actions:\n      - action: update\n         key: secret\n         value: \"[MASKED]\"\n```\n\n---------\n\nCo-authored-by: albertlockett <a.lockett@f5.com>",
          "timestamp": "2026-05-25T20:20:10Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/b163b4888f8faef824a428dae32f4c82c041048b"
        },
        "date": 1779761831813,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.12,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.8,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9971,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.45,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.9 MiB, error=3.0%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 17.31,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.7 MiB, error=3.4%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.79,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.3 MiB, error=2.5%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.78,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.5 MiB, error=3.5%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.9,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.9 MiB, error=0.1%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.74,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.6 MiB, error=0.2%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "renovate[bot]",
            "username": "renovate[bot]",
            "email": "29139614+renovate[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "99fda2c577da533a1840085d37ef4d0445c43d3f",
          "message": "Update dependency kubernetes to v36 (#3082)\n\nThis PR contains the following updates:\n\n| Package | Change |\n[Age](https://docs.renovatebot.com/merge-confidence/) |\n[Confidence](https://docs.renovatebot.com/merge-confidence/) |\n|---|---|---|---|\n| [kubernetes](https://redirect.github.com/kubernetes-client/python) |\n`==35.0.0` → `==36.0.0` |\n![age](https://developer.mend.io/api/mc/badges/age/pypi/kubernetes/36.0.0?slim=true)\n|\n![confidence](https://developer.mend.io/api/mc/badges/confidence/pypi/kubernetes/35.0.0/36.0.0?slim=true)\n|\n\n---\n\n### Release Notes\n\n<details>\n<summary>kubernetes-client/python (kubernetes)</summary>\n\n###\n[`v36.0.0`](https://redirect.github.com/kubernetes-client/python/blob/HEAD/CHANGELOG.md#v3600)\n\n[Compare\nSource](https://redirect.github.com/kubernetes-client/python/compare/v35.0.0...v36.0.0)\n\nKubernetes API Version: v1.36.1\n\n</details>\n\n---\n\n### Configuration\n\n📅 **Schedule**: (UTC)\n\n- Branch creation\n  - \"before 8am on Monday\"\n- Automerge\n  - At any time (no schedule defined)\n\n🚦 **Automerge**: Disabled by config. Please merge this manually once you\nare satisfied.\n\n♻ **Rebasing**: Whenever PR becomes conflicted, or you tick the\nrebase/retry checkbox.\n\n🔕 **Ignore**: Close this PR and you won't be reminded about this update\nagain.\n\n---\n\n- [ ] <!-- rebase-check -->If you want to rebase/retry this PR, check\nthis box\n\n---\n\nThis PR was generated by [Mend Renovate](https://mend.io/renovate/).\nView the [repository job\nlog](https://developer.mend.io/github/open-telemetry/otel-arrow).\n\n<!--renovate-debug:eyJjcmVhdGVkSW5WZXIiOiI0My4xOTQuMCIsInVwZGF0ZWRJblZlciI6IjQzLjE5NC4wIiwidGFyZ2V0QnJhbmNoIjoibWFpbiIsImxhYmVscyI6WyJkZXBlbmRlbmNpZXMiXX0=-->\n\nCo-authored-by: renovate[bot] <29139614+renovate[bot]@users.noreply.github.com>",
          "timestamp": "2026-05-26T16:33:01Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/99fda2c577da533a1840085d37ef4d0445c43d3f"
        },
        "date": 1779819760628,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.26,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.79,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9997,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 16.12,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=16.0 MiB, error=0.4%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.97,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.8 MiB, error=0.8%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.4,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.4 MiB, error=0.0%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.22,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.5 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.91,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.8 MiB, error=0.3%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.42,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.4 MiB, error=0.1%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Drew Relmas",
            "username": "drewrelmas",
            "email": "drewrelmas@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "0012b9b79d793aa9412b20f86f79094f99a9590d",
          "message": "fix(security): Revert tidy workflow changes and try different approach (#3098)\n\n# Change Summary\n\nReverts #3056\n\nWhile the intention was correct, the change above made CodeQL and\nOpenSSF very unhappy and flagged the `checkout` in `tidy-commit` as a\nDangerous workflow.\n\nInstead, trying to copy what the opentelemetry-collector maintainers did\nin https://github.com/open-telemetry/opentelemetry-collector/pull/15357.\n\nThis is safe because under the `pull_request` trigger ([GitHub\ndocs](https://docs.github.com/en/actions/writing-workflows/choosing-when-your-workflow-runs/events-that-trigger-workflows#pull_request)):\n\n- **Fork PRs cannot access secrets**, and the `GITHUB_TOKEN` is\nread-only — regardless of what `permissions:` the workflow requests. See\n[Workflows in forked\nrepositories](https://docs.github.com/en/actions/writing-workflows/choosing-when-your-workflow-runs/events-that-trigger-workflows#workflows-in-forked-repositories).\n- **Same-repo PRs** get write access, but the job is gated to\n`renovate[bot]` / `dependabot[bot]` actors and explicitly requires\n`github.event.pull_request.head.repo.fork == false`.",
          "timestamp": "2026-05-27T01:05:04Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/0012b9b79d793aa9412b20f86f79094f99a9590d"
        },
        "date": 1779848540762,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.39,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.77,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9972,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 16.32,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=16.2 MiB, error=1.0%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.73,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.9 MiB, error=1.2%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.9,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.5 MiB, error=3.2%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 22.4,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.6 MiB, error=3.8%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.51,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.7 MiB, error=0.8%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.01,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.0 MiB, error=0.1%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Cijo Thomas",
            "username": "cijothomas",
            "email": "cijo.thomas@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f80c48c28097c749fdc0f0b40a58dce4e2bf1034",
          "message": "docs: improve logging macro guidance and event naming references (#3086)\n\nImprove the otel_* logging macro documentation to be accurate and\nconsistent across docs.\n\n- **telemetry README**: Document that event names must follow OTel Event\nnaming conventions (with link to events guide). Note that target maps to\nInstrumentationScope.name and is auto-set to crate name. Replace the\noutdated example with a real call from the codebase.\n- **events-guide**: Add that target becomes InstrumentationScope.name in\nOTLP export. Link the event naming section anchor to the semantic\nconventions guide.",
          "timestamp": "2026-05-27T16:38:49Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/f80c48c28097c749fdc0f0b40a58dce4e2bf1034"
        },
        "date": 1779906868794,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 14.93,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.82,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.999,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.72,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.7 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.68,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.6 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.43,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.2 MiB, error=1.2%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.56,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.5 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.52,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=28.1 MiB, error=2.2%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.54,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.3 MiB, error=0.6%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Jake Dern",
            "username": "JakeDern",
            "email": "33842784+JakeDern@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "7e9b8f342c6717d08f85d0fc9ab3275f595bdac1",
          "message": "fix(comparison_dashboard): Fix landing page backpressure detection for a comparison (#3116)\n\n# Change Summary\n\nPull out backpressure detection for a comparison to a helper - There was\nalready a helper for backpressure detection for a test, but not for an\nentire comparison which determines when the warning sign is displayed in\nthe legend.\n\n## What issue does this PR close?\n\n* Closes #3109\n\n## How are these changes tested?\n\n<img width=\"2333\" height=\"712\" alt=\"image\"\nsrc=\"https://github.com/user-attachments/assets/03a1335d-3d13-4275-b08a-0f299ee703d5\"\n/>\n\n## Are there any user-facing changes?\n\nNo",
          "timestamp": "2026-05-27T21:18:42Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/7e9b8f342c6717d08f85d0fc9ab3275f595bdac1"
        },
        "date": 1779936397629,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.06,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.77,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9971,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 16.04,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.8 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.74,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.6 MiB, error=5.5%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.23,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.1 MiB, error=0.5%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.62,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.2 MiB, error=1.9%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.81,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.4 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.4,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=39.7 MiB, error=0.7%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "renovate[bot]",
            "username": "renovate[bot]",
            "email": "29139614+renovate[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "70292bb27def0ed7a179f4cf46ff305dcebd096a",
          "message": "Update one_collect digest to 293b7d3 (#3114)\n\nThis PR contains the following updates:\n\n| Package | Type | Update | Change |\n|---|---|---|---|\n| one_collect | workspace.dependencies | digest | `6ccba44` → `293b7d3`\n|\n\n---\n\n### Configuration\n\n📅 **Schedule**: (UTC)\n\n- Branch creation\n  - At any time (no schedule defined)\n- Automerge\n  - At any time (no schedule defined)\n\n🚦 **Automerge**: Disabled by config. Please merge this manually once you\nare satisfied.\n\n♻ **Rebasing**: Whenever PR becomes conflicted, or you tick the\nrebase/retry checkbox.\n\n🔕 **Ignore**: Close this PR and you won't be reminded about this update\nagain.\n\n---\n\n- [ ] <!-- rebase-check -->If you want to rebase/retry this PR, check\nthis box\n\n---\n\nThis PR was generated by [Mend Renovate](https://mend.io/renovate/).\nView the [repository job\nlog](https://developer.mend.io/github/open-telemetry/otel-arrow).\n\n<!--renovate-debug:eyJjcmVhdGVkSW5WZXIiOiI0My4xOTQuMCIsInVwZGF0ZWRJblZlciI6IjQzLjE5OC4wIiwidGFyZ2V0QnJhbmNoIjoibWFpbiIsImxhYmVscyI6WyJkZXBlbmRlbmNpZXMiXX0=-->\n\nCo-authored-by: renovate[bot] <29139614+renovate[bot]@users.noreply.github.com>\nCo-authored-by: albertlockett <a.lockett@f5.com>",
          "timestamp": "2026-05-28T17:05:14Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/70292bb27def0ed7a179f4cf46ff305dcebd096a"
        },
        "date": 1779992841245,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.05,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.77,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9983,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.3,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.8 MiB, error=3.4%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 17.06,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.6 MiB, error=2.8%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.86,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.1 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.4,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.2 MiB, error=1.0%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.58,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.3 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.48,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=39.6 MiB, error=0.4%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "renovate[bot]",
            "username": "renovate[bot]",
            "email": "29139614+renovate[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "7d0af33f05ddaf772194302fa68db3f5b9100c64",
          "message": "chore(deps): update one_collect digest to f655a30 (#3130)\n\nThis PR contains the following updates:\n\n| Package | Type | Update | Change |\n|---|---|---|---|\n| one_collect | workspace.dependencies | digest | `293b7d3` → `f655a30`\n|\n\n---\n\n### Configuration\n\n📅 **Schedule**: (UTC)\n\n- Branch creation\n  - At any time (no schedule defined)\n- Automerge\n  - At any time (no schedule defined)\n\n🚦 **Automerge**: Disabled by config. Please merge this manually once you\nare satisfied.\n\n♻ **Rebasing**: Whenever PR becomes conflicted, or you tick the\nrebase/retry checkbox.\n\n🔕 **Ignore**: Close this PR and you won't be reminded about this update\nagain.\n\n---\n\n- [ ] <!-- rebase-check -->If you want to rebase/retry this PR, check\nthis box\n\n---\n\nThis PR was generated by [Mend Renovate](https://mend.io/renovate/).\nView the [repository job\nlog](https://developer.mend.io/github/open-telemetry/otel-arrow).\n\n<!--renovate-debug:eyJjcmVhdGVkSW5WZXIiOiI0My4xOTguMCIsInVwZGF0ZWRJblZlciI6IjQzLjE5OC4wIiwidGFyZ2V0QnJhbmNoIjoibWFpbiIsImxhYmVscyI6WyJkZXBlbmRlbmNpZXMiXX0=-->\n\nCo-authored-by: renovate[bot] <29139614+renovate[bot]@users.noreply.github.com>",
          "timestamp": "2026-05-28T23:19:33Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/7d0af33f05ddaf772194302fa68db3f5b9100c64"
        },
        "date": 1780021404240,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.12,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.8,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.998,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.97,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.9 MiB, error=0.3%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.37,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.7 MiB, error=2.1%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.19,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.3 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.49,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.5 MiB, error=0.1%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.71,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.9 MiB, error=2.8%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.34,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.7 MiB, error=0.9%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lalit Kumar Bhasin",
            "username": "lalitb",
            "email": "lalit_fin@yahoo.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "d624d457aedfdfa11eb8b3d7db98fbc57576a6a8",
          "message": "  chore: document component naming conventions in AGENTS.md (#3125)\n\n# Change Summary\n\nDocument naming conventions for new OTAP Dataflow components in\n`AGENTS.md`, covering consistent module names, component URNs, and\ntelemetry metric set names.\n\n  ## What issue does this PR close?\n\n  None.\n\n  ## How are these changes tested?\n\n  - `npx markdownlint-cli rust/otap-dataflow/AGENTS.md`\n  - `python3 tools/sanitycheck.py`\n  - `git diff --check`\n\n  ## Are there any user-facing changes?\n\n  No. This is contributor/agent guidance only.\n\n  ### Changelog\n\n* [x] Added a `.chloggen/*.yaml` entry, OR this PR is a `chore`\n(indicated in title).\n\n---------\n\nCo-authored-by: albertlockett <a.lockett@f5.com>",
          "timestamp": "2026-05-29T15:25:20Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/d624d457aedfdfa11eb8b3d7db98fbc57576a6a8"
        },
        "date": 1780079741362,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.29,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.78,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9973,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 16.52,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=16.1 MiB, error=2.7%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.24,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.8 MiB, error=3.7%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.05,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.4 MiB, error=2.0%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.71,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.5 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.33,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.7 MiB, error=2.1%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.93,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.2 MiB, error=0.7%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lalit Kumar Bhasin",
            "username": "lalitb",
            "email": "lalit_fin@yahoo.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "ddeb7d3c651e6fdb1abda29a396062b41b32389c",
          "message": "feat(host metrics receiver) - Add opt-in host load average metrics (#3141)\n\n# Change Summary\n\nAdds opt-in Linux load average metrics to the Rust `host_metrics`\nreceiver.\n\nWhen `families.load.enabled: true`, the receiver reads `/proc/loadavg`\nthrough the existing `host_view.root_path` abstraction and emits the\nCollector-compatible gauges:\n\n  - `system.cpu.load_average.1m`\n  - `system.cpu.load_average.5m`\n  - `system.cpu.load_average.15m`\n\nThe load family defaults to disabled because these metric names are\ndevelopment/experimental and are not registered in Semantic Conventions\n1.41.0.\n\n  ## What issue does this PR close?\n\n  * Closes #3067\n\n  ## How are these changes tested?\n\n- `cargo check -p otap-df-core-nodes --features otap-df-otap/crypto-ring\n--all-targets`\n- `cargo test -p otap-df-core-nodes --features otap-df-otap/crypto-ring\nhost_metrics_receiver` on Linux test VM\n  - `cargo xtask check` on Linux test VM\n- `npx markdownlint-cli\nrust/otap-dataflow/crates/core-nodes/src/receivers/host_metrics_receiver/README.md`\n  - `python3 tools/sanitycheck.py`\n\n  ## Are there any user-facing changes?\n\n  Yes. Users can now enable Linux load average metrics with:\n\n  ```yaml\n  families:\n    load:\n      enabled: true\n      interval: 30s\n```\n\n  ### Changelog\n\n  - [x] Added a .chloggen/*.yaml entry, OR this PR is a chore (indicated in title).",
          "timestamp": "2026-05-29T23:21:41Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/ddeb7d3c651e6fdb1abda29a396062b41b32389c"
        },
        "date": 1780109731893,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 14.84,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.81,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9974,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 16.02,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.7 MiB, error=2.3%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.86,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.5 MiB, error=3.8%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.83,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.1 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.46,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.3 MiB, error=0.6%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.56,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.8 MiB, error=2.5%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.52,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.8 MiB, error=0.8%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lalit Kumar Bhasin",
            "username": "lalitb",
            "email": "lalit_fin@yahoo.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "ddeb7d3c651e6fdb1abda29a396062b41b32389c",
          "message": "feat(host metrics receiver) - Add opt-in host load average metrics (#3141)\n\n# Change Summary\n\nAdds opt-in Linux load average metrics to the Rust `host_metrics`\nreceiver.\n\nWhen `families.load.enabled: true`, the receiver reads `/proc/loadavg`\nthrough the existing `host_view.root_path` abstraction and emits the\nCollector-compatible gauges:\n\n  - `system.cpu.load_average.1m`\n  - `system.cpu.load_average.5m`\n  - `system.cpu.load_average.15m`\n\nThe load family defaults to disabled because these metric names are\ndevelopment/experimental and are not registered in Semantic Conventions\n1.41.0.\n\n  ## What issue does this PR close?\n\n  * Closes #3067\n\n  ## How are these changes tested?\n\n- `cargo check -p otap-df-core-nodes --features otap-df-otap/crypto-ring\n--all-targets`\n- `cargo test -p otap-df-core-nodes --features otap-df-otap/crypto-ring\nhost_metrics_receiver` on Linux test VM\n  - `cargo xtask check` on Linux test VM\n- `npx markdownlint-cli\nrust/otap-dataflow/crates/core-nodes/src/receivers/host_metrics_receiver/README.md`\n  - `python3 tools/sanitycheck.py`\n\n  ## Are there any user-facing changes?\n\n  Yes. Users can now enable Linux load average metrics with:\n\n  ```yaml\n  families:\n    load:\n      enabled: true\n      interval: 30s\n```\n\n  ### Changelog\n\n  - [x] Added a .chloggen/*.yaml entry, OR this PR is a chore (indicated in title).",
          "timestamp": "2026-05-29T23:21:41Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/ddeb7d3c651e6fdb1abda29a396062b41b32389c"
        },
        "date": 1780163276805,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.22,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.77,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9963,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.6,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=16.0 MiB, error=2.5%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.52,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.8 MiB, error=1.4%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.98,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.3 MiB, error=1.7%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.99,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.4 MiB, error=2.9%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.26,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.5 MiB, error=2.7%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.28,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=39.8 MiB, error=1.2%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lalit Kumar Bhasin",
            "username": "lalitb",
            "email": "lalit_fin@yahoo.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "ddeb7d3c651e6fdb1abda29a396062b41b32389c",
          "message": "feat(host metrics receiver) - Add opt-in host load average metrics (#3141)\n\n# Change Summary\n\nAdds opt-in Linux load average metrics to the Rust `host_metrics`\nreceiver.\n\nWhen `families.load.enabled: true`, the receiver reads `/proc/loadavg`\nthrough the existing `host_view.root_path` abstraction and emits the\nCollector-compatible gauges:\n\n  - `system.cpu.load_average.1m`\n  - `system.cpu.load_average.5m`\n  - `system.cpu.load_average.15m`\n\nThe load family defaults to disabled because these metric names are\ndevelopment/experimental and are not registered in Semantic Conventions\n1.41.0.\n\n  ## What issue does this PR close?\n\n  * Closes #3067\n\n  ## How are these changes tested?\n\n- `cargo check -p otap-df-core-nodes --features otap-df-otap/crypto-ring\n--all-targets`\n- `cargo test -p otap-df-core-nodes --features otap-df-otap/crypto-ring\nhost_metrics_receiver` on Linux test VM\n  - `cargo xtask check` on Linux test VM\n- `npx markdownlint-cli\nrust/otap-dataflow/crates/core-nodes/src/receivers/host_metrics_receiver/README.md`\n  - `python3 tools/sanitycheck.py`\n\n  ## Are there any user-facing changes?\n\n  Yes. Users can now enable Linux load average metrics with:\n\n  ```yaml\n  families:\n    load:\n      enabled: true\n      interval: 30s\n```\n\n  ### Changelog\n\n  - [x] Added a .chloggen/*.yaml entry, OR this PR is a chore (indicated in title).",
          "timestamp": "2026-05-29T23:21:41Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/ddeb7d3c651e6fdb1abda29a396062b41b32389c"
        },
        "date": 1780195019321,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.37,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.8,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9997,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 16.09,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=16.2 MiB, error=0.5%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 17.2,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=17.0 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.31,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.6 MiB, error=1.4%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.85,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.8 MiB, error=0.4%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.24,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=28.2 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.94,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.0 MiB, error=0.1%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lalit Kumar Bhasin",
            "username": "lalitb",
            "email": "lalit_fin@yahoo.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "ddeb7d3c651e6fdb1abda29a396062b41b32389c",
          "message": "feat(host metrics receiver) - Add opt-in host load average metrics (#3141)\n\n# Change Summary\n\nAdds opt-in Linux load average metrics to the Rust `host_metrics`\nreceiver.\n\nWhen `families.load.enabled: true`, the receiver reads `/proc/loadavg`\nthrough the existing `host_view.root_path` abstraction and emits the\nCollector-compatible gauges:\n\n  - `system.cpu.load_average.1m`\n  - `system.cpu.load_average.5m`\n  - `system.cpu.load_average.15m`\n\nThe load family defaults to disabled because these metric names are\ndevelopment/experimental and are not registered in Semantic Conventions\n1.41.0.\n\n  ## What issue does this PR close?\n\n  * Closes #3067\n\n  ## How are these changes tested?\n\n- `cargo check -p otap-df-core-nodes --features otap-df-otap/crypto-ring\n--all-targets`\n- `cargo test -p otap-df-core-nodes --features otap-df-otap/crypto-ring\nhost_metrics_receiver` on Linux test VM\n  - `cargo xtask check` on Linux test VM\n- `npx markdownlint-cli\nrust/otap-dataflow/crates/core-nodes/src/receivers/host_metrics_receiver/README.md`\n  - `python3 tools/sanitycheck.py`\n\n  ## Are there any user-facing changes?\n\n  Yes. Users can now enable Linux load average metrics with:\n\n  ```yaml\n  families:\n    load:\n      enabled: true\n      interval: 30s\n```\n\n  ### Changelog\n\n  - [x] Added a .chloggen/*.yaml entry, OR this PR is a chore (indicated in title).",
          "timestamp": "2026-05-29T23:21:41Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/ddeb7d3c651e6fdb1abda29a396062b41b32389c"
        },
        "date": 1780249957344,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.13,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.78,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9961,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.65,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.9 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.65,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.7 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.76,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.2 MiB, error=2.8%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.57,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.4 MiB, error=3.8%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.4,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.6 MiB, error=2.9%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.77,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.0 MiB, error=0.7%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "renovate[bot]",
            "username": "renovate[bot]",
            "email": "29139614+renovate[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "74ec7428dc1d6fcf58fe69f19cfbb98eb6002ae6",
          "message": "chore(deps): update docker digest updates (#3147)\n\nThis PR contains the following updates:\n\n| Package | Type | Update | Change |\n|---|---|---|---|\n| docker.io/rust | stage | digest | `a9cfb75` → `f49565f` |\n| gcr.io/distroless/cc-debian13 | final | digest | `8f960b7` → `e1fd250`\n|\n| golang | stage | digest | `b54cbf5` → `2d6c802` |\n| python | final | digest | `5b3879b` → `c845af9` |\n\n---\n\n### Configuration\n\n📅 **Schedule**: (UTC)\n\n- Branch creation\n  - \"before 8am on the first day of the month\"\n- Automerge\n  - At any time (no schedule defined)\n\n🚦 **Automerge**: Disabled by config. Please merge this manually once you\nare satisfied.\n\n♻ **Rebasing**: Whenever PR becomes conflicted, or you tick the\nrebase/retry checkbox.\n\n👻 **Immortal**: This PR will be recreated if closed unmerged. Get\n[config\nhelp](https://redirect.github.com/renovatebot/renovate/discussions) if\nthat's undesired.\n\n---\n\n- [ ] <!-- rebase-check -->If you want to rebase/retry this PR, check\nthis box\n\n---\n\nThis PR was generated by [Mend Renovate](https://mend.io/renovate/).\nView the [repository job\nlog](https://developer.mend.io/github/open-telemetry/otel-arrow).\n\n<!--renovate-debug:eyJjcmVhdGVkSW5WZXIiOiI0My4yMDIuMSIsInVwZGF0ZWRJblZlciI6IjQzLjIwMi4xIiwidGFyZ2V0QnJhbmNoIjoibWFpbiIsImxhYmVscyI6WyJkZXBlbmRlbmNpZXMiXX0=-->\n\nCo-authored-by: renovate[bot] <29139614+renovate[bot]@users.noreply.github.com>",
          "timestamp": "2026-06-01T01:15:06Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/74ec7428dc1d6fcf58fe69f19cfbb98eb6002ae6"
        },
        "date": 1780281570915,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.17,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.79,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9979,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.93,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=16.0 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.39,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.7 MiB, error=2.2%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.3 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.98,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.5 MiB, error=2.2%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.4,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.8 MiB, error=2.0%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.13,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.5 MiB, error=0.9%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Cijo Thomas",
            "username": "cijothomas",
            "email": "cijo.thomas@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "43bb12cc2b86b6bbbdfbfd48431609a186a4b52b",
          "message": "Add OTAP-ATTR-OTAP saturation scaling tests (1,2,4,8 cores) (#3145)\n\n## Summary\n\nAdd OTAP saturation/scaling tests to measure OTAP throughput scaling\nacross core counts, matching the existing OTLP scaling tests.\n\n**Config:** OTAP receiver → attribute rename processor → OTAP exporter,\nzstd compression, batch size 512, 1KB synthetic logs.\n\n**Core layouts (NUMA-aware):**\n| Cores | SUT | Loadgen | Backend |\n|-------|-----|---------|---------|\n| 1 | 0 (1) | 32-41 (10) | 42-43 (2) |\n| 2 | 0-1 (2) | 32-51 (20) | 52-55 (4) |\n| 4 | 0-3 (4) | 32-63,96-119 (56) | 120-127 (8) |\n| 8 | 0-7 (8) | 32-63,96-127 (64) | 64-79 (16) |\n\n## Results (3 runs, highly consistent ±2%)\n\n| Cores | Throughput | SUT CPU | LG CPU (allocated) | BE CPU (allocated)\n| Scaling |\n|-------|-----------|---------|-------|-------|---------|\n| 1 | **2.47M** logs/sec | 100% | 10.0/10 ✅ | 0.63/2 | 100% |\n| 2 | **4.82M** logs/sec | 100% | 20.0/20 ✅ | 0.71/4 | 97% |\n| 4 | **9.04M** logs/sec | 100% ✅ | 56.0/56 ✅ | 2.35/8 | 92% |\n| 8 | **14.1M** logs/sec | 92% ⚠️ | 64.0/64 ⚠️ | 2.87/16 | 72% |\n\n### Analysis\n- **1-4 cores: fully saturated** — near-linear scaling (92-100%)\n- **8 cores: loadgen bottleneck** — used all 64 allocated cores, SUT\nonly at 92%. True throughput is higher.\n- **Backend is never the bottleneck** — peaks at ~3 cores out of 16\nallocated\n- **Per-core throughput: ~2.4-2.5M logs/sec** (vs OTLP ~120K — **~20x\nfaster**)\n\n### 8-core loadgen limitation\n\nThe 8-core SUT cannot be fully saturated due to a NUMA topology\nconstraint:\n- **CI machine:** 2-socket Intel Xeon 8358, 2 NUMA nodes × 64 logical\ncores (32 physical + 32 HT)\n- **SUT on NUMA0** (cores 0-7), **Loadgen on NUMA1** (cores 32-63,\n96-127 = 64 cores)\n- Placing loadgen on the same NUMA node as SUT causes significant\nthroughput reduction (tested: 14M → 8.7M)\n- 64 cores is the maximum loadgen allocation without cross-NUMA\ncontention\n- Each loadgen core produces ~220K logs/sec → 64 × 220K ≈ 14M,\ninsufficient for 8 × 2.5M = 20M theoretical max\n\n### Comparison with OTLP scaling (same test)\n| Cores | OTLP | OTAP | Speedup |\n|-------|------|------|---------|\n| 1 | 121K | 2.47M | 20.4x |\n| 2 | 264K | 4.82M | 18.3x |\n| 4 | 567K | 9.04M | 15.9x |\n| 8 | 1.03M | 14.1M | 13.7x |",
          "timestamp": "2026-06-01T18:19:04Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/43bb12cc2b86b6bbbdfbfd48431609a186a4b52b"
        },
        "date": 1780342144162,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 14.83,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.81,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9985,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.71,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.6 MiB, error=0.5%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.64,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.4 MiB, error=1.2%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.7,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.1 MiB, error=2.0%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.97,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.3 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.36,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.8 MiB, error=2.1%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.48,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.7 MiB, error=0.5%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "renovate[bot]",
            "username": "renovate[bot]",
            "email": "29139614+renovate[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "b31a3c75011eccdc455a74fcc4a9838eefc5a6da",
          "message": "fix(deps): update module go.opentelemetry.io/collector/pdata to v1.59.0 (#3162)\n\nThis PR contains the following updates:\n\n| Package | Change |\n[Age](https://docs.renovatebot.com/merge-confidence/) |\n[Confidence](https://docs.renovatebot.com/merge-confidence/) |\n|---|---|---|---|\n|\n[go.opentelemetry.io/collector/pdata](https://redirect.github.com/open-telemetry/opentelemetry-collector)\n| `v1.58.0` → `v1.59.0` |\n![age](https://developer.mend.io/api/mc/badges/age/go/go.opentelemetry.io%2fcollector%2fpdata/v1.59.0?slim=true)\n|\n![confidence](https://developer.mend.io/api/mc/badges/confidence/go/go.opentelemetry.io%2fcollector%2fpdata/v1.58.0/v1.59.0?slim=true)\n|\n\n---\n\n### Release Notes\n\n<details>\n<summary>open-telemetry/opentelemetry-collector\n(go.opentelemetry.io/collector/pdata)</summary>\n\n###\n[`v1.59.0`](https://redirect.github.com/open-telemetry/opentelemetry-collector/blob/HEAD/CHANGELOG.md#v1590v01530)\n\n##### 🛑 Breaking changes 🛑\n\n- `pkg/configoptional`: Stabilize feature gate\nconfigoptional.AddEnabledField\n([#&#8203;15333](https://redirect.github.com/open-telemetry/opentelemetry-collector/issues/15333))\n- `pkg/confmap`: Stabilize confmap.newExpandedValueSanitizer feature\ngate\n([#&#8203;15339](https://redirect.github.com/open-telemetry/opentelemetry-collector/issues/15339))\n- `pkg/exporterhelper`: mark exporter.PersistRequestContext as stable\n([#&#8203;15330](https://redirect.github.com/open-telemetry/opentelemetry-collector/issues/15330))\n- `pkg/otelcol`: Stabilize otelcol.printInitialConfig gate\n([#&#8203;15340](https://redirect.github.com/open-telemetry/opentelemetry-collector/issues/15340))\n- `pkg/pdata`: Remove pdata.useCustomProtoEncoding feature gate\n([#&#8203;15332](https://redirect.github.com/open-telemetry/opentelemetry-collector/issues/15332))\n- `pkg/service`: Stabilize telemetry.UseLocalHostAsDefaultMetricsAddress\ngate\n([#&#8203;15342](https://redirect.github.com/open-telemetry/opentelemetry-collector/issues/15342))\n- `pkg/xpdata`: Stabilize pdata.enableRefCounting feature gate\n([#&#8203;15331](https://redirect.github.com/open-telemetry/opentelemetry-collector/issues/15331))\n\n##### 🧰 Bug fixes 🧰\n\n- `pkg/config/configgrpc`: Fix memory corruption and fatal error in\nSnappy\n([#&#8203;15237](https://redirect.github.com/open-telemetry/opentelemetry-collector/issues/15237),\n[#&#8203;15320](https://redirect.github.com/open-telemetry/opentelemetry-collector/issues/15320))\n\n<!-- previous-version -->\n\n</details>\n\n---\n\n### Configuration\n\n📅 **Schedule**: (UTC)\n\n- Branch creation\n  - \"before 8am on Monday\"\n- Automerge\n  - At any time (no schedule defined)\n\n🚦 **Automerge**: Disabled by config. Please merge this manually once you\nare satisfied.\n\n♻ **Rebasing**: Whenever PR becomes conflicted, or you tick the\nrebase/retry checkbox.\n\n🔕 **Ignore**: Close this PR and you won't be reminded about this update\nagain.\n\n---\n\n- [ ] <!-- rebase-check -->If you want to rebase/retry this PR, check\nthis box\n\n---\n\nThis PR was generated by [Mend Renovate](https://mend.io/renovate/).\nView the [repository job\nlog](https://developer.mend.io/github/open-telemetry/otel-arrow).\n\n<!--renovate-debug:eyJjcmVhdGVkSW5WZXIiOiI0My4yMDYuMSIsInVwZGF0ZWRJblZlciI6IjQzLjIwNi4xIiwidGFyZ2V0QnJhbmNoIjoibWFpbiIsImxhYmVscyI6WyJkZXBlbmRlbmNpZXMiXX0=-->\n\n---------\n\nCo-authored-by: renovate[bot] <29139614+renovate[bot]@users.noreply.github.com>\nCo-authored-by: otelbot <197425009+otelbot@users.noreply.github.com>",
          "timestamp": "2026-06-01T23:18:45Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/b31a3c75011eccdc455a74fcc4a9838eefc5a6da"
        },
        "date": 1780370319135,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 14.91,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.78,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.999,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.76,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.7 MiB, error=0.4%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.34,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.5 MiB, error=0.8%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.83,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.0 MiB, error=1.2%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.13,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.2 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.95,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.4 MiB, error=1.9%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.7,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=39.9 MiB, error=0.6%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Cijo Thomas",
            "username": "cijothomas",
            "email": "cijo.thomas@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "39d17768106ad32f00b474b9c75b6b8fd740206b",
          "message": "df_engine: MVP weaver live-check for in-tree semconv events (#1613) (#3047)\n\nInitial wiring for #1613: validates one internal event\n(`tls.handshake.failed`) end-to-end via `weaver registry live-check` in\nCI. Establishes the registry → emit → live-check mechanism so subsequent\nPRs can backfill the remaining events and tighten gates.\n\nBuilds on #3049 (event_name / InstrumentationScope.name encoder change),\nwhich is already merged.\n\n## Changes\n\n- New in-tree semconv registry at `rust/otap-dataflow/semconv/` with one\n`type: event` group. `manifest.yaml` pulls upstream\n`semantic-conventions@v1.41.0` via `dependencies:` (no second checkout\nin CI).\n- New `configs/internal-events-otlp.yaml` wires `internal_telemetry` →\n`otlp_grpc` and a TLS-enabled `otlp` receiver whose handshakes are\nfailed by plaintext HTTP from CI.\n- New workflow `.github/workflows/df-engine-internal-observability.yml`\nholding the live-check job. Kept out of `rust-ci.yml` to convey\nlong-term intent and avoid polluting the rust workflow as the registry\ngrows. **Not in required status checks yet**, mirroring the staged\nrollout used for the host-metrics live-check. The assert step is\nregistry-driven: it discovers every declared event and fails if any\nreceived zero samples or has event-level violations.\n\n## Verified locally\n\n`weaver registry check` clean; `cargo xtask check` green; end-to-end\nsmoke produced `tls.handshake.failed` samples with 0 event-level\nviolations.\n\n## Deferred (follow-ups under #1613)\n\nBackfill remaining event names; attribute-level alignment (e.g. `error`\n→ `error.type` per OTel semconv); `InstrumentationScope.version`; xtask\nstatic drift check; promote workflow to required. Severity declaration\nin semconv is blocked on open-telemetry/weaver#1004 (the wire already\ncarries `severity_number = 13`).\n\nFollow-up: adopt `weaver-live-check-{start,stop}` composite actions once\nopen-telemetry/weaver#1448 merges to drop ~half the workflow\nboilerplate.",
          "timestamp": "2026-06-02T17:58:58Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/39d17768106ad32f00b474b9c75b6b8fd740206b"
        },
        "date": 1780427538359,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 14.46,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.83,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9979,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.58,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.3 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.45,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.1 MiB, error=1.9%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.82,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.8 MiB, error=0.1%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.22,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.1 MiB, error=4.5%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.96,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.8 MiB, error=0.6%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.22,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.1 MiB, error=0.3%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Cijo Thomas",
            "username": "cijothomas",
            "email": "cijo.thomas@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "9fb01d6d441d84fcdb5a0a75d377f041fa0cdfca",
          "message": "Add uncompressed bytes-per-log metric to traffic generator benchmarks (#3026)\n\nCloses #2987\n\nAdds a `logs_bytes_produced` counter metric to the traffic generator\nreceiver that tracks the total protobuf-encoded (uncompressed) bytes of\nlog payloads produced. The benchmark report SQL then computes\n`uncompressed_bytes_per_log` from this counter, enabling direct\ncomparison of uncompressed payload size against the egress (compressed)\nbytes per log.\n\n### Changes\n- **metrics.rs**: Added `logs_bytes_produced: Counter<u64>` with unit\n`By`\n- **mod.rs**: Record payload bytes in `export_pdata()` for log signals\n(captured before ownership move)\n- **integration_report_logs.yaml** & **report_logs.yaml**: Added\n`logs_bytes_produced` to metric filter and `uncompressed_bytes_per_log`\ncomputed metric to report SQL",
          "timestamp": "2026-06-02T22:17:51Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/9fb01d6d441d84fcdb5a0a75d377f041fa0cdfca"
        },
        "date": 1780455980466,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.12,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.78,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9966,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 16.46,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.9 MiB, error=3.4%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.39,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.7 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.48,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.2 MiB, error=4.3%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.44,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.4 MiB, error=0.4%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.23,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.6 MiB, error=2.3%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.82,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.1 MiB, error=0.6%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "albertlockett",
            "username": "albertlockett",
            "email": "a.lockett@f5.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "a7a04541634b883904108e499e52bbeb94ccfb6e",
          "message": "feat: added comment support in OPL (#3152)\n\n# Change Summary\n\n<!--\nReplace with a brief summary of the change in this PR\n-->\n\nAdds support for comments in OPL programs. Both inline comments (`//`)\nand block comments (`/* ... */`) are supported\n\n## What issue does this PR close?\n\n<!--\nWe highly recommend correlation of every PR to an issue\n-->\n\n* Closes https://github.com/open-telemetry/otel-arrow/issues/3151\n\n## How are these changes tested?\n\nUnit\n\n## Are there any user-facing changes?\n\nYes - this comment syntax is now available for OPL programs written in\nthe transform processor config.\n\n <!-- If yes, provide further info below -->\n\n### Changelog\n\n<!--\nUser-facing changes need a .chloggen/*.yaml entry. Copy the\nTEMPLATE.yaml\nin go/.chloggen/ or rust/otap-dataflow/.chloggen/ and fill in the\nfields.\nIf not required, include `chore` in the PR title.\n-->\n\n* [x] Added a `.chloggen/*.yaml` entry, OR this PR is a `chore`\n(indicated in title).",
          "timestamp": "2026-06-03T18:14:18Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/a7a04541634b883904108e499e52bbeb94ccfb6e"
        },
        "date": 1780514073488,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.38,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.77,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9989,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 16.31,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=16.2 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.42,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.9 MiB, error=3.1%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.62,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.5 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.62,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.6 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.15,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.8 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.98,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.2 MiB, error=0.5%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Jake Dern",
            "username": "JakeDern",
            "email": "33842784+JakeDern@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "ee0b8953fa04dee164e3f9149751559be8b05f2e",
          "message": "task(comparison_dashboard): Add comparisons to fluent bit (#3190)\n\n# Change Summary\n\nThis PR adds comparisons to fluent bit for logs across all comparisons.\nMetrics and traces are not included though we may want to add them in\nthe future as I think there is some support there.\n\n## What issue does this PR close?\n\n* Closes #3169\n\n## How are these changes tested?\n\n<img width=\"2335\" height=\"1572\" alt=\"image\"\nsrc=\"https://github.com/user-attachments/assets/17be789e-6aca-40da-aefb-b0fac929da7d\"\n/>\n\n## Are there any user-facing changes?\n\nYes new comparisons on the dashboard.\n\n### Changelog\n\n<!--\nUser-facing changes need a .chloggen/*.yaml entry. Copy the\nTEMPLATE.yaml\nin go/.chloggen/ or rust/otap-dataflow/.chloggen/ and fill in the\nfields.\nIf not required, include `chore` in the PR title.\n-->\n\n* [x] Added a `.chloggen/*.yaml` entry, OR this PR is a `chore`\n(indicated in title).",
          "timestamp": "2026-06-04T01:18:21Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/ee0b8953fa04dee164e3f9149751559be8b05f2e"
        },
        "date": 1780543779934,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.24,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.76,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9978,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.61,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=16.0 MiB, error=2.5%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.61,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.8 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.45,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.3 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.33,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.3 MiB, error=0.1%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.13,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.4 MiB, error=2.6%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.18,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=39.5 MiB, error=0.9%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Jake Dern",
            "username": "JakeDern",
            "email": "33842784+JakeDern@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "c6ed105cab28e537bf5c2c81a97e9b63677d3cff",
          "message": "fix(comparison_dashboard): Remove fluent bit otlpgrpc gzip/zstd suites (#3200)\n\n# Change Summary\n\nFluent bit seems to ignore compression settings on the otlp grpc path,\nso removing those suites.",
          "timestamp": "2026-06-04T03:45:28Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/c6ed105cab28e537bf5c2c81a97e9b63677d3cff"
        },
        "date": 1780600548024,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.51,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.76,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9928,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 16.73,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=16.3 MiB, error=2.8%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.07,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=17.0 MiB, error=6.0%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.53,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.6 MiB, error=0.1%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.4,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.6 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.92,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.7 MiB, error=4.2%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.36,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=39.9 MiB, error=1.3%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Jake Dern",
            "username": "JakeDern",
            "email": "33842784+JakeDern@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "c6ed105cab28e537bf5c2c81a97e9b63677d3cff",
          "message": "fix(comparison_dashboard): Remove fluent bit otlpgrpc gzip/zstd suites (#3200)\n\n# Change Summary\n\nFluent bit seems to ignore compression settings on the otlp grpc path,\nso removing those suites.",
          "timestamp": "2026-06-04T03:45:28Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/c6ed105cab28e537bf5c2c81a97e9b63677d3cff"
        },
        "date": 1780628318882,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 14.97,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.79,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.998,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.56,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.8 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.8,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.6 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.44,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.1 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.59,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.3 MiB, error=3.4%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.06,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.6 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.18,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.3 MiB, error=0.2%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Tom Tan",
            "username": "ThomsonTan",
            "email": "Tom.Tan@microsoft.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "082af67b453a42301bdb6f62fd00b1640b641d40",
          "message": "fix(otap): Transform processor config error on leading whitespace (#3219)\n\n# Change Summary\n\nIn `SignalScope::try_from`\n(`rust/otap-dataflow/crates/core-nodes/src/processors/transform_processor/mod.rs`),\nthe query slice is now trimmed of leading whitespace before the keyword\nchecks.\n\n## What issue does this PR close?\n\n<!--\nWe highly recommend correlation of every PR to an issue\n-->\n\n* Closes #3209 \n\n## How are these changes tested?\n\nAdded test and passed locally.\n\n## Are there any user-facing changes?\n\n <!-- If yes, provide further info below -->\n\n### Changelog\n\n<!--\nUser-facing changes need a .chloggen/*.yaml entry. Copy the\nTEMPLATE.yaml\nin go/.chloggen/ or rust/otap-dataflow/.chloggen/ and fill in the\nfields.\nIf not required, include `chore` in the PR title.\n-->\n\n* [x] Added a `.chloggen/*.yaml` entry, OR this PR is a `chore`\n(indicated in title).",
          "timestamp": "2026-06-05T16:49:35Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/082af67b453a42301bdb6f62fd00b1640b641d40"
        },
        "date": 1780685374025,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.16,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.79,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.995,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.86,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.9 MiB, error=7.3%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 17.05,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.7 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.34,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.3 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 22,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.5 MiB, error=2.4%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.44,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.8 MiB, error=2.3%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.95,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.4 MiB, error=1.1%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "albertlockett",
            "username": "albertlockett",
            "email": "a.lockett@f5.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f9b6074475f5c7916343ca39bf98b2879f053775",
          "message": "fix: replace OPL `exclude`/`date_time` keywords to match spec (#3180)\n\n# Change Summary\n\n<!--\nReplace with a brief summary of the change in this PR\n-->\n\nIn https://github.com/open-telemetry/otel-arrow/pull/3051 we are adding\na specification for OPL. It has some minor keyword differences from the\ncurrent implementation.\n\nThe keyword for the operation it specifies to remove attributes is\n`remove`, but currently we use `exclude`. I think `remove` is a more\nsensible name, so we'll make this change. (`project-away` will remain an\nalias`).\n\n```\n// before this would be `exclude attributes[\"x\"]`\nlogs | remove attributes[\"x\"]\n```\n\nThe tag we use for timestamp literals also changes to match the spec,\nfrom `date_time` to `timestamp`. This seems more sensible as well,\nbecause that is what the arrow type is called. E.g., now\ntimestamp/datetime literals will be defined like `timestamp\"...\"`\n\n## What issue does this PR close?\n\n<!--\nWe highly recommend correlation of every PR to an issue\n-->\n\n* Relates to #3051 \n\n## How are these changes tested?\n\nUnit tests\n\n## Are there any user-facing changes?\n\nYes - this is a breaking change to OPL syntax\n <!-- If yes, provide further info below -->\n\n### Changelog\n\n<!--\nUser-facing changes need a .chloggen/*.yaml entry. Copy the\nTEMPLATE.yaml\nin go/.chloggen/ or rust/otap-dataflow/.chloggen/ and fill in the\nfields.\nIf not required, include `chore` in the PR title.\n-->\n\n* [x] Added a `.chloggen/*.yaml` entry, OR this PR is a `chore`\n(indicated in title).",
          "timestamp": "2026-06-06T00:22:55Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/f9b6074475f5c7916343ca39bf98b2879f053775"
        },
        "date": 1780713748534,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.19,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.82,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9986,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.55,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=16.0 MiB, error=2.9%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.59,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.8 MiB, error=1.4%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.75,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.5 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 22.07,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.8 MiB, error=1.4%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.72,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=28.3 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.21,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.5 MiB, error=0.7%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "albertlockett",
            "username": "albertlockett",
            "email": "a.lockett@f5.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f9b6074475f5c7916343ca39bf98b2879f053775",
          "message": "fix: replace OPL `exclude`/`date_time` keywords to match spec (#3180)\n\n# Change Summary\n\n<!--\nReplace with a brief summary of the change in this PR\n-->\n\nIn https://github.com/open-telemetry/otel-arrow/pull/3051 we are adding\na specification for OPL. It has some minor keyword differences from the\ncurrent implementation.\n\nThe keyword for the operation it specifies to remove attributes is\n`remove`, but currently we use `exclude`. I think `remove` is a more\nsensible name, so we'll make this change. (`project-away` will remain an\nalias`).\n\n```\n// before this would be `exclude attributes[\"x\"]`\nlogs | remove attributes[\"x\"]\n```\n\nThe tag we use for timestamp literals also changes to match the spec,\nfrom `date_time` to `timestamp`. This seems more sensible as well,\nbecause that is what the arrow type is called. E.g., now\ntimestamp/datetime literals will be defined like `timestamp\"...\"`\n\n## What issue does this PR close?\n\n<!--\nWe highly recommend correlation of every PR to an issue\n-->\n\n* Relates to #3051 \n\n## How are these changes tested?\n\nUnit tests\n\n## Are there any user-facing changes?\n\nYes - this is a breaking change to OPL syntax\n <!-- If yes, provide further info below -->\n\n### Changelog\n\n<!--\nUser-facing changes need a .chloggen/*.yaml entry. Copy the\nTEMPLATE.yaml\nin go/.chloggen/ or rust/otap-dataflow/.chloggen/ and fill in the\nfields.\nIf not required, include `chore` in the PR title.\n-->\n\n* [x] Added a `.chloggen/*.yaml` entry, OR this PR is a `chore`\n(indicated in title).",
          "timestamp": "2026-06-06T00:22:55Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/f9b6074475f5c7916343ca39bf98b2879f053775"
        },
        "date": 1780768715936,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.07,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.79,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9989,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.83,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.9 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.42,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.7 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.98,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.2 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 22,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.4 MiB, error=2.6%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.87,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.8 MiB, error=0.4%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.33,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.5 MiB, error=0.4%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "albertlockett",
            "username": "albertlockett",
            "email": "a.lockett@f5.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f9b6074475f5c7916343ca39bf98b2879f053775",
          "message": "fix: replace OPL `exclude`/`date_time` keywords to match spec (#3180)\n\n# Change Summary\n\n<!--\nReplace with a brief summary of the change in this PR\n-->\n\nIn https://github.com/open-telemetry/otel-arrow/pull/3051 we are adding\na specification for OPL. It has some minor keyword differences from the\ncurrent implementation.\n\nThe keyword for the operation it specifies to remove attributes is\n`remove`, but currently we use `exclude`. I think `remove` is a more\nsensible name, so we'll make this change. (`project-away` will remain an\nalias`).\n\n```\n// before this would be `exclude attributes[\"x\"]`\nlogs | remove attributes[\"x\"]\n```\n\nThe tag we use for timestamp literals also changes to match the spec,\nfrom `date_time` to `timestamp`. This seems more sensible as well,\nbecause that is what the arrow type is called. E.g., now\ntimestamp/datetime literals will be defined like `timestamp\"...\"`\n\n## What issue does this PR close?\n\n<!--\nWe highly recommend correlation of every PR to an issue\n-->\n\n* Relates to #3051 \n\n## How are these changes tested?\n\nUnit tests\n\n## Are there any user-facing changes?\n\nYes - this is a breaking change to OPL syntax\n <!-- If yes, provide further info below -->\n\n### Changelog\n\n<!--\nUser-facing changes need a .chloggen/*.yaml entry. Copy the\nTEMPLATE.yaml\nin go/.chloggen/ or rust/otap-dataflow/.chloggen/ and fill in the\nfields.\nIf not required, include `chore` in the PR title.\n-->\n\n* [x] Added a `.chloggen/*.yaml` entry, OR this PR is a `chore`\n(indicated in title).",
          "timestamp": "2026-06-06T00:22:55Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/f9b6074475f5c7916343ca39bf98b2879f053775"
        },
        "date": 1780800416818,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.29,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.79,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.998,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.61,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=16.1 MiB, error=3.0%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.49,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.9 MiB, error=2.3%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.82,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.4 MiB, error=2.0%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 22,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.6 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.3,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.9 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.28,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.6 MiB, error=0.7%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "albertlockett",
            "username": "albertlockett",
            "email": "a.lockett@f5.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f9b6074475f5c7916343ca39bf98b2879f053775",
          "message": "fix: replace OPL `exclude`/`date_time` keywords to match spec (#3180)\n\n# Change Summary\n\n<!--\nReplace with a brief summary of the change in this PR\n-->\n\nIn https://github.com/open-telemetry/otel-arrow/pull/3051 we are adding\na specification for OPL. It has some minor keyword differences from the\ncurrent implementation.\n\nThe keyword for the operation it specifies to remove attributes is\n`remove`, but currently we use `exclude`. I think `remove` is a more\nsensible name, so we'll make this change. (`project-away` will remain an\nalias`).\n\n```\n// before this would be `exclude attributes[\"x\"]`\nlogs | remove attributes[\"x\"]\n```\n\nThe tag we use for timestamp literals also changes to match the spec,\nfrom `date_time` to `timestamp`. This seems more sensible as well,\nbecause that is what the arrow type is called. E.g., now\ntimestamp/datetime literals will be defined like `timestamp\"...\"`\n\n## What issue does this PR close?\n\n<!--\nWe highly recommend correlation of every PR to an issue\n-->\n\n* Relates to #3051 \n\n## How are these changes tested?\n\nUnit tests\n\n## Are there any user-facing changes?\n\nYes - this is a breaking change to OPL syntax\n <!-- If yes, provide further info below -->\n\n### Changelog\n\n<!--\nUser-facing changes need a .chloggen/*.yaml entry. Copy the\nTEMPLATE.yaml\nin go/.chloggen/ or rust/otap-dataflow/.chloggen/ and fill in the\nfields.\nIf not required, include `chore` in the PR title.\n-->\n\n* [x] Added a `.chloggen/*.yaml` entry, OR this PR is a `chore`\n(indicated in title).",
          "timestamp": "2026-06-06T00:22:55Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/f9b6074475f5c7916343ca39bf98b2879f053775"
        },
        "date": 1780855466140,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.06,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.82,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9958,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.41,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.9 MiB, error=3.0%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.43,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.7 MiB, error=1.7%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.04,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.3 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 22.28,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.6 MiB, error=3.0%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 29.12,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=28.2 MiB, error=3.2%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.73,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.3 MiB, error=1.4%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "albertlockett",
            "username": "albertlockett",
            "email": "a.lockett@f5.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f9b6074475f5c7916343ca39bf98b2879f053775",
          "message": "fix: replace OPL `exclude`/`date_time` keywords to match spec (#3180)\n\n# Change Summary\n\n<!--\nReplace with a brief summary of the change in this PR\n-->\n\nIn https://github.com/open-telemetry/otel-arrow/pull/3051 we are adding\na specification for OPL. It has some minor keyword differences from the\ncurrent implementation.\n\nThe keyword for the operation it specifies to remove attributes is\n`remove`, but currently we use `exclude`. I think `remove` is a more\nsensible name, so we'll make this change. (`project-away` will remain an\nalias`).\n\n```\n// before this would be `exclude attributes[\"x\"]`\nlogs | remove attributes[\"x\"]\n```\n\nThe tag we use for timestamp literals also changes to match the spec,\nfrom `date_time` to `timestamp`. This seems more sensible as well,\nbecause that is what the arrow type is called. E.g., now\ntimestamp/datetime literals will be defined like `timestamp\"...\"`\n\n## What issue does this PR close?\n\n<!--\nWe highly recommend correlation of every PR to an issue\n-->\n\n* Relates to #3051 \n\n## How are these changes tested?\n\nUnit tests\n\n## Are there any user-facing changes?\n\nYes - this is a breaking change to OPL syntax\n <!-- If yes, provide further info below -->\n\n### Changelog\n\n<!--\nUser-facing changes need a .chloggen/*.yaml entry. Copy the\nTEMPLATE.yaml\nin go/.chloggen/ or rust/otap-dataflow/.chloggen/ and fill in the\nfields.\nIf not required, include `chore` in the PR title.\n-->\n\n* [x] Added a `.chloggen/*.yaml` entry, OR this PR is a `chore`\n(indicated in title).",
          "timestamp": "2026-06-06T00:22:55Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/f9b6074475f5c7916343ca39bf98b2879f053775"
        },
        "date": 1780887009368,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 15.19,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.79,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9977,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.84,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=16.0 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.77,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.8 MiB, error=0.0%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.07,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=18.4 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.48,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.5 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.73,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.9 MiB, error=3.0%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.17,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.6 MiB, error=0.9%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "clhain",
            "username": "clhain",
            "email": "8164192+clhain@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "c960c42ebc7d3d7f2232fe97c3f7365d398be9c6",
          "message": "feat(clickhouse exporter): support cert only login (#4912)\n\n# Change summary\n\nThis MR adds an `auth: ssl_certificate` option to the ClickHouse\nexporter so it\ncan log in to ClickHouse users defined with `ssl_certificates` (i.e.\nidentified\nby their TLS client certificate CN/SAN) instead of a password.\n\nThe existing `auth: password` default is unchanged (supported with or\nwithout client cert presentation).\nThe implementation introduces a new `ClickhouseAuthMode` enum\ndeserialized from config,\na `ClickhouseAuth` resolved enum that the writer uses at request time,\nand cross-field validation at config parse time.\n\n## Related issue\n\n* Closes #4909 \n\n## Validation\n\n- New config validation tests cover every rejection path: missing\npassword for\npassword auth, non-empty password for cert auth, HTTP endpoint for cert\nauth,\nmissing TLS block, cert without key, key without cert, empty username,\nunknown\n  auth mode, and insecure TLS on HTTPS.\n- New mTLS integration tests\n(`ssl_certificate_auth_sends_certificate_login_headers`,\n  `ssl_certificate_auth_with_empty_password_sends_no_key_header`,\n`password_auth_sends_user_and_key_headers`) verify the exact HTTP\nheaders sent\n  over a real TLS connection for each auth mode.\n\n## User-facing changes\n\nNone by default.",
          "timestamp": "2026-11-25T07:54:17Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/c960c42ebc7d3d7f2232fe97c3f7365d398be9c6"
        },
        "date": 1795628210105,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.56,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.87,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9971,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.32,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.4 MiB, error=0.8%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 14.65,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=4.5%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.98,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.1 MiB, error=5.2%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.2,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=1.7%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.87,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.5 MiB, error=1.2%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.36,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.5 MiB, error=0.4%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Joshua MacDonald",
            "username": "jmacd",
            "email": "jmacd@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "3d5e706bb2a04269e25c72f3411e3cb99fedc0bf",
          "message": "chore(context): OTLP and OTAP receivers form arrival context through compiled bindings (#4815)\n\n# Chore Summary\n\nPart of step 4 of the pdata-context migration (#4541). The first commit\n(the engine `ArrivalHeaders::Iter` variant, with `Arrival` passed by\nvalue) is shared with #4814, so either PR can merge first. Review the\nsecond commit.\n\nThe OTLP gRPC/HTTP and OTAP receivers now declare `Arrival` and form\neach request's whole context through the compiled arrival binding.\n\n**Per receiver**\n- **OTLP gRPC:** streams metadata through `ArrivalHeaders::Iter`. Binary\nmetadata is decoded once. The authorized identity and the peer are also\npassed in.\n- **OTLP HTTP:** passes the native `HeaderMap` through\n`ArrivalHeaders::Http`, plus the identity and the peer.\n- **OTAP:** passes the peer only.\n\n**Behavior**\n- A formation failure rejects the request: gRPC `internal`, HTTP 500, or\nthe OTAP stream closes. Each is recorded as an `internal` rejection.\n- Startup fails with a configuration error if no arrival binding is\ncompiled.\n- `otlp_receiver` forwards the authorized identity based on\n`ArrivalBinding::captures_identity()`, instead of the legacy\n`authorized_identity_policy()` accessor.\n\n**Removed**\n- The direct `set_peer_addr`, `set_transport_headers` and\n`capture_authorized_identity` calls on these paths. The pdata helpers\nremain for tests only.\n\n**Test support**\n- `TestRuntime::set_receiver` installs a default arrival binding, as the\ncompiler does.\n- New `engine::testing::receiver::with_arrival_binding` for tests that\nbuild the handler by hand.\n\n**Tests**\n- New `otlp_startup_requires_arrival_binding` and\n`otap_startup_requires_arrival_binding`.\n- Validation: clippy is clean for engine, otap and core-nodes with\n`--tests`. Tests are left to CI.\n\n## Related issue\n\n* Part of #4541\n\n---------\n\nCo-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>\nCopilot-Session: 8f59437c-0128-48ae-a159-ec75aa693561\nCopilot-Session: 226cf0b6-8736-4e2e-b294-39983537eb64\nCopilot-Session: 3b712e8e-39e7-46a9-b3ba-80ebe4075665",
          "timestamp": "2026-11-25T23:29:51Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/3d5e706bb2a04269e25c72f3411e3cb99fedc0bf"
        },
        "date": 1795657970797,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.71,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.82,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.999,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.15,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.5 MiB, error=2.7%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.54,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=1.2%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.05,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=0.3%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.13,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.3 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.29,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=26.8 MiB, error=1.7%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.73,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=39.9 MiB, error=0.5%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Bartlomiej Plotka",
            "username": "bwplotka",
            "email": "bwplotka@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "036748eaad18de50f018b35370765247f1c56d5d",
          "message": "feat(telemetry): qualify default OTLP metric names with metric_set scope (#4741)\n\nQualifies default OTLP `Metric.name` values emitted by\n[`MetricsOtlpEncoder`](https://github.com/open-telemetry/otel-arrow/blob/148747a6d06fd30d32d2675fcf9169451e8cabed/rust/otap-dataflow/crates/telemetry/src/metrics/otlp.rs#L613-L619)\nas `<metric_set>.<field>` using a borrowed `StreamName` representation\nthat writes the scope prefix, `.`, and field name directly into the\nprotobuf buffer without per-export heap allocation.\n\nIn `otap-dataflow`, metrics are defined as short field names under\n`#[metric_set(name = \"...\")]` structs. For example,\n[`ReceiverReceivedMetrics`](https://github.com/open-telemetry/otel-arrow/blob/148747a6d06fd30d32d2675fcf9169451e8cabed/rust/otap-dataflow/crates/otap/src/metrics.rs#L232-L241),\n[`TopicRejectionMetrics`](https://github.com/open-telemetry/otel-arrow/blob/148747a6d06fd30d32d2675fcf9169451e8cabed/rust/otap-dataflow/crates/core-nodes/src/exporters/topic_exporter/metrics.rs#L49-L58),\nand\n[`TopicTrackedMetrics`](https://github.com/open-telemetry/otel-arrow/blob/148747a6d06fd30d32d2675fcf9169451e8cabed/rust/otap-dataflow/crates/core-nodes/src/exporters/topic_exporter/metrics.rs#L68-L77)\nall define a `messages` counter with different datapoint attributes:\n`{signal, outcome}`, `{signal, reason}`, and `{signal, result}`.\nPreviously, all three emitted `Metric.name = \"messages\"` and only\ndiffered by `InstrumentationScope.name`, colliding when OTLP backends or\nWeaver `live-check` key metrics by `Metric.name`. With this change, they\nemit `receiver.received.messages`, `exporter.topic.rejections.messages`,\nand `exporter.topic.tracked.messages`.\n\n<details><summary>Before and after example</summary>\n\n```rust\n#[metric_set(name = \"exporter.topic.rejections\", measurement_attributes = TopicRejectionAttributes)]\nstruct TopicRejectionMetrics {\n    #[metric(unit = \"{message}\")]\n    messages: Counter<u64>, // attributes: signal, reason\n}\n\n#[metric_set(name = \"exporter.topic.tracked\", measurement_attributes = TopicTrackedAttributes)]\nstruct TopicTrackedMetrics {\n    #[metric(unit = \"{message}\")]\n    messages: Counter<u64>, // attributes: signal, result\n}\n```\n\nBefore this PR:\n- `InstrumentationScope.name = \"receiver.received\"`, `Metric.name =\n\"messages\"`\n- `InstrumentationScope.name = \"exporter.topic.rejections\"`,\n`Metric.name = \"messages\"`\n- `InstrumentationScope.name = \"exporter.topic.tracked\"`, `Metric.name =\n\"messages\"`\n\nAfter this PR:\n- `InstrumentationScope.name = \"receiver.received\"`, `Metric.name =\n\"receiver.received.messages\"`\n- `InstrumentationScope.name = \"exporter.topic.rejections\"`,\n`Metric.name = \"exporter.topic.rejections.messages\"`\n- `InstrumentationScope.name = \"exporter.topic.tracked\"`, `Metric.name =\n\"exporter.topic.tracked.messages\"`\n\n</details>\n\n- Always qualifies default OTLP metric names as `<metric_set>.<field>`\n(including when a field starts with the metric-set name; use\n`stream.name` in a metric view for exact overrides).\n- Allows `MetricViewSelector::instrument_name` to match either the\nunqualified field name or the qualified `<metric_set>.<field>` name,\nwhile explicit `stream.name` overrides in metric views continue to\nreplace the full emitted `Metric.name`.\n\nPart of\n[otel-arrow#4737](https://github.com/open-telemetry/otel-arrow/issues/4737).\n\n1. `feat(telemetry): qualify default OTLP metric names with metric_set\nscope`\n\n**EDIT (maintainer)**: The default OTLP name is <metric_set>.<field>,\nincluding when the field already starts with the metric-set name. In the\nqueue set, bytes exports as queue.bytes, and queue.bytes exports as\nqueue.queue.bytes. This keeps the two fields distinct. An explicit\nstream.name overrides the full exported name.\n\n---------\n\nSigned-off-by: Bartek Plotka <bwplotka@gmail.com>",
          "timestamp": "2026-11-26T07:39:32Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/036748eaad18de50f018b35370765247f1c56d5d"
        },
        "date": 1795716141612,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.61,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.83,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9994,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.86,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.4 MiB, error=2.9%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.08,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=1.2%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.75,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=16.9 MiB, error=1.0%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.23,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.2 MiB, error=0.1%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.61,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=26.8 MiB, error=0.8%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.19,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.1 MiB, error=0.3%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lalit Kumar Bhasin",
            "username": "lalitb",
            "email": "lalit_fin@yahoo.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "04735ab25015e26692b3b6f735e87ba77b30795b",
          "message": "  chore(filelog): prepare checkpoint storage and file discovery at startup (#4931)\n\n# Change summary\n\nAdd Filelog startup code that checks Linux support for safe file opens\nbefore opening and recovering the checkpoint store. Discovery skips the\nreceiver’s checkpoint directory and walks each byte-identical include\nroot once.\n\nFor example, if a watched folder contains both `app.log` and the\ncheckpoint directory, discovery picks up `app.log` and skips the\ncheckpoint files. If an include names the checkpoint directory directly\nor through a symlink, startup reports a configuration error.\n\n  ## Related issue\n\nPart of Task 24 in #2844. End-to-end delivery and Ack handling will\nfollow in a separate PR.\n\n  ## Validation\n\nOn Linux, `cargo xtask check` passed, along with the focused Filelog\nsuite.\n\n  ## User-facing changes\n\n  None. The receiver lifecycle does not call the new startup code yet.",
          "timestamp": "2026-11-26T18:48:51Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/04735ab25015e26692b3b6f735e87ba77b30795b"
        },
        "date": 1795744091074,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.92,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.82,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9985,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.64,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.7 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.9,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.6 MiB, error=2.1%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.86,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.2 MiB, error=2.1%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.96,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=2.2%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.59,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.1 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.38,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.2 MiB, error=0.4%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "renovate[bot]",
            "username": "renovate[bot]",
            "email": "29139614+renovate[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "04c87cad179a51c4d3228576aed0165265851d9f",
          "message": "chore(deps): update rust patches and stable minors (#4842)\n\nThis PR contains the following updates:\n\n| Package | Type | Update | Change |\n|---|---|---|---|\n| [ahash](https://redirect.github.com/tkaitchuck/ahash) |\nworkspace.dependencies | patch | `0.8.12` → `0.8.14` |\n| [aws-config](https://redirect.github.com/smithy-lang/smithy-rs) |\nworkspace.dependencies | patch | `1.13.3` → `1.13.4` |\n|\n[aws-msk-iam-sasl-signer](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs)\n| workspace.dependencies | patch | `1.0.1` → `1.0.2` |\n| [blake3](https://redirect.github.com/BLAKE3-team/BLAKE3) |\nworkspace.dependencies | patch | `1.8.7` → `1.8.8` |\n| [clap](https://redirect.github.com/clap-rs/clap) |\nworkspace.dependencies | patch | `4.6.9` → `4.6.10` |\n| [crc32fast](https://redirect.github.com/srijs/rust-crc32fast) |\nworkspace.dependencies | patch | `1.5.5` → `1.5.6` |\n| [hyper](https://hyper.rs)\n([source](https://redirect.github.com/hyperium/hyper)) |\nworkspace.dependencies | minor | `1.12.0` → `1.13.0` |\n| [pest](https://pest.rs/)\n([source](https://redirect.github.com/pest-parser/pest)) |\nworkspace.dependencies | patch | `2.9.6` → `2.9.7` |\n| [pest_derive](https://pest.rs/)\n([source](https://redirect.github.com/pest-parser/pest)) |\nworkspace.dependencies | patch | `2.9.6` → `2.9.7` |\n| [regex](https://redirect.github.com/rust-lang/regex) |\nworkspace.dependencies | patch | `1.13.1` → `1.13.2` |\n| [sha2](https://redirect.github.com/RustCrypto/hashes) |\nworkspace.dependencies | patch | `0.11.1` → `0.11.2` |\n| [toml](https://redirect.github.com/toml-rs/toml) |\nworkspace.dependencies | patch | `1.2.2+spec-1.1.0` → `1.2.3` |\n| [zstd](https://redirect.github.com/gyscos/zstd-rs) |\nworkspace.dependencies | patch | `0.14.4` → `0.14.5` |\n\n---\n\n### Release Notes\n\n<details>\n<summary>tkaitchuck/ahash (ahash)</summary>\n\n###\n[`v0.8.14`](https://redirect.github.com/tkaitchuck/aHash/releases/tag/v0.8.14)\n\n[Compare\nSource](https://redirect.github.com/tkaitchuck/ahash/compare/v0.8.13...v0.8.14)\n\n#### What's Changed\n\n- Fix some typos by\n[@&#8203;BaldDemian](https://redirect.github.com/BaldDemian) in\n[tkaitchuck/aHash#275](https://redirect.github.com/tkaitchuck/aHash/pull/275)\n- docs: fix typos by [@&#8203;dciug](https://redirect.github.com/dciug)\nin\n[tkaitchuck/aHash#280](https://redirect.github.com/tkaitchuck/aHash/pull/280)\n- Avoid \\[u64; 4] -> \\[u128; 2] conversion. by\n[@&#8203;briansmith](https://redirect.github.com/briansmith) in\n[tkaitchuck/aHash#266](https://redirect.github.com/tkaitchuck/aHash/pull/266)\n- feat: Update getrandom to 0.4 by\n[@&#8203;Marwes](https://redirect.github.com/Marwes) in\n[tkaitchuck/aHash#287](https://redirect.github.com/tkaitchuck/aHash/pull/287)\n- Update hashbrown benchmark link by\n[@&#8203;TheIronBorn](https://redirect.github.com/TheIronBorn) in\n[tkaitchuck/aHash#262](https://redirect.github.com/tkaitchuck/aHash/pull/262)\n- Add serialization to RandomState struct by\n[@&#8203;alexeysofin](https://redirect.github.com/alexeysofin) in\n[tkaitchuck/aHash#284](https://redirect.github.com/tkaitchuck/aHash/pull/284)\n- Fix typo in comment about Knuth's PRNG constant by\n[@&#8203;PallHaraldsson](https://redirect.github.com/PallHaraldsson) in\n[tkaitchuck/aHash#293](https://redirect.github.com/tkaitchuck/aHash/pull/293)\n- Make serde compatible with no_std feature in Cargo.toml by\n[@&#8203;Masterchef365](https://redirect.github.com/Masterchef365) in\n[tkaitchuck/aHash#289](https://redirect.github.com/tkaitchuck/aHash/pull/289)\n- Allow but don't require getrandom 0.4 by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#294](https://redirect.github.com/tkaitchuck/aHash/pull/294)\n- Bump Rust version we test with by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#296](https://redirect.github.com/tkaitchuck/aHash/pull/296)\n- Fix the quality issues raised in\n[#&#8203;292](https://redirect.github.com/tkaitchuck/ahash/issues/292).\nby [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#295](https://redirect.github.com/tkaitchuck/aHash/pull/295)\n- Update Cargo.toml for getrandom on wasm by\n[@&#8203;Its-Just-Nans](https://redirect.github.com/Its-Just-Nans) in\n[tkaitchuck/aHash#290](https://redirect.github.com/tkaitchuck/aHash/pull/290)\n- fix: ensure consistent hashing for specialized owned and reference\ntypes by [@&#8203;agmbk](https://redirect.github.com/agmbk) in\n[tkaitchuck/aHash#286](https://redirect.github.com/tkaitchuck/aHash/pull/286)\n- Strengthen no panic checks by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#297](https://redirect.github.com/tkaitchuck/aHash/pull/297)\n- Make sure we don't depend on std without the cfg by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#298](https://redirect.github.com/tkaitchuck/aHash/pull/298)\n- Fix issues on other architectures by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#302](https://redirect.github.com/tkaitchuck/aHash/pull/302)\n- Revert reference specializations from\n[#&#8203;286](https://redirect.github.com/tkaitchuck/ahash/issues/286)\n(fixes\n[#&#8203;303](https://redirect.github.com/tkaitchuck/ahash/issues/303))\nby [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#305](https://redirect.github.com/tkaitchuck/aHash/pull/305)\n- Simplify build flags for aes vs fallback by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#304](https://redirect.github.com/tkaitchuck/aHash/pull/304)\n- Merge master\n([#&#8203;302](https://redirect.github.com/tkaitchuck/ahash/issues/302),\n[#&#8203;305](https://redirect.github.com/tkaitchuck/ahash/issues/305),\n[#&#8203;304](https://redirect.github.com/tkaitchuck/ahash/issues/304))\ninto 0.8 by [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck)\nin\n[tkaitchuck/aHash#306](https://redirect.github.com/tkaitchuck/aHash/pull/306)\n- Fix quality issues in finish, and optimize related paths by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#309](https://redirect.github.com/tkaitchuck/aHash/pull/309)\n- Test with SMHasher3 instead of rurban's SMHasher by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#308](https://redirect.github.com/tkaitchuck/aHash/pull/308)\n- Override BuildHasher::hash_one on stable as well by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#310](https://redirect.github.com/tkaitchuck/aHash/pull/310)\n- Merge master into release branch by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#311](https://redirect.github.com/tkaitchuck/aHash/pull/311)\n\n#### New Contributors\n\n- [@&#8203;BaldDemian](https://redirect.github.com/BaldDemian) made\ntheir first contribution in\n[tkaitchuck/aHash#275](https://redirect.github.com/tkaitchuck/aHash/pull/275)\n- [@&#8203;dciug](https://redirect.github.com/dciug) made their first\ncontribution in\n[tkaitchuck/aHash#280](https://redirect.github.com/tkaitchuck/aHash/pull/280)\n- [@&#8203;Marwes](https://redirect.github.com/Marwes) made their first\ncontribution in\n[tkaitchuck/aHash#287](https://redirect.github.com/tkaitchuck/aHash/pull/287)\n- [@&#8203;TheIronBorn](https://redirect.github.com/TheIronBorn) made\ntheir first contribution in\n[tkaitchuck/aHash#262](https://redirect.github.com/tkaitchuck/aHash/pull/262)\n- [@&#8203;alexeysofin](https://redirect.github.com/alexeysofin) made\ntheir first contribution in\n[tkaitchuck/aHash#284](https://redirect.github.com/tkaitchuck/aHash/pull/284)\n- [@&#8203;PallHaraldsson](https://redirect.github.com/PallHaraldsson)\nmade their first contribution in\n[tkaitchuck/aHash#293](https://redirect.github.com/tkaitchuck/aHash/pull/293)\n- [@&#8203;Masterchef365](https://redirect.github.com/Masterchef365)\nmade their first contribution in\n[tkaitchuck/aHash#289](https://redirect.github.com/tkaitchuck/aHash/pull/289)\n- [@&#8203;Its-Just-Nans](https://redirect.github.com/Its-Just-Nans)\nmade their first contribution in\n[tkaitchuck/aHash#290](https://redirect.github.com/tkaitchuck/aHash/pull/290)\n- [@&#8203;agmbk](https://redirect.github.com/agmbk) made their first\ncontribution in\n[tkaitchuck/aHash#286](https://redirect.github.com/tkaitchuck/aHash/pull/286)\n\n**Full Changelog**:\n<https://github.com/tkaitchuck/aHash/compare/v0.8.13...v0.8.14>\n\n###\n[`v0.8.13`](https://redirect.github.com/tkaitchuck/aHash/releases/tag/v0.8.13)\n\n[Compare\nSource](https://redirect.github.com/tkaitchuck/ahash/compare/v0.8.12...v0.8.13)\n\n#### What's Changed\n\nFixes a number of issues most notably\n[#&#8203;292](https://redirect.github.com/tkaitchuck/ahash/issues/292)\n\n**Full Changelog**:\n<https://github.com/tkaitchuck/aHash/compare/v0.8.12...v0.8.13>\n\n</details>\n\n<details>\n<summary>yuhao-su/aws-msk-iam-sasl-signer-rs\n(aws-msk-iam-sasl-signer)</summary>\n\n###\n[`v1.0.2`](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/blob/HEAD/CHANGELOG.md#102---2026-11-26)\n\n[Compare\nSource](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/compare/v1.0.1...v1.0.2)\n\n- Cap the token lifetime at the credentials' expiry, so clients refresh\nthe token before the credentials expire\n([#&#8203;14](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/14),\n[#&#8203;17](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/17))\n- Rewrite the examples, README and API docs\n([#&#8203;13](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/13))\n\n</details>\n\n<details>\n<summary>BLAKE3-team/BLAKE3 (blake3)</summary>\n\n###\n[`v1.8.8`](https://redirect.github.com/BLAKE3-team/BLAKE3/releases/tag/1.8.8)\n\n[Compare\nSource](https://redirect.github.com/BLAKE3-team/BLAKE3/compare/1.8.7...1.8.8)\n\nversion 1.8.8\n\nChanges since 1.8.7:\n\n-\n[#&#8203;582](https://redirect.github.com/BLAKE3-team/BLAKE3/issues/582)\nadds some alignment optimizations to make performance more\n  consistent for short inputs.\n- Soundness fix in `blake3_xof_many_avx512`, which is public but hidden\n  (for benchmarks). Callers using the documented API are unaffected.\n- `Hash::to_hex` and `Hash::from_hex` are more likely to be constant\n  time.\n\n</details>\n\n<details>\n<summary>clap-rs/clap (clap)</summary>\n\n###\n[`v4.6.10`](https://redirect.github.com/clap-rs/clap/blob/HEAD/CHANGELOG.md#4610---2026-11-24)\n\n[Compare\nSource](https://redirect.github.com/clap-rs/clap/compare/v4.6.9...v4.6.10)\n\n##### Performance\n\n- Reduce per-argument parse overhead\n\n</details>\n\n<details>\n<summary>srijs/rust-crc32fast (crc32fast)</summary>\n\n###\n[`v1.5.6`](https://redirect.github.com/srijs/rust-crc32fast/compare/v1.5.5...v1.5.6)\n\n[Compare\nSource](https://redirect.github.com/srijs/rust-crc32fast/compare/v1.5.5...v1.5.6)\n\n</details>\n\n<details>\n<summary>hyperium/hyper (hyper)</summary>\n\n###\n[`v1.13.0`](https://redirect.github.com/hyperium/hyper/blob/HEAD/CHANGELOG.md#v1130-2026-11-23)\n\n[Compare\nSource](https://redirect.github.com/hyperium/hyper/compare/v1.12.0...v1.13.0)\n\n##### Bug Fixes\n\n- **client:** fail parked h2 request with connection error on close\n([#&#8203;4275](https://redirect.github.com/hyperium/hyper/issues/4275))\n([dea9acb5](https://redirect.github.com/hyperium/hyper/commit/dea9acb5344e0e34bb9196f5493464db68edd24a),\ncloses\n[#&#8203;4269](https://redirect.github.com/hyperium/hyper/issues/4269))\n- **http1:**\n- preserve streaming bodies when coercing HTTP/2 requests\n([#&#8203;4236](https://redirect.github.com/hyperium/hyper/issues/4236))\n([21da6a59](https://redirect.github.com/hyperium/hyper/commit/21da6a59db9a90631302e7b173c106b723b9065f))\n- prevent `SendRequest` from reporting ready while a request is pending\n([#&#8203;4247](https://redirect.github.com/hyperium/hyper/issues/4247))\n([47c725c4](https://redirect.github.com/hyperium/hyper/commit/47c725c459ede66e68ad705f7da9a901abbbdc17),\ncloses\n[#&#8203;4246](https://redirect.github.com/hyperium/hyper/issues/4246))\n- avoid adding connection-close to 101 responses\n([#&#8203;4248](https://redirect.github.com/hyperium/hyper/issues/4248))\n([ac3f9501](https://redirect.github.com/hyperium/hyper/commit/ac3f9501de373388fb9914e285134cfec2283bd8),\ncloses\n[#&#8203;4244](https://redirect.github.com/hyperium/hyper/issues/4244))\n- error when final body chunk is shorter than content-length\n([#&#8203;4270](https://redirect.github.com/hyperium/hyper/issues/4270))\n([75062064](https://redirect.github.com/hyperium/hyper/commit/750620646ba0777daa45be3d82bd1704dcf470b8))\n- drop Content-Length when a response also has Transfer-Encoding\n([#&#8203;4264](https://redirect.github.com/hyperium/hyper/issues/4264))\n([378f8479](https://redirect.github.com/hyperium/hyper/commit/378f8479b8b703d098b46de1cec9ea648f12ea69),\ncloses\n[#&#8203;4263](https://redirect.github.com/hyperium/hyper/issues/4263))\n- drain in-flight requests before dispatcher shutdown\n([#&#8203;4222](https://redirect.github.com/hyperium/hyper/issues/4222))\n([97fff93e](https://redirect.github.com/hyperium/hyper/commit/97fff93e53f9e6a993f2d6a25d50883b7b8752a7),\ncloses\n[#&#8203;4202](https://redirect.github.com/hyperium/hyper/issues/4202))\n- **http2:**\n- report zero body size hint for HEAD responses\n([#&#8203;4237](https://redirect.github.com/hyperium/hyper/issues/4237))\n([4e1c0fbb](https://redirect.github.com/hyperium/hyper/commit/4e1c0fbb9db68936c952c481321d96f536568283))\n- prevent requests from hanging during concurrent connection shutdown\nrace\n([#&#8203;4242](https://redirect.github.com/hyperium/hyper/issues/4242))\n([5634b91d](https://redirect.github.com/hyperium/hyper/commit/5634b91d607ba1b781699765b22f16fd6ec1c8b7))\n- strip all headers named in every Connection header\n([#&#8203;4271](https://redirect.github.com/hyperium/hyper/issues/4271))\n([a44e32a7](https://redirect.github.com/hyperium/hyper/commit/a44e32a7f85a1f98e34307ae17985c0bc1349a03))\n- keep connection open after rejecting CONNECT\n([#&#8203;4235](https://redirect.github.com/hyperium/hyper/issues/4235))\n([88520c3e](https://redirect.github.com/hyperium/hyper/commit/88520c3eaea391f8ba49591a84f8439998b76191))\n\n##### Features\n\n- **http2:** add an executor getter for server and client\n([#&#8203;4250](https://redirect.github.com/hyperium/hyper/issues/4250))\n([b638fc0d](https://redirect.github.com/hyperium/hyper/commit/b638fc0de351987f3eaffa2bdabd393c8679a9e8))\n\n</details>\n\n<details>\n<summary>pest-parser/pest (pest)</summary>\n\n###\n[`v2.9.7`](https://redirect.github.com/pest-parser/pest/releases/tag/v2.9.7)\n\n[Compare\nSource](https://redirect.github.com/pest-parser/pest/compare/v2.9.6...v2.9.7)\n\n#### What's Changed\n\n- ci: add gh actions lock by\n[@&#8203;tomtau](https://redirect.github.com/tomtau) in\n[#&#8203;1239](https://redirect.github.com/pest-parser/pest/pull/1239)\n- Reduce per-entry overhead of the stack guard and call-limit check by\n[@&#8203;tomtau](https://redirect.github.com/tomtau) in\n[#&#8203;1241](https://redirect.github.com/pest-parser/pest/pull/1241)\n\n**Full Changelog**:\n<https://github.com/pest-parser/pest/compare/v2.9.6...v2.9.7>\n\n#### Warning: Semantic Versioning\n\nNote that the node tag feature in 2.6.0 was a technically\nsemver-breaking change even though it is a backwards-compatible /\nnon-breaking change in the meta-grammar. There may be similar\nnon-breaking changes to the meta-grammar between minor versions in the\nfuture. These non-breaking changes, however, may translate into\nsemver-breaking changes due to the additional variants propagated from\nthe generated `Rule` enum.\n\nThis new feature caused issues in some Cargo version resolution\nsituations where Cargo mixed different versions of pest dependencies.\nFor this reason, these \"grammar non-breaking but semver-breaking\"\nchanges are now available only under the \"grammar-extras\" feature flag.\nIf you would like to use node tags (or other future grammar features),\nyou can do so by enabling this flag on the pest_derive crate in your\nCargo.toml:\n\n```\n...\npest_derive = { version = \"2.9\", features = [\"grammar-extras\"] }\n```\n\npest 2.9.3 and 2.9.4 required a `stacker` dependency which relies on a C\ncompiler toolchain; this was made optional for non-native targets and\ncan be opt-in enabled with the feature flag in those targets (see\n[native stack\nguard](https://redirect.github.com/pest-parser/pest#native-stack-guard)\nnotes in README):\n\n```\n...\npest = { version = \"2.9.5\", features = [\"stack-guard\"] }\n```\n\n</details>\n\n<details>\n<summary>rust-lang/regex (regex)</summary>\n\n###\n[`v1.13.2`](https://redirect.github.com/rust-lang/regex/blob/HEAD/CHANGELOG.md#1132-2026-11-17)\n\n[Compare\nSource](https://redirect.github.com/rust-lang/regex/compare/1.13.1...1.13.2)\n\n\\===================\nBug fixes:\n\n-\n[#&#8203;1333](https://redirect.github.com/rust-lang/regex/issues/1333):\n  Fix a glob syntax error in `package.include`.\n-\n[#&#8203;1388](https://redirect.github.com/rust-lang/regex/issues/1388),\n[#&#8203;1344](https://redirect.github.com/rust-lang/regex/issues/1344):\n  Panic in `BoundedBacktracker` when haystack length exceeds capacity.\n-\n[#&#8203;1389](https://redirect.github.com/rust-lang/regex/issues/1389):\n  Revert default pool capacity change.\n-\n[#&#8203;1394](https://redirect.github.com/rust-lang/regex/issues/1394),\n[#&#8203;1392](https://redirect.github.com/rust-lang/regex/issues/1392):\n  Allow Parser to be reused in `regex-syntax`.\n-\n[#&#8203;1395](https://redirect.github.com/rust-lang/regex/issues/1395),\n[#&#8203;1393](https://redirect.github.com/rust-lang/regex/issues/1393):\n  Make Position's Ord match Eq in `regex-syntax`.\n-\n[#&#8203;1400](https://redirect.github.com/rust-lang/regex/issues/1400):\nFix incorrect match offsets for alternations whose branches start with\nthe\n  same repetition.\n-\n[#&#8203;1415](https://redirect.github.com/rust-lang/regex/issues/1415):\n  Avoid PikeVM panic with excess capture slots.\n-\n[#&#8203;1417](https://redirect.github.com/rust-lang/regex/issues/1417):\n  The `Pattern` trait now requires `unsafe`.\n-\n[#&#8203;1419](https://redirect.github.com/rust-lang/regex/issues/1419):\n  Read the high half of a serialized `ByteSet` from the right offset.\n-\n[a1e367b](https://redirect.github.com/rust-lang/regex/commit/a1e367bbb6a51aaad2d0b23a74608c09a3a50b87):\n  Fix a bug when `WhichCaptures::None` is used.\n-\n[#&#8203;1406](https://redirect.github.com/rust-lang/regex/issues/1406):\n  Fix off-by-one error.\n\nEnhancements:\n\n-\n[80b9d14](https://redirect.github.com/rust-lang/regex/commit/80b9d14e4be9f0b703a742d11c064abce05f210b):\n  Add is_match_with to `regex-automata::meta::Regex`.\n\nPerformance:\n\n-\n[#&#8203;1352](https://redirect.github.com/rust-lang/regex/issues/1352):\n  Do codepoint range canonicalization in-place.\n\nDocumentation:\n\n-\n[#&#8203;1380](https://redirect.github.com/rust-lang/regex/issues/1380):\n  Document overflow for `Span::offset`.\n\n</details>\n\n<details>\n<summary>RustCrypto/hashes (sha2)</summary>\n\n###\n[`v0.11.2`](https://redirect.github.com/RustCrypto/hashes/compare/sha2-v0.11.1...sha2-v0.11.2)\n\n[Compare\nSource](https://redirect.github.com/RustCrypto/hashes/compare/sha2-v0.11.1...sha2-v0.11.2)\n\n</details>\n\n<details>\n<summary>toml-rs/toml (toml)</summary>\n\n###\n[`v1.2.3`](https://redirect.github.com/toml-rs/toml/compare/toml-v1.2.2...toml-v1.2.3)\n\n[Compare\nSource](https://redirect.github.com/toml-rs/toml/compare/toml-v1.2.2...toml-v1.2.3)\n\n</details>\n\n<details>\n<summary>gyscos/zstd-rs (zstd)</summary>\n\n###\n[`v0.14.5`](https://redirect.github.com/gyscos/zstd-rs/releases/tag/v0.14.5):\nzstd 0.14.5\n\n[Compare\nSource](https://redirect.github.com/gyscos/zstd-rs/compare/v0.14.4...v0.14.5)\n\n### zstd 0.14.5, zstd-safe 8.4.0, zstd-sys 2.2.0\n\nThis release bundles zstd 1.6.0, which fixes\n[CVE-2026-124851](https://www.cve.org/CVERecord?id=CVE-2026-124851) and\na\nbatch of memory-safety bugs ([upstream release\nnotes](https://redirect.github.com/facebook/zstd/releases/tag/v1.6.0)).\nUpdating is recommended. It also fixes three soundness issues in\nzstd-safe\n([#&#8203;401](https://redirect.github.com/gyscos/zstd-rs/issues/401),\n[#&#8203;415](https://redirect.github.com/gyscos/zstd-rs/issues/415),\n[#&#8203;416](https://redirect.github.com/gyscos/zstd-rs/issues/416)).\n\nWith `pkg-config`, the system's zstd library is used instead of the\nbundled\none: update it to 1.6.0 to get the upstream fixes.\n\nRust 1.64 remains supported.\n\n#### zstd-sys 2.2.0+zstd.1.6.0\n\n- Bundle zstd 1.6.0\n([#&#8203;420](https://redirect.github.com/gyscos/zstd-rs/issues/420),\nthanks [@&#8203;emschwartz](https://redirect.github.com/emschwartz)). It\nalso fixes the wasm build\n  with zstd 1.6.0.\n- zstd 1.6.0 made these part of its stable API, so they no longer need\nthe\n  `experimental` feature: `ZSTD_getFrameHeader`, `ZSTD_FrameHeader`,\n  `ZSTD_FrameType_e`, `ZSTD_createDDict_byReference`,\n`ZSTD_CCtx_loadDictionary_advanced`,\n`ZSTD_DCtx_loadDictionary_advanced`,\n  `ZSTD_dictContentType_e` and `ZSTD_dictLoadMethod_e`.\n- `experimental`: zstd 1.6.0 removed `ZSTD_copyCCtx` and\n`ZSTD_copyDCtx`, and\n  added `ZSTD_isDeterministicBuild`.\n- zstd 1.6.0 disables legacy format support by default, but the `legacy`\n  feature keeps working as before (on by default).\n\n#### zstd-safe 8.4.0\n\nNew API:\n\n- `get_frame_header()` returns a frame's header (`FrameHeader`, zstd's\nown\n  struct), or how much of the frame it needs (`FrameHeaderStatus`).\n  `get_frame_header_advanced()` takes a `FrameFormat` (`experimental`).\n- `CCtx::load_dictionary_advanced()` and\n`DCtx::load_dictionary_advanced()`\ntake a `DictContentType`. `ref_dictionary()` borrows the dictionary\ninstead\n  of copying it.\n- `DDict::create_by_reference()` no longer needs `experimental`.\n- Worker threads with owned data: `CCtx::set_cdict()`,\n`CCtx::set_prefix()`,\n  `CCtx::compress_with_cdict()`, `CCtx::compress_with_prefix()`,\n  `CDict::create_by_reference_owned()` (`experimental`), and\n  `CCtx::frame_workers()`, which tells how many workers a frame gets.\n\nFixes:\n\n- Leaking a `CCtx` in the middle of a multithreaded frame that reads a\nborrowed dictionary or prefix no longer lets the workers read it after\nthe\nborrow ends\n([#&#8203;401](https://redirect.github.com/gyscos/zstd-rs/issues/401),\n[#&#8203;411](https://redirect.github.com/gyscos/zstd-rs/issues/411)).\n- The block API no longer reads memory that an earlier one-shot call\nonly\nborrowed, or state zstd never set up\n([#&#8203;415](https://redirect.github.com/gyscos/zstd-rs/issues/415),\n[#&#8203;417](https://redirect.github.com/gyscos/zstd-rs/issues/417)).\n- `NoOp` no longer writes through a stale pointer when a `WriteBuf`'s\ncapacity changes between calls\n([#&#8203;416](https://redirect.github.com/gyscos/zstd-rs/issues/416),\n[#&#8203;417](https://redirect.github.com/gyscos/zstd-rs/issues/417)).\n- Worker tracking stays in step with zstd: in `compress2()` when the\n  destination panics, with stale pledged sizes, and with clamped\n`NbWorkers`\n([#&#8203;407](https://redirect.github.com/gyscos/zstd-rs/issues/407)).\n- One-shot calls end their session before the `WriteBuf` runs, so a\npanicking destination no longer leaves the context pointing at borrowed\nbuffers\n([#&#8203;409](https://redirect.github.com/gyscos/zstd-rs/issues/409)).\n\nBehaviour changes:\n\n- With worker threads, a streaming frame that reads borrowed data (a\nprefix\nfrom `ref_prefix()`, a `CDict` made by `create_by_reference()`, a\ndictionary\n  from `ref_dictionary()`) runs on the calling thread, and `JobSize`,\n`OverlapSizeLog` and `RSyncable` have no effect on it. `compress2()` and\n  the owned variants above keep the workers.\n- `NbWorkers` is refused (`parameter_unsupported`) without the `zstdmt`\n  feature, even when the linked zstd library has threads. `zstdmt` now\n  enables `alloc`.\n- `compress_block()` / `decompress_block()` run in block sessions of\ntheir\n  own: any other `&mut self` method ends the session, and a failed block\n  call poisons the context until a reset.\n- `WriteBuf`'s contract now says its capacity and pointer must not\nchange\n  while zstd-safe uses the buffer (they may between uses, as a `Vec`'s\n  does). Every implementation in this crate already did; check your own\n  `unsafe impl WriteBuf`.\n\n#### zstd 0.14.5\n\n- `DecoderDictionary::new()` and `try_new()` no longer need\n`experimental`.\n- `EncoderDictionary` is `Clone`, and `EncoderDictionary::from_cdict()`\nwraps\nany prepared dictionary. Encoders and compressors keep their own handle,\nso\n`with_prepared_dictionary()` only needs the dictionary's bytes to\noutlive\n  them.\n- `write::Encoder::with_prefix()` takes a prefix the encoder owns, and\n`bulk::Compressor::compress_with_prefix()` borrows one for a single\ncall:\n  both keep the worker threads.\n- Out of memory: failing to allocate a compression context now returns\nan\n  `OutOfMemory` error instead of panicking. The decoders report\n  `OutOfMemory` (they said `Other`), and so does zstd's own\n`memory_allocation` error, which no longer carries a `zstd::Error`. None\nof these errors allocate\n([#&#8203;414](https://redirect.github.com/gyscos/zstd-rs/issues/414),\nthanks [@&#8203;gleocadie](https://redirect.github.com/gleocadie), and\n[#&#8203;418](https://redirect.github.com/gyscos/zstd-rs/issues/418)).\n- `write::Encoder` no longer writes a second, empty frame when flushed\nwhile\n  a finish is being retried. Behaviour change: `write()` in that state\nreturns the \"encoder is finished\" error\n([#&#8203;404](https://redirect.github.com/gyscos/zstd-rs/issues/404)).\n- `AutoFinishEncoder` and `AutoFlushDecoder` no longer abort the process\nwhen the writer or callback panics while another panic unwinds\n([#&#8203;404](https://redirect.github.com/gyscos/zstd-rs/issues/404)).\n\n#### Upgrading with the `experimental` feature\n\nzstd-safe up to 8.2 has `CCtx::try_clone()` and `DCtx::try_clone()`\nbehind\n`experimental`, and they call the functions zstd 1.6.0 removed: with\n`experimental`, those versions no longer build against zstd-sys 2.2.0.\nUpdate to zstd-safe 8.4.0 (zstd 0.14.5), or stay on the previous\nzstd-sys\nwith `cargo update -p zstd-sys --precise 2.1.3+zstd.1.5.7`.\n\nThe same applies to the 0.13 line: zstd 0.13 picks up zstd-sys 2.2.0\n(and\nzstd 1.6.0) on `cargo update`, except with `experimental`.\n\n</details>\n\n---\n\n### Configuration\n\n📅 **Schedule**: (UTC)\n\n- Branch creation\n  - \"before 8am on Friday\"\n- Automerge\n  - At any time (no schedule defined)\n\n🚦 **Automerge**: Disabled by config. Please merge this manually once you\nare satisfied.\n\n♻ **Rebasing**: Whenever PR becomes conflicted, or you tick the\nrebase/retry checkbox.\n\n👻 **Immortal**: This PR will be recreated if closed unmerged. Get\n[config\nhelp](https://redirect.github.com/renovatebot/renovate/discussions) if\nthat's undesired.\n\n---\n\n- [ ] <!-- rebase-check -->If you want to rebase/retry this PR, check\nthis box\n\n---\n\nThis PR was generated by [Mend Renovate](https://mend.io/renovate/).\nView the [repository job\nlog](https://developer.mend.io/github/open-telemetry/otel-arrow).\n\n<!--renovate-debug:eyJjcmVhdGVkSW5WZXIiOiI0NC4yNDkuMSIsInVwZGF0ZWRJblZlciI6IjQ0LjI2Mi4xIiwidGFyZ2V0QnJhbmNoIjoibWFpbiIsImxhYmVscyI6WyJkZXBlbmRlbmNpZXMiXX0=-->\n\nCo-authored-by: renovate[bot] <29139614+renovate[bot]@users.noreply.github.com>",
          "timestamp": "2026-11-27T04:26:05Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/04c87cad179a51c4d3228576aed0165265851d9f"
        },
        "date": 1795800938641,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.43,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.89,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9977,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.3,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.3 MiB, error=0.1%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.24,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.2 MiB, error=0.3%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.65,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=1.9%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.19,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.56,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.6 MiB, error=3.4%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.38,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.7 MiB, error=0.9%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "renovate[bot]",
            "username": "renovate[bot]",
            "email": "29139614+renovate[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "04c87cad179a51c4d3228576aed0165265851d9f",
          "message": "chore(deps): update rust patches and stable minors (#4842)\n\nThis PR contains the following updates:\n\n| Package | Type | Update | Change |\n|---|---|---|---|\n| [ahash](https://redirect.github.com/tkaitchuck/ahash) |\nworkspace.dependencies | patch | `0.8.12` → `0.8.14` |\n| [aws-config](https://redirect.github.com/smithy-lang/smithy-rs) |\nworkspace.dependencies | patch | `1.13.3` → `1.13.4` |\n|\n[aws-msk-iam-sasl-signer](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs)\n| workspace.dependencies | patch | `1.0.1` → `1.0.2` |\n| [blake3](https://redirect.github.com/BLAKE3-team/BLAKE3) |\nworkspace.dependencies | patch | `1.8.7` → `1.8.8` |\n| [clap](https://redirect.github.com/clap-rs/clap) |\nworkspace.dependencies | patch | `4.6.9` → `4.6.10` |\n| [crc32fast](https://redirect.github.com/srijs/rust-crc32fast) |\nworkspace.dependencies | patch | `1.5.5` → `1.5.6` |\n| [hyper](https://hyper.rs)\n([source](https://redirect.github.com/hyperium/hyper)) |\nworkspace.dependencies | minor | `1.12.0` → `1.13.0` |\n| [pest](https://pest.rs/)\n([source](https://redirect.github.com/pest-parser/pest)) |\nworkspace.dependencies | patch | `2.9.6` → `2.9.7` |\n| [pest_derive](https://pest.rs/)\n([source](https://redirect.github.com/pest-parser/pest)) |\nworkspace.dependencies | patch | `2.9.6` → `2.9.7` |\n| [regex](https://redirect.github.com/rust-lang/regex) |\nworkspace.dependencies | patch | `1.13.1` → `1.13.2` |\n| [sha2](https://redirect.github.com/RustCrypto/hashes) |\nworkspace.dependencies | patch | `0.11.1` → `0.11.2` |\n| [toml](https://redirect.github.com/toml-rs/toml) |\nworkspace.dependencies | patch | `1.2.2+spec-1.1.0` → `1.2.3` |\n| [zstd](https://redirect.github.com/gyscos/zstd-rs) |\nworkspace.dependencies | patch | `0.14.4` → `0.14.5` |\n\n---\n\n### Release Notes\n\n<details>\n<summary>tkaitchuck/ahash (ahash)</summary>\n\n###\n[`v0.8.14`](https://redirect.github.com/tkaitchuck/aHash/releases/tag/v0.8.14)\n\n[Compare\nSource](https://redirect.github.com/tkaitchuck/ahash/compare/v0.8.13...v0.8.14)\n\n#### What's Changed\n\n- Fix some typos by\n[@&#8203;BaldDemian](https://redirect.github.com/BaldDemian) in\n[tkaitchuck/aHash#275](https://redirect.github.com/tkaitchuck/aHash/pull/275)\n- docs: fix typos by [@&#8203;dciug](https://redirect.github.com/dciug)\nin\n[tkaitchuck/aHash#280](https://redirect.github.com/tkaitchuck/aHash/pull/280)\n- Avoid \\[u64; 4] -> \\[u128; 2] conversion. by\n[@&#8203;briansmith](https://redirect.github.com/briansmith) in\n[tkaitchuck/aHash#266](https://redirect.github.com/tkaitchuck/aHash/pull/266)\n- feat: Update getrandom to 0.4 by\n[@&#8203;Marwes](https://redirect.github.com/Marwes) in\n[tkaitchuck/aHash#287](https://redirect.github.com/tkaitchuck/aHash/pull/287)\n- Update hashbrown benchmark link by\n[@&#8203;TheIronBorn](https://redirect.github.com/TheIronBorn) in\n[tkaitchuck/aHash#262](https://redirect.github.com/tkaitchuck/aHash/pull/262)\n- Add serialization to RandomState struct by\n[@&#8203;alexeysofin](https://redirect.github.com/alexeysofin) in\n[tkaitchuck/aHash#284](https://redirect.github.com/tkaitchuck/aHash/pull/284)\n- Fix typo in comment about Knuth's PRNG constant by\n[@&#8203;PallHaraldsson](https://redirect.github.com/PallHaraldsson) in\n[tkaitchuck/aHash#293](https://redirect.github.com/tkaitchuck/aHash/pull/293)\n- Make serde compatible with no_std feature in Cargo.toml by\n[@&#8203;Masterchef365](https://redirect.github.com/Masterchef365) in\n[tkaitchuck/aHash#289](https://redirect.github.com/tkaitchuck/aHash/pull/289)\n- Allow but don't require getrandom 0.4 by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#294](https://redirect.github.com/tkaitchuck/aHash/pull/294)\n- Bump Rust version we test with by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#296](https://redirect.github.com/tkaitchuck/aHash/pull/296)\n- Fix the quality issues raised in\n[#&#8203;292](https://redirect.github.com/tkaitchuck/ahash/issues/292).\nby [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#295](https://redirect.github.com/tkaitchuck/aHash/pull/295)\n- Update Cargo.toml for getrandom on wasm by\n[@&#8203;Its-Just-Nans](https://redirect.github.com/Its-Just-Nans) in\n[tkaitchuck/aHash#290](https://redirect.github.com/tkaitchuck/aHash/pull/290)\n- fix: ensure consistent hashing for specialized owned and reference\ntypes by [@&#8203;agmbk](https://redirect.github.com/agmbk) in\n[tkaitchuck/aHash#286](https://redirect.github.com/tkaitchuck/aHash/pull/286)\n- Strengthen no panic checks by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#297](https://redirect.github.com/tkaitchuck/aHash/pull/297)\n- Make sure we don't depend on std without the cfg by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#298](https://redirect.github.com/tkaitchuck/aHash/pull/298)\n- Fix issues on other architectures by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#302](https://redirect.github.com/tkaitchuck/aHash/pull/302)\n- Revert reference specializations from\n[#&#8203;286](https://redirect.github.com/tkaitchuck/ahash/issues/286)\n(fixes\n[#&#8203;303](https://redirect.github.com/tkaitchuck/ahash/issues/303))\nby [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#305](https://redirect.github.com/tkaitchuck/aHash/pull/305)\n- Simplify build flags for aes vs fallback by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#304](https://redirect.github.com/tkaitchuck/aHash/pull/304)\n- Merge master\n([#&#8203;302](https://redirect.github.com/tkaitchuck/ahash/issues/302),\n[#&#8203;305](https://redirect.github.com/tkaitchuck/ahash/issues/305),\n[#&#8203;304](https://redirect.github.com/tkaitchuck/ahash/issues/304))\ninto 0.8 by [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck)\nin\n[tkaitchuck/aHash#306](https://redirect.github.com/tkaitchuck/aHash/pull/306)\n- Fix quality issues in finish, and optimize related paths by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#309](https://redirect.github.com/tkaitchuck/aHash/pull/309)\n- Test with SMHasher3 instead of rurban's SMHasher by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#308](https://redirect.github.com/tkaitchuck/aHash/pull/308)\n- Override BuildHasher::hash_one on stable as well by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#310](https://redirect.github.com/tkaitchuck/aHash/pull/310)\n- Merge master into release branch by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#311](https://redirect.github.com/tkaitchuck/aHash/pull/311)\n\n#### New Contributors\n\n- [@&#8203;BaldDemian](https://redirect.github.com/BaldDemian) made\ntheir first contribution in\n[tkaitchuck/aHash#275](https://redirect.github.com/tkaitchuck/aHash/pull/275)\n- [@&#8203;dciug](https://redirect.github.com/dciug) made their first\ncontribution in\n[tkaitchuck/aHash#280](https://redirect.github.com/tkaitchuck/aHash/pull/280)\n- [@&#8203;Marwes](https://redirect.github.com/Marwes) made their first\ncontribution in\n[tkaitchuck/aHash#287](https://redirect.github.com/tkaitchuck/aHash/pull/287)\n- [@&#8203;TheIronBorn](https://redirect.github.com/TheIronBorn) made\ntheir first contribution in\n[tkaitchuck/aHash#262](https://redirect.github.com/tkaitchuck/aHash/pull/262)\n- [@&#8203;alexeysofin](https://redirect.github.com/alexeysofin) made\ntheir first contribution in\n[tkaitchuck/aHash#284](https://redirect.github.com/tkaitchuck/aHash/pull/284)\n- [@&#8203;PallHaraldsson](https://redirect.github.com/PallHaraldsson)\nmade their first contribution in\n[tkaitchuck/aHash#293](https://redirect.github.com/tkaitchuck/aHash/pull/293)\n- [@&#8203;Masterchef365](https://redirect.github.com/Masterchef365)\nmade their first contribution in\n[tkaitchuck/aHash#289](https://redirect.github.com/tkaitchuck/aHash/pull/289)\n- [@&#8203;Its-Just-Nans](https://redirect.github.com/Its-Just-Nans)\nmade their first contribution in\n[tkaitchuck/aHash#290](https://redirect.github.com/tkaitchuck/aHash/pull/290)\n- [@&#8203;agmbk](https://redirect.github.com/agmbk) made their first\ncontribution in\n[tkaitchuck/aHash#286](https://redirect.github.com/tkaitchuck/aHash/pull/286)\n\n**Full Changelog**:\n<https://github.com/tkaitchuck/aHash/compare/v0.8.13...v0.8.14>\n\n###\n[`v0.8.13`](https://redirect.github.com/tkaitchuck/aHash/releases/tag/v0.8.13)\n\n[Compare\nSource](https://redirect.github.com/tkaitchuck/ahash/compare/v0.8.12...v0.8.13)\n\n#### What's Changed\n\nFixes a number of issues most notably\n[#&#8203;292](https://redirect.github.com/tkaitchuck/ahash/issues/292)\n\n**Full Changelog**:\n<https://github.com/tkaitchuck/aHash/compare/v0.8.12...v0.8.13>\n\n</details>\n\n<details>\n<summary>yuhao-su/aws-msk-iam-sasl-signer-rs\n(aws-msk-iam-sasl-signer)</summary>\n\n###\n[`v1.0.2`](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/blob/HEAD/CHANGELOG.md#102---2026-11-26)\n\n[Compare\nSource](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/compare/v1.0.1...v1.0.2)\n\n- Cap the token lifetime at the credentials' expiry, so clients refresh\nthe token before the credentials expire\n([#&#8203;14](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/14),\n[#&#8203;17](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/17))\n- Rewrite the examples, README and API docs\n([#&#8203;13](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/13))\n\n</details>\n\n<details>\n<summary>BLAKE3-team/BLAKE3 (blake3)</summary>\n\n###\n[`v1.8.8`](https://redirect.github.com/BLAKE3-team/BLAKE3/releases/tag/1.8.8)\n\n[Compare\nSource](https://redirect.github.com/BLAKE3-team/BLAKE3/compare/1.8.7...1.8.8)\n\nversion 1.8.8\n\nChanges since 1.8.7:\n\n-\n[#&#8203;582](https://redirect.github.com/BLAKE3-team/BLAKE3/issues/582)\nadds some alignment optimizations to make performance more\n  consistent for short inputs.\n- Soundness fix in `blake3_xof_many_avx512`, which is public but hidden\n  (for benchmarks). Callers using the documented API are unaffected.\n- `Hash::to_hex` and `Hash::from_hex` are more likely to be constant\n  time.\n\n</details>\n\n<details>\n<summary>clap-rs/clap (clap)</summary>\n\n###\n[`v4.6.10`](https://redirect.github.com/clap-rs/clap/blob/HEAD/CHANGELOG.md#4610---2026-11-24)\n\n[Compare\nSource](https://redirect.github.com/clap-rs/clap/compare/v4.6.9...v4.6.10)\n\n##### Performance\n\n- Reduce per-argument parse overhead\n\n</details>\n\n<details>\n<summary>srijs/rust-crc32fast (crc32fast)</summary>\n\n###\n[`v1.5.6`](https://redirect.github.com/srijs/rust-crc32fast/compare/v1.5.5...v1.5.6)\n\n[Compare\nSource](https://redirect.github.com/srijs/rust-crc32fast/compare/v1.5.5...v1.5.6)\n\n</details>\n\n<details>\n<summary>hyperium/hyper (hyper)</summary>\n\n###\n[`v1.13.0`](https://redirect.github.com/hyperium/hyper/blob/HEAD/CHANGELOG.md#v1130-2026-11-23)\n\n[Compare\nSource](https://redirect.github.com/hyperium/hyper/compare/v1.12.0...v1.13.0)\n\n##### Bug Fixes\n\n- **client:** fail parked h2 request with connection error on close\n([#&#8203;4275](https://redirect.github.com/hyperium/hyper/issues/4275))\n([dea9acb5](https://redirect.github.com/hyperium/hyper/commit/dea9acb5344e0e34bb9196f5493464db68edd24a),\ncloses\n[#&#8203;4269](https://redirect.github.com/hyperium/hyper/issues/4269))\n- **http1:**\n- preserve streaming bodies when coercing HTTP/2 requests\n([#&#8203;4236](https://redirect.github.com/hyperium/hyper/issues/4236))\n([21da6a59](https://redirect.github.com/hyperium/hyper/commit/21da6a59db9a90631302e7b173c106b723b9065f))\n- prevent `SendRequest` from reporting ready while a request is pending\n([#&#8203;4247](https://redirect.github.com/hyperium/hyper/issues/4247))\n([47c725c4](https://redirect.github.com/hyperium/hyper/commit/47c725c459ede66e68ad705f7da9a901abbbdc17),\ncloses\n[#&#8203;4246](https://redirect.github.com/hyperium/hyper/issues/4246))\n- avoid adding connection-close to 101 responses\n([#&#8203;4248](https://redirect.github.com/hyperium/hyper/issues/4248))\n([ac3f9501](https://redirect.github.com/hyperium/hyper/commit/ac3f9501de373388fb9914e285134cfec2283bd8),\ncloses\n[#&#8203;4244](https://redirect.github.com/hyperium/hyper/issues/4244))\n- error when final body chunk is shorter than content-length\n([#&#8203;4270](https://redirect.github.com/hyperium/hyper/issues/4270))\n([75062064](https://redirect.github.com/hyperium/hyper/commit/750620646ba0777daa45be3d82bd1704dcf470b8))\n- drop Content-Length when a response also has Transfer-Encoding\n([#&#8203;4264](https://redirect.github.com/hyperium/hyper/issues/4264))\n([378f8479](https://redirect.github.com/hyperium/hyper/commit/378f8479b8b703d098b46de1cec9ea648f12ea69),\ncloses\n[#&#8203;4263](https://redirect.github.com/hyperium/hyper/issues/4263))\n- drain in-flight requests before dispatcher shutdown\n([#&#8203;4222](https://redirect.github.com/hyperium/hyper/issues/4222))\n([97fff93e](https://redirect.github.com/hyperium/hyper/commit/97fff93e53f9e6a993f2d6a25d50883b7b8752a7),\ncloses\n[#&#8203;4202](https://redirect.github.com/hyperium/hyper/issues/4202))\n- **http2:**\n- report zero body size hint for HEAD responses\n([#&#8203;4237](https://redirect.github.com/hyperium/hyper/issues/4237))\n([4e1c0fbb](https://redirect.github.com/hyperium/hyper/commit/4e1c0fbb9db68936c952c481321d96f536568283))\n- prevent requests from hanging during concurrent connection shutdown\nrace\n([#&#8203;4242](https://redirect.github.com/hyperium/hyper/issues/4242))\n([5634b91d](https://redirect.github.com/hyperium/hyper/commit/5634b91d607ba1b781699765b22f16fd6ec1c8b7))\n- strip all headers named in every Connection header\n([#&#8203;4271](https://redirect.github.com/hyperium/hyper/issues/4271))\n([a44e32a7](https://redirect.github.com/hyperium/hyper/commit/a44e32a7f85a1f98e34307ae17985c0bc1349a03))\n- keep connection open after rejecting CONNECT\n([#&#8203;4235](https://redirect.github.com/hyperium/hyper/issues/4235))\n([88520c3e](https://redirect.github.com/hyperium/hyper/commit/88520c3eaea391f8ba49591a84f8439998b76191))\n\n##### Features\n\n- **http2:** add an executor getter for server and client\n([#&#8203;4250](https://redirect.github.com/hyperium/hyper/issues/4250))\n([b638fc0d](https://redirect.github.com/hyperium/hyper/commit/b638fc0de351987f3eaffa2bdabd393c8679a9e8))\n\n</details>\n\n<details>\n<summary>pest-parser/pest (pest)</summary>\n\n###\n[`v2.9.7`](https://redirect.github.com/pest-parser/pest/releases/tag/v2.9.7)\n\n[Compare\nSource](https://redirect.github.com/pest-parser/pest/compare/v2.9.6...v2.9.7)\n\n#### What's Changed\n\n- ci: add gh actions lock by\n[@&#8203;tomtau](https://redirect.github.com/tomtau) in\n[#&#8203;1239](https://redirect.github.com/pest-parser/pest/pull/1239)\n- Reduce per-entry overhead of the stack guard and call-limit check by\n[@&#8203;tomtau](https://redirect.github.com/tomtau) in\n[#&#8203;1241](https://redirect.github.com/pest-parser/pest/pull/1241)\n\n**Full Changelog**:\n<https://github.com/pest-parser/pest/compare/v2.9.6...v2.9.7>\n\n#### Warning: Semantic Versioning\n\nNote that the node tag feature in 2.6.0 was a technically\nsemver-breaking change even though it is a backwards-compatible /\nnon-breaking change in the meta-grammar. There may be similar\nnon-breaking changes to the meta-grammar between minor versions in the\nfuture. These non-breaking changes, however, may translate into\nsemver-breaking changes due to the additional variants propagated from\nthe generated `Rule` enum.\n\nThis new feature caused issues in some Cargo version resolution\nsituations where Cargo mixed different versions of pest dependencies.\nFor this reason, these \"grammar non-breaking but semver-breaking\"\nchanges are now available only under the \"grammar-extras\" feature flag.\nIf you would like to use node tags (or other future grammar features),\nyou can do so by enabling this flag on the pest_derive crate in your\nCargo.toml:\n\n```\n...\npest_derive = { version = \"2.9\", features = [\"grammar-extras\"] }\n```\n\npest 2.9.3 and 2.9.4 required a `stacker` dependency which relies on a C\ncompiler toolchain; this was made optional for non-native targets and\ncan be opt-in enabled with the feature flag in those targets (see\n[native stack\nguard](https://redirect.github.com/pest-parser/pest#native-stack-guard)\nnotes in README):\n\n```\n...\npest = { version = \"2.9.5\", features = [\"stack-guard\"] }\n```\n\n</details>\n\n<details>\n<summary>rust-lang/regex (regex)</summary>\n\n###\n[`v1.13.2`](https://redirect.github.com/rust-lang/regex/blob/HEAD/CHANGELOG.md#1132-2026-11-17)\n\n[Compare\nSource](https://redirect.github.com/rust-lang/regex/compare/1.13.1...1.13.2)\n\n\\===================\nBug fixes:\n\n-\n[#&#8203;1333](https://redirect.github.com/rust-lang/regex/issues/1333):\n  Fix a glob syntax error in `package.include`.\n-\n[#&#8203;1388](https://redirect.github.com/rust-lang/regex/issues/1388),\n[#&#8203;1344](https://redirect.github.com/rust-lang/regex/issues/1344):\n  Panic in `BoundedBacktracker` when haystack length exceeds capacity.\n-\n[#&#8203;1389](https://redirect.github.com/rust-lang/regex/issues/1389):\n  Revert default pool capacity change.\n-\n[#&#8203;1394](https://redirect.github.com/rust-lang/regex/issues/1394),\n[#&#8203;1392](https://redirect.github.com/rust-lang/regex/issues/1392):\n  Allow Parser to be reused in `regex-syntax`.\n-\n[#&#8203;1395](https://redirect.github.com/rust-lang/regex/issues/1395),\n[#&#8203;1393](https://redirect.github.com/rust-lang/regex/issues/1393):\n  Make Position's Ord match Eq in `regex-syntax`.\n-\n[#&#8203;1400](https://redirect.github.com/rust-lang/regex/issues/1400):\nFix incorrect match offsets for alternations whose branches start with\nthe\n  same repetition.\n-\n[#&#8203;1415](https://redirect.github.com/rust-lang/regex/issues/1415):\n  Avoid PikeVM panic with excess capture slots.\n-\n[#&#8203;1417](https://redirect.github.com/rust-lang/regex/issues/1417):\n  The `Pattern` trait now requires `unsafe`.\n-\n[#&#8203;1419](https://redirect.github.com/rust-lang/regex/issues/1419):\n  Read the high half of a serialized `ByteSet` from the right offset.\n-\n[a1e367b](https://redirect.github.com/rust-lang/regex/commit/a1e367bbb6a51aaad2d0b23a74608c09a3a50b87):\n  Fix a bug when `WhichCaptures::None` is used.\n-\n[#&#8203;1406](https://redirect.github.com/rust-lang/regex/issues/1406):\n  Fix off-by-one error.\n\nEnhancements:\n\n-\n[80b9d14](https://redirect.github.com/rust-lang/regex/commit/80b9d14e4be9f0b703a742d11c064abce05f210b):\n  Add is_match_with to `regex-automata::meta::Regex`.\n\nPerformance:\n\n-\n[#&#8203;1352](https://redirect.github.com/rust-lang/regex/issues/1352):\n  Do codepoint range canonicalization in-place.\n\nDocumentation:\n\n-\n[#&#8203;1380](https://redirect.github.com/rust-lang/regex/issues/1380):\n  Document overflow for `Span::offset`.\n\n</details>\n\n<details>\n<summary>RustCrypto/hashes (sha2)</summary>\n\n###\n[`v0.11.2`](https://redirect.github.com/RustCrypto/hashes/compare/sha2-v0.11.1...sha2-v0.11.2)\n\n[Compare\nSource](https://redirect.github.com/RustCrypto/hashes/compare/sha2-v0.11.1...sha2-v0.11.2)\n\n</details>\n\n<details>\n<summary>toml-rs/toml (toml)</summary>\n\n###\n[`v1.2.3`](https://redirect.github.com/toml-rs/toml/compare/toml-v1.2.2...toml-v1.2.3)\n\n[Compare\nSource](https://redirect.github.com/toml-rs/toml/compare/toml-v1.2.2...toml-v1.2.3)\n\n</details>\n\n<details>\n<summary>gyscos/zstd-rs (zstd)</summary>\n\n###\n[`v0.14.5`](https://redirect.github.com/gyscos/zstd-rs/releases/tag/v0.14.5):\nzstd 0.14.5\n\n[Compare\nSource](https://redirect.github.com/gyscos/zstd-rs/compare/v0.14.4...v0.14.5)\n\n### zstd 0.14.5, zstd-safe 8.4.0, zstd-sys 2.2.0\n\nThis release bundles zstd 1.6.0, which fixes\n[CVE-2026-124851](https://www.cve.org/CVERecord?id=CVE-2026-124851) and\na\nbatch of memory-safety bugs ([upstream release\nnotes](https://redirect.github.com/facebook/zstd/releases/tag/v1.6.0)).\nUpdating is recommended. It also fixes three soundness issues in\nzstd-safe\n([#&#8203;401](https://redirect.github.com/gyscos/zstd-rs/issues/401),\n[#&#8203;415](https://redirect.github.com/gyscos/zstd-rs/issues/415),\n[#&#8203;416](https://redirect.github.com/gyscos/zstd-rs/issues/416)).\n\nWith `pkg-config`, the system's zstd library is used instead of the\nbundled\none: update it to 1.6.0 to get the upstream fixes.\n\nRust 1.64 remains supported.\n\n#### zstd-sys 2.2.0+zstd.1.6.0\n\n- Bundle zstd 1.6.0\n([#&#8203;420](https://redirect.github.com/gyscos/zstd-rs/issues/420),\nthanks [@&#8203;emschwartz](https://redirect.github.com/emschwartz)). It\nalso fixes the wasm build\n  with zstd 1.6.0.\n- zstd 1.6.0 made these part of its stable API, so they no longer need\nthe\n  `experimental` feature: `ZSTD_getFrameHeader`, `ZSTD_FrameHeader`,\n  `ZSTD_FrameType_e`, `ZSTD_createDDict_byReference`,\n`ZSTD_CCtx_loadDictionary_advanced`,\n`ZSTD_DCtx_loadDictionary_advanced`,\n  `ZSTD_dictContentType_e` and `ZSTD_dictLoadMethod_e`.\n- `experimental`: zstd 1.6.0 removed `ZSTD_copyCCtx` and\n`ZSTD_copyDCtx`, and\n  added `ZSTD_isDeterministicBuild`.\n- zstd 1.6.0 disables legacy format support by default, but the `legacy`\n  feature keeps working as before (on by default).\n\n#### zstd-safe 8.4.0\n\nNew API:\n\n- `get_frame_header()` returns a frame's header (`FrameHeader`, zstd's\nown\n  struct), or how much of the frame it needs (`FrameHeaderStatus`).\n  `get_frame_header_advanced()` takes a `FrameFormat` (`experimental`).\n- `CCtx::load_dictionary_advanced()` and\n`DCtx::load_dictionary_advanced()`\ntake a `DictContentType`. `ref_dictionary()` borrows the dictionary\ninstead\n  of copying it.\n- `DDict::create_by_reference()` no longer needs `experimental`.\n- Worker threads with owned data: `CCtx::set_cdict()`,\n`CCtx::set_prefix()`,\n  `CCtx::compress_with_cdict()`, `CCtx::compress_with_prefix()`,\n  `CDict::create_by_reference_owned()` (`experimental`), and\n  `CCtx::frame_workers()`, which tells how many workers a frame gets.\n\nFixes:\n\n- Leaking a `CCtx` in the middle of a multithreaded frame that reads a\nborrowed dictionary or prefix no longer lets the workers read it after\nthe\nborrow ends\n([#&#8203;401](https://redirect.github.com/gyscos/zstd-rs/issues/401),\n[#&#8203;411](https://redirect.github.com/gyscos/zstd-rs/issues/411)).\n- The block API no longer reads memory that an earlier one-shot call\nonly\nborrowed, or state zstd never set up\n([#&#8203;415](https://redirect.github.com/gyscos/zstd-rs/issues/415),\n[#&#8203;417](https://redirect.github.com/gyscos/zstd-rs/issues/417)).\n- `NoOp` no longer writes through a stale pointer when a `WriteBuf`'s\ncapacity changes between calls\n([#&#8203;416](https://redirect.github.com/gyscos/zstd-rs/issues/416),\n[#&#8203;417](https://redirect.github.com/gyscos/zstd-rs/issues/417)).\n- Worker tracking stays in step with zstd: in `compress2()` when the\n  destination panics, with stale pledged sizes, and with clamped\n`NbWorkers`\n([#&#8203;407](https://redirect.github.com/gyscos/zstd-rs/issues/407)).\n- One-shot calls end their session before the `WriteBuf` runs, so a\npanicking destination no longer leaves the context pointing at borrowed\nbuffers\n([#&#8203;409](https://redirect.github.com/gyscos/zstd-rs/issues/409)).\n\nBehaviour changes:\n\n- With worker threads, a streaming frame that reads borrowed data (a\nprefix\nfrom `ref_prefix()`, a `CDict` made by `create_by_reference()`, a\ndictionary\n  from `ref_dictionary()`) runs on the calling thread, and `JobSize`,\n`OverlapSizeLog` and `RSyncable` have no effect on it. `compress2()` and\n  the owned variants above keep the workers.\n- `NbWorkers` is refused (`parameter_unsupported`) without the `zstdmt`\n  feature, even when the linked zstd library has threads. `zstdmt` now\n  enables `alloc`.\n- `compress_block()` / `decompress_block()` run in block sessions of\ntheir\n  own: any other `&mut self` method ends the session, and a failed block\n  call poisons the context until a reset.\n- `WriteBuf`'s contract now says its capacity and pointer must not\nchange\n  while zstd-safe uses the buffer (they may between uses, as a `Vec`'s\n  does). Every implementation in this crate already did; check your own\n  `unsafe impl WriteBuf`.\n\n#### zstd 0.14.5\n\n- `DecoderDictionary::new()` and `try_new()` no longer need\n`experimental`.\n- `EncoderDictionary` is `Clone`, and `EncoderDictionary::from_cdict()`\nwraps\nany prepared dictionary. Encoders and compressors keep their own handle,\nso\n`with_prepared_dictionary()` only needs the dictionary's bytes to\noutlive\n  them.\n- `write::Encoder::with_prefix()` takes a prefix the encoder owns, and\n`bulk::Compressor::compress_with_prefix()` borrows one for a single\ncall:\n  both keep the worker threads.\n- Out of memory: failing to allocate a compression context now returns\nan\n  `OutOfMemory` error instead of panicking. The decoders report\n  `OutOfMemory` (they said `Other`), and so does zstd's own\n`memory_allocation` error, which no longer carries a `zstd::Error`. None\nof these errors allocate\n([#&#8203;414](https://redirect.github.com/gyscos/zstd-rs/issues/414),\nthanks [@&#8203;gleocadie](https://redirect.github.com/gleocadie), and\n[#&#8203;418](https://redirect.github.com/gyscos/zstd-rs/issues/418)).\n- `write::Encoder` no longer writes a second, empty frame when flushed\nwhile\n  a finish is being retried. Behaviour change: `write()` in that state\nreturns the \"encoder is finished\" error\n([#&#8203;404](https://redirect.github.com/gyscos/zstd-rs/issues/404)).\n- `AutoFinishEncoder` and `AutoFlushDecoder` no longer abort the process\nwhen the writer or callback panics while another panic unwinds\n([#&#8203;404](https://redirect.github.com/gyscos/zstd-rs/issues/404)).\n\n#### Upgrading with the `experimental` feature\n\nzstd-safe up to 8.2 has `CCtx::try_clone()` and `DCtx::try_clone()`\nbehind\n`experimental`, and they call the functions zstd 1.6.0 removed: with\n`experimental`, those versions no longer build against zstd-sys 2.2.0.\nUpdate to zstd-safe 8.4.0 (zstd 0.14.5), or stay on the previous\nzstd-sys\nwith `cargo update -p zstd-sys --precise 2.1.3+zstd.1.5.7`.\n\nThe same applies to the 0.13 line: zstd 0.13 picks up zstd-sys 2.2.0\n(and\nzstd 1.6.0) on `cargo update`, except with `experimental`.\n\n</details>\n\n---\n\n### Configuration\n\n📅 **Schedule**: (UTC)\n\n- Branch creation\n  - \"before 8am on Friday\"\n- Automerge\n  - At any time (no schedule defined)\n\n🚦 **Automerge**: Disabled by config. Please merge this manually once you\nare satisfied.\n\n♻ **Rebasing**: Whenever PR becomes conflicted, or you tick the\nrebase/retry checkbox.\n\n👻 **Immortal**: This PR will be recreated if closed unmerged. Get\n[config\nhelp](https://redirect.github.com/renovatebot/renovate/discussions) if\nthat's undesired.\n\n---\n\n- [ ] <!-- rebase-check -->If you want to rebase/retry this PR, check\nthis box\n\n---\n\nThis PR was generated by [Mend Renovate](https://mend.io/renovate/).\nView the [repository job\nlog](https://developer.mend.io/github/open-telemetry/otel-arrow).\n\n<!--renovate-debug:eyJjcmVhdGVkSW5WZXIiOiI0NC4yNDkuMSIsInVwZGF0ZWRJblZlciI6IjQ0LjI2Mi4xIiwidGFyZ2V0QnJhbmNoIjoibWFpbiIsImxhYmVscyI6WyJkZXBlbmRlbmNpZXMiXX0=-->\n\nCo-authored-by: renovate[bot] <29139614+renovate[bot]@users.noreply.github.com>",
          "timestamp": "2026-11-27T04:26:05Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/04c87cad179a51c4d3228576aed0165265851d9f"
        },
        "date": 1795830497721,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.73,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.83,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9958,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.83,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.6 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.23,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.4 MiB, error=5.2%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.82,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 19.3,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.3 MiB, error=5.5%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.83,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.0 MiB, error=0.5%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.5,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.2 MiB, error=0.7%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "renovate[bot]",
            "username": "renovate[bot]",
            "email": "29139614+renovate[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "04c87cad179a51c4d3228576aed0165265851d9f",
          "message": "chore(deps): update rust patches and stable minors (#4842)\n\nThis PR contains the following updates:\n\n| Package | Type | Update | Change |\n|---|---|---|---|\n| [ahash](https://redirect.github.com/tkaitchuck/ahash) |\nworkspace.dependencies | patch | `0.8.12` → `0.8.14` |\n| [aws-config](https://redirect.github.com/smithy-lang/smithy-rs) |\nworkspace.dependencies | patch | `1.13.3` → `1.13.4` |\n|\n[aws-msk-iam-sasl-signer](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs)\n| workspace.dependencies | patch | `1.0.1` → `1.0.2` |\n| [blake3](https://redirect.github.com/BLAKE3-team/BLAKE3) |\nworkspace.dependencies | patch | `1.8.7` → `1.8.8` |\n| [clap](https://redirect.github.com/clap-rs/clap) |\nworkspace.dependencies | patch | `4.6.9` → `4.6.10` |\n| [crc32fast](https://redirect.github.com/srijs/rust-crc32fast) |\nworkspace.dependencies | patch | `1.5.5` → `1.5.6` |\n| [hyper](https://hyper.rs)\n([source](https://redirect.github.com/hyperium/hyper)) |\nworkspace.dependencies | minor | `1.12.0` → `1.13.0` |\n| [pest](https://pest.rs/)\n([source](https://redirect.github.com/pest-parser/pest)) |\nworkspace.dependencies | patch | `2.9.6` → `2.9.7` |\n| [pest_derive](https://pest.rs/)\n([source](https://redirect.github.com/pest-parser/pest)) |\nworkspace.dependencies | patch | `2.9.6` → `2.9.7` |\n| [regex](https://redirect.github.com/rust-lang/regex) |\nworkspace.dependencies | patch | `1.13.1` → `1.13.2` |\n| [sha2](https://redirect.github.com/RustCrypto/hashes) |\nworkspace.dependencies | patch | `0.11.1` → `0.11.2` |\n| [toml](https://redirect.github.com/toml-rs/toml) |\nworkspace.dependencies | patch | `1.2.2+spec-1.1.0` → `1.2.3` |\n| [zstd](https://redirect.github.com/gyscos/zstd-rs) |\nworkspace.dependencies | patch | `0.14.4` → `0.14.5` |\n\n---\n\n### Release Notes\n\n<details>\n<summary>tkaitchuck/ahash (ahash)</summary>\n\n###\n[`v0.8.14`](https://redirect.github.com/tkaitchuck/aHash/releases/tag/v0.8.14)\n\n[Compare\nSource](https://redirect.github.com/tkaitchuck/ahash/compare/v0.8.13...v0.8.14)\n\n#### What's Changed\n\n- Fix some typos by\n[@&#8203;BaldDemian](https://redirect.github.com/BaldDemian) in\n[tkaitchuck/aHash#275](https://redirect.github.com/tkaitchuck/aHash/pull/275)\n- docs: fix typos by [@&#8203;dciug](https://redirect.github.com/dciug)\nin\n[tkaitchuck/aHash#280](https://redirect.github.com/tkaitchuck/aHash/pull/280)\n- Avoid \\[u64; 4] -> \\[u128; 2] conversion. by\n[@&#8203;briansmith](https://redirect.github.com/briansmith) in\n[tkaitchuck/aHash#266](https://redirect.github.com/tkaitchuck/aHash/pull/266)\n- feat: Update getrandom to 0.4 by\n[@&#8203;Marwes](https://redirect.github.com/Marwes) in\n[tkaitchuck/aHash#287](https://redirect.github.com/tkaitchuck/aHash/pull/287)\n- Update hashbrown benchmark link by\n[@&#8203;TheIronBorn](https://redirect.github.com/TheIronBorn) in\n[tkaitchuck/aHash#262](https://redirect.github.com/tkaitchuck/aHash/pull/262)\n- Add serialization to RandomState struct by\n[@&#8203;alexeysofin](https://redirect.github.com/alexeysofin) in\n[tkaitchuck/aHash#284](https://redirect.github.com/tkaitchuck/aHash/pull/284)\n- Fix typo in comment about Knuth's PRNG constant by\n[@&#8203;PallHaraldsson](https://redirect.github.com/PallHaraldsson) in\n[tkaitchuck/aHash#293](https://redirect.github.com/tkaitchuck/aHash/pull/293)\n- Make serde compatible with no_std feature in Cargo.toml by\n[@&#8203;Masterchef365](https://redirect.github.com/Masterchef365) in\n[tkaitchuck/aHash#289](https://redirect.github.com/tkaitchuck/aHash/pull/289)\n- Allow but don't require getrandom 0.4 by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#294](https://redirect.github.com/tkaitchuck/aHash/pull/294)\n- Bump Rust version we test with by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#296](https://redirect.github.com/tkaitchuck/aHash/pull/296)\n- Fix the quality issues raised in\n[#&#8203;292](https://redirect.github.com/tkaitchuck/ahash/issues/292).\nby [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#295](https://redirect.github.com/tkaitchuck/aHash/pull/295)\n- Update Cargo.toml for getrandom on wasm by\n[@&#8203;Its-Just-Nans](https://redirect.github.com/Its-Just-Nans) in\n[tkaitchuck/aHash#290](https://redirect.github.com/tkaitchuck/aHash/pull/290)\n- fix: ensure consistent hashing for specialized owned and reference\ntypes by [@&#8203;agmbk](https://redirect.github.com/agmbk) in\n[tkaitchuck/aHash#286](https://redirect.github.com/tkaitchuck/aHash/pull/286)\n- Strengthen no panic checks by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#297](https://redirect.github.com/tkaitchuck/aHash/pull/297)\n- Make sure we don't depend on std without the cfg by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#298](https://redirect.github.com/tkaitchuck/aHash/pull/298)\n- Fix issues on other architectures by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#302](https://redirect.github.com/tkaitchuck/aHash/pull/302)\n- Revert reference specializations from\n[#&#8203;286](https://redirect.github.com/tkaitchuck/ahash/issues/286)\n(fixes\n[#&#8203;303](https://redirect.github.com/tkaitchuck/ahash/issues/303))\nby [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#305](https://redirect.github.com/tkaitchuck/aHash/pull/305)\n- Simplify build flags for aes vs fallback by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#304](https://redirect.github.com/tkaitchuck/aHash/pull/304)\n- Merge master\n([#&#8203;302](https://redirect.github.com/tkaitchuck/ahash/issues/302),\n[#&#8203;305](https://redirect.github.com/tkaitchuck/ahash/issues/305),\n[#&#8203;304](https://redirect.github.com/tkaitchuck/ahash/issues/304))\ninto 0.8 by [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck)\nin\n[tkaitchuck/aHash#306](https://redirect.github.com/tkaitchuck/aHash/pull/306)\n- Fix quality issues in finish, and optimize related paths by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#309](https://redirect.github.com/tkaitchuck/aHash/pull/309)\n- Test with SMHasher3 instead of rurban's SMHasher by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#308](https://redirect.github.com/tkaitchuck/aHash/pull/308)\n- Override BuildHasher::hash_one on stable as well by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#310](https://redirect.github.com/tkaitchuck/aHash/pull/310)\n- Merge master into release branch by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#311](https://redirect.github.com/tkaitchuck/aHash/pull/311)\n\n#### New Contributors\n\n- [@&#8203;BaldDemian](https://redirect.github.com/BaldDemian) made\ntheir first contribution in\n[tkaitchuck/aHash#275](https://redirect.github.com/tkaitchuck/aHash/pull/275)\n- [@&#8203;dciug](https://redirect.github.com/dciug) made their first\ncontribution in\n[tkaitchuck/aHash#280](https://redirect.github.com/tkaitchuck/aHash/pull/280)\n- [@&#8203;Marwes](https://redirect.github.com/Marwes) made their first\ncontribution in\n[tkaitchuck/aHash#287](https://redirect.github.com/tkaitchuck/aHash/pull/287)\n- [@&#8203;TheIronBorn](https://redirect.github.com/TheIronBorn) made\ntheir first contribution in\n[tkaitchuck/aHash#262](https://redirect.github.com/tkaitchuck/aHash/pull/262)\n- [@&#8203;alexeysofin](https://redirect.github.com/alexeysofin) made\ntheir first contribution in\n[tkaitchuck/aHash#284](https://redirect.github.com/tkaitchuck/aHash/pull/284)\n- [@&#8203;PallHaraldsson](https://redirect.github.com/PallHaraldsson)\nmade their first contribution in\n[tkaitchuck/aHash#293](https://redirect.github.com/tkaitchuck/aHash/pull/293)\n- [@&#8203;Masterchef365](https://redirect.github.com/Masterchef365)\nmade their first contribution in\n[tkaitchuck/aHash#289](https://redirect.github.com/tkaitchuck/aHash/pull/289)\n- [@&#8203;Its-Just-Nans](https://redirect.github.com/Its-Just-Nans)\nmade their first contribution in\n[tkaitchuck/aHash#290](https://redirect.github.com/tkaitchuck/aHash/pull/290)\n- [@&#8203;agmbk](https://redirect.github.com/agmbk) made their first\ncontribution in\n[tkaitchuck/aHash#286](https://redirect.github.com/tkaitchuck/aHash/pull/286)\n\n**Full Changelog**:\n<https://github.com/tkaitchuck/aHash/compare/v0.8.13...v0.8.14>\n\n###\n[`v0.8.13`](https://redirect.github.com/tkaitchuck/aHash/releases/tag/v0.8.13)\n\n[Compare\nSource](https://redirect.github.com/tkaitchuck/ahash/compare/v0.8.12...v0.8.13)\n\n#### What's Changed\n\nFixes a number of issues most notably\n[#&#8203;292](https://redirect.github.com/tkaitchuck/ahash/issues/292)\n\n**Full Changelog**:\n<https://github.com/tkaitchuck/aHash/compare/v0.8.12...v0.8.13>\n\n</details>\n\n<details>\n<summary>yuhao-su/aws-msk-iam-sasl-signer-rs\n(aws-msk-iam-sasl-signer)</summary>\n\n###\n[`v1.0.2`](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/blob/HEAD/CHANGELOG.md#102---2026-11-26)\n\n[Compare\nSource](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/compare/v1.0.1...v1.0.2)\n\n- Cap the token lifetime at the credentials' expiry, so clients refresh\nthe token before the credentials expire\n([#&#8203;14](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/14),\n[#&#8203;17](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/17))\n- Rewrite the examples, README and API docs\n([#&#8203;13](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/13))\n\n</details>\n\n<details>\n<summary>BLAKE3-team/BLAKE3 (blake3)</summary>\n\n###\n[`v1.8.8`](https://redirect.github.com/BLAKE3-team/BLAKE3/releases/tag/1.8.8)\n\n[Compare\nSource](https://redirect.github.com/BLAKE3-team/BLAKE3/compare/1.8.7...1.8.8)\n\nversion 1.8.8\n\nChanges since 1.8.7:\n\n-\n[#&#8203;582](https://redirect.github.com/BLAKE3-team/BLAKE3/issues/582)\nadds some alignment optimizations to make performance more\n  consistent for short inputs.\n- Soundness fix in `blake3_xof_many_avx512`, which is public but hidden\n  (for benchmarks). Callers using the documented API are unaffected.\n- `Hash::to_hex` and `Hash::from_hex` are more likely to be constant\n  time.\n\n</details>\n\n<details>\n<summary>clap-rs/clap (clap)</summary>\n\n###\n[`v4.6.10`](https://redirect.github.com/clap-rs/clap/blob/HEAD/CHANGELOG.md#4610---2026-11-24)\n\n[Compare\nSource](https://redirect.github.com/clap-rs/clap/compare/v4.6.9...v4.6.10)\n\n##### Performance\n\n- Reduce per-argument parse overhead\n\n</details>\n\n<details>\n<summary>srijs/rust-crc32fast (crc32fast)</summary>\n\n###\n[`v1.5.6`](https://redirect.github.com/srijs/rust-crc32fast/compare/v1.5.5...v1.5.6)\n\n[Compare\nSource](https://redirect.github.com/srijs/rust-crc32fast/compare/v1.5.5...v1.5.6)\n\n</details>\n\n<details>\n<summary>hyperium/hyper (hyper)</summary>\n\n###\n[`v1.13.0`](https://redirect.github.com/hyperium/hyper/blob/HEAD/CHANGELOG.md#v1130-2026-11-23)\n\n[Compare\nSource](https://redirect.github.com/hyperium/hyper/compare/v1.12.0...v1.13.0)\n\n##### Bug Fixes\n\n- **client:** fail parked h2 request with connection error on close\n([#&#8203;4275](https://redirect.github.com/hyperium/hyper/issues/4275))\n([dea9acb5](https://redirect.github.com/hyperium/hyper/commit/dea9acb5344e0e34bb9196f5493464db68edd24a),\ncloses\n[#&#8203;4269](https://redirect.github.com/hyperium/hyper/issues/4269))\n- **http1:**\n- preserve streaming bodies when coercing HTTP/2 requests\n([#&#8203;4236](https://redirect.github.com/hyperium/hyper/issues/4236))\n([21da6a59](https://redirect.github.com/hyperium/hyper/commit/21da6a59db9a90631302e7b173c106b723b9065f))\n- prevent `SendRequest` from reporting ready while a request is pending\n([#&#8203;4247](https://redirect.github.com/hyperium/hyper/issues/4247))\n([47c725c4](https://redirect.github.com/hyperium/hyper/commit/47c725c459ede66e68ad705f7da9a901abbbdc17),\ncloses\n[#&#8203;4246](https://redirect.github.com/hyperium/hyper/issues/4246))\n- avoid adding connection-close to 101 responses\n([#&#8203;4248](https://redirect.github.com/hyperium/hyper/issues/4248))\n([ac3f9501](https://redirect.github.com/hyperium/hyper/commit/ac3f9501de373388fb9914e285134cfec2283bd8),\ncloses\n[#&#8203;4244](https://redirect.github.com/hyperium/hyper/issues/4244))\n- error when final body chunk is shorter than content-length\n([#&#8203;4270](https://redirect.github.com/hyperium/hyper/issues/4270))\n([75062064](https://redirect.github.com/hyperium/hyper/commit/750620646ba0777daa45be3d82bd1704dcf470b8))\n- drop Content-Length when a response also has Transfer-Encoding\n([#&#8203;4264](https://redirect.github.com/hyperium/hyper/issues/4264))\n([378f8479](https://redirect.github.com/hyperium/hyper/commit/378f8479b8b703d098b46de1cec9ea648f12ea69),\ncloses\n[#&#8203;4263](https://redirect.github.com/hyperium/hyper/issues/4263))\n- drain in-flight requests before dispatcher shutdown\n([#&#8203;4222](https://redirect.github.com/hyperium/hyper/issues/4222))\n([97fff93e](https://redirect.github.com/hyperium/hyper/commit/97fff93e53f9e6a993f2d6a25d50883b7b8752a7),\ncloses\n[#&#8203;4202](https://redirect.github.com/hyperium/hyper/issues/4202))\n- **http2:**\n- report zero body size hint for HEAD responses\n([#&#8203;4237](https://redirect.github.com/hyperium/hyper/issues/4237))\n([4e1c0fbb](https://redirect.github.com/hyperium/hyper/commit/4e1c0fbb9db68936c952c481321d96f536568283))\n- prevent requests from hanging during concurrent connection shutdown\nrace\n([#&#8203;4242](https://redirect.github.com/hyperium/hyper/issues/4242))\n([5634b91d](https://redirect.github.com/hyperium/hyper/commit/5634b91d607ba1b781699765b22f16fd6ec1c8b7))\n- strip all headers named in every Connection header\n([#&#8203;4271](https://redirect.github.com/hyperium/hyper/issues/4271))\n([a44e32a7](https://redirect.github.com/hyperium/hyper/commit/a44e32a7f85a1f98e34307ae17985c0bc1349a03))\n- keep connection open after rejecting CONNECT\n([#&#8203;4235](https://redirect.github.com/hyperium/hyper/issues/4235))\n([88520c3e](https://redirect.github.com/hyperium/hyper/commit/88520c3eaea391f8ba49591a84f8439998b76191))\n\n##### Features\n\n- **http2:** add an executor getter for server and client\n([#&#8203;4250](https://redirect.github.com/hyperium/hyper/issues/4250))\n([b638fc0d](https://redirect.github.com/hyperium/hyper/commit/b638fc0de351987f3eaffa2bdabd393c8679a9e8))\n\n</details>\n\n<details>\n<summary>pest-parser/pest (pest)</summary>\n\n###\n[`v2.9.7`](https://redirect.github.com/pest-parser/pest/releases/tag/v2.9.7)\n\n[Compare\nSource](https://redirect.github.com/pest-parser/pest/compare/v2.9.6...v2.9.7)\n\n#### What's Changed\n\n- ci: add gh actions lock by\n[@&#8203;tomtau](https://redirect.github.com/tomtau) in\n[#&#8203;1239](https://redirect.github.com/pest-parser/pest/pull/1239)\n- Reduce per-entry overhead of the stack guard and call-limit check by\n[@&#8203;tomtau](https://redirect.github.com/tomtau) in\n[#&#8203;1241](https://redirect.github.com/pest-parser/pest/pull/1241)\n\n**Full Changelog**:\n<https://github.com/pest-parser/pest/compare/v2.9.6...v2.9.7>\n\n#### Warning: Semantic Versioning\n\nNote that the node tag feature in 2.6.0 was a technically\nsemver-breaking change even though it is a backwards-compatible /\nnon-breaking change in the meta-grammar. There may be similar\nnon-breaking changes to the meta-grammar between minor versions in the\nfuture. These non-breaking changes, however, may translate into\nsemver-breaking changes due to the additional variants propagated from\nthe generated `Rule` enum.\n\nThis new feature caused issues in some Cargo version resolution\nsituations where Cargo mixed different versions of pest dependencies.\nFor this reason, these \"grammar non-breaking but semver-breaking\"\nchanges are now available only under the \"grammar-extras\" feature flag.\nIf you would like to use node tags (or other future grammar features),\nyou can do so by enabling this flag on the pest_derive crate in your\nCargo.toml:\n\n```\n...\npest_derive = { version = \"2.9\", features = [\"grammar-extras\"] }\n```\n\npest 2.9.3 and 2.9.4 required a `stacker` dependency which relies on a C\ncompiler toolchain; this was made optional for non-native targets and\ncan be opt-in enabled with the feature flag in those targets (see\n[native stack\nguard](https://redirect.github.com/pest-parser/pest#native-stack-guard)\nnotes in README):\n\n```\n...\npest = { version = \"2.9.5\", features = [\"stack-guard\"] }\n```\n\n</details>\n\n<details>\n<summary>rust-lang/regex (regex)</summary>\n\n###\n[`v1.13.2`](https://redirect.github.com/rust-lang/regex/blob/HEAD/CHANGELOG.md#1132-2026-11-17)\n\n[Compare\nSource](https://redirect.github.com/rust-lang/regex/compare/1.13.1...1.13.2)\n\n\\===================\nBug fixes:\n\n-\n[#&#8203;1333](https://redirect.github.com/rust-lang/regex/issues/1333):\n  Fix a glob syntax error in `package.include`.\n-\n[#&#8203;1388](https://redirect.github.com/rust-lang/regex/issues/1388),\n[#&#8203;1344](https://redirect.github.com/rust-lang/regex/issues/1344):\n  Panic in `BoundedBacktracker` when haystack length exceeds capacity.\n-\n[#&#8203;1389](https://redirect.github.com/rust-lang/regex/issues/1389):\n  Revert default pool capacity change.\n-\n[#&#8203;1394](https://redirect.github.com/rust-lang/regex/issues/1394),\n[#&#8203;1392](https://redirect.github.com/rust-lang/regex/issues/1392):\n  Allow Parser to be reused in `regex-syntax`.\n-\n[#&#8203;1395](https://redirect.github.com/rust-lang/regex/issues/1395),\n[#&#8203;1393](https://redirect.github.com/rust-lang/regex/issues/1393):\n  Make Position's Ord match Eq in `regex-syntax`.\n-\n[#&#8203;1400](https://redirect.github.com/rust-lang/regex/issues/1400):\nFix incorrect match offsets for alternations whose branches start with\nthe\n  same repetition.\n-\n[#&#8203;1415](https://redirect.github.com/rust-lang/regex/issues/1415):\n  Avoid PikeVM panic with excess capture slots.\n-\n[#&#8203;1417](https://redirect.github.com/rust-lang/regex/issues/1417):\n  The `Pattern` trait now requires `unsafe`.\n-\n[#&#8203;1419](https://redirect.github.com/rust-lang/regex/issues/1419):\n  Read the high half of a serialized `ByteSet` from the right offset.\n-\n[a1e367b](https://redirect.github.com/rust-lang/regex/commit/a1e367bbb6a51aaad2d0b23a74608c09a3a50b87):\n  Fix a bug when `WhichCaptures::None` is used.\n-\n[#&#8203;1406](https://redirect.github.com/rust-lang/regex/issues/1406):\n  Fix off-by-one error.\n\nEnhancements:\n\n-\n[80b9d14](https://redirect.github.com/rust-lang/regex/commit/80b9d14e4be9f0b703a742d11c064abce05f210b):\n  Add is_match_with to `regex-automata::meta::Regex`.\n\nPerformance:\n\n-\n[#&#8203;1352](https://redirect.github.com/rust-lang/regex/issues/1352):\n  Do codepoint range canonicalization in-place.\n\nDocumentation:\n\n-\n[#&#8203;1380](https://redirect.github.com/rust-lang/regex/issues/1380):\n  Document overflow for `Span::offset`.\n\n</details>\n\n<details>\n<summary>RustCrypto/hashes (sha2)</summary>\n\n###\n[`v0.11.2`](https://redirect.github.com/RustCrypto/hashes/compare/sha2-v0.11.1...sha2-v0.11.2)\n\n[Compare\nSource](https://redirect.github.com/RustCrypto/hashes/compare/sha2-v0.11.1...sha2-v0.11.2)\n\n</details>\n\n<details>\n<summary>toml-rs/toml (toml)</summary>\n\n###\n[`v1.2.3`](https://redirect.github.com/toml-rs/toml/compare/toml-v1.2.2...toml-v1.2.3)\n\n[Compare\nSource](https://redirect.github.com/toml-rs/toml/compare/toml-v1.2.2...toml-v1.2.3)\n\n</details>\n\n<details>\n<summary>gyscos/zstd-rs (zstd)</summary>\n\n###\n[`v0.14.5`](https://redirect.github.com/gyscos/zstd-rs/releases/tag/v0.14.5):\nzstd 0.14.5\n\n[Compare\nSource](https://redirect.github.com/gyscos/zstd-rs/compare/v0.14.4...v0.14.5)\n\n### zstd 0.14.5, zstd-safe 8.4.0, zstd-sys 2.2.0\n\nThis release bundles zstd 1.6.0, which fixes\n[CVE-2026-124851](https://www.cve.org/CVERecord?id=CVE-2026-124851) and\na\nbatch of memory-safety bugs ([upstream release\nnotes](https://redirect.github.com/facebook/zstd/releases/tag/v1.6.0)).\nUpdating is recommended. It also fixes three soundness issues in\nzstd-safe\n([#&#8203;401](https://redirect.github.com/gyscos/zstd-rs/issues/401),\n[#&#8203;415](https://redirect.github.com/gyscos/zstd-rs/issues/415),\n[#&#8203;416](https://redirect.github.com/gyscos/zstd-rs/issues/416)).\n\nWith `pkg-config`, the system's zstd library is used instead of the\nbundled\none: update it to 1.6.0 to get the upstream fixes.\n\nRust 1.64 remains supported.\n\n#### zstd-sys 2.2.0+zstd.1.6.0\n\n- Bundle zstd 1.6.0\n([#&#8203;420](https://redirect.github.com/gyscos/zstd-rs/issues/420),\nthanks [@&#8203;emschwartz](https://redirect.github.com/emschwartz)). It\nalso fixes the wasm build\n  with zstd 1.6.0.\n- zstd 1.6.0 made these part of its stable API, so they no longer need\nthe\n  `experimental` feature: `ZSTD_getFrameHeader`, `ZSTD_FrameHeader`,\n  `ZSTD_FrameType_e`, `ZSTD_createDDict_byReference`,\n`ZSTD_CCtx_loadDictionary_advanced`,\n`ZSTD_DCtx_loadDictionary_advanced`,\n  `ZSTD_dictContentType_e` and `ZSTD_dictLoadMethod_e`.\n- `experimental`: zstd 1.6.0 removed `ZSTD_copyCCtx` and\n`ZSTD_copyDCtx`, and\n  added `ZSTD_isDeterministicBuild`.\n- zstd 1.6.0 disables legacy format support by default, but the `legacy`\n  feature keeps working as before (on by default).\n\n#### zstd-safe 8.4.0\n\nNew API:\n\n- `get_frame_header()` returns a frame's header (`FrameHeader`, zstd's\nown\n  struct), or how much of the frame it needs (`FrameHeaderStatus`).\n  `get_frame_header_advanced()` takes a `FrameFormat` (`experimental`).\n- `CCtx::load_dictionary_advanced()` and\n`DCtx::load_dictionary_advanced()`\ntake a `DictContentType`. `ref_dictionary()` borrows the dictionary\ninstead\n  of copying it.\n- `DDict::create_by_reference()` no longer needs `experimental`.\n- Worker threads with owned data: `CCtx::set_cdict()`,\n`CCtx::set_prefix()`,\n  `CCtx::compress_with_cdict()`, `CCtx::compress_with_prefix()`,\n  `CDict::create_by_reference_owned()` (`experimental`), and\n  `CCtx::frame_workers()`, which tells how many workers a frame gets.\n\nFixes:\n\n- Leaking a `CCtx` in the middle of a multithreaded frame that reads a\nborrowed dictionary or prefix no longer lets the workers read it after\nthe\nborrow ends\n([#&#8203;401](https://redirect.github.com/gyscos/zstd-rs/issues/401),\n[#&#8203;411](https://redirect.github.com/gyscos/zstd-rs/issues/411)).\n- The block API no longer reads memory that an earlier one-shot call\nonly\nborrowed, or state zstd never set up\n([#&#8203;415](https://redirect.github.com/gyscos/zstd-rs/issues/415),\n[#&#8203;417](https://redirect.github.com/gyscos/zstd-rs/issues/417)).\n- `NoOp` no longer writes through a stale pointer when a `WriteBuf`'s\ncapacity changes between calls\n([#&#8203;416](https://redirect.github.com/gyscos/zstd-rs/issues/416),\n[#&#8203;417](https://redirect.github.com/gyscos/zstd-rs/issues/417)).\n- Worker tracking stays in step with zstd: in `compress2()` when the\n  destination panics, with stale pledged sizes, and with clamped\n`NbWorkers`\n([#&#8203;407](https://redirect.github.com/gyscos/zstd-rs/issues/407)).\n- One-shot calls end their session before the `WriteBuf` runs, so a\npanicking destination no longer leaves the context pointing at borrowed\nbuffers\n([#&#8203;409](https://redirect.github.com/gyscos/zstd-rs/issues/409)).\n\nBehaviour changes:\n\n- With worker threads, a streaming frame that reads borrowed data (a\nprefix\nfrom `ref_prefix()`, a `CDict` made by `create_by_reference()`, a\ndictionary\n  from `ref_dictionary()`) runs on the calling thread, and `JobSize`,\n`OverlapSizeLog` and `RSyncable` have no effect on it. `compress2()` and\n  the owned variants above keep the workers.\n- `NbWorkers` is refused (`parameter_unsupported`) without the `zstdmt`\n  feature, even when the linked zstd library has threads. `zstdmt` now\n  enables `alloc`.\n- `compress_block()` / `decompress_block()` run in block sessions of\ntheir\n  own: any other `&mut self` method ends the session, and a failed block\n  call poisons the context until a reset.\n- `WriteBuf`'s contract now says its capacity and pointer must not\nchange\n  while zstd-safe uses the buffer (they may between uses, as a `Vec`'s\n  does). Every implementation in this crate already did; check your own\n  `unsafe impl WriteBuf`.\n\n#### zstd 0.14.5\n\n- `DecoderDictionary::new()` and `try_new()` no longer need\n`experimental`.\n- `EncoderDictionary` is `Clone`, and `EncoderDictionary::from_cdict()`\nwraps\nany prepared dictionary. Encoders and compressors keep their own handle,\nso\n`with_prepared_dictionary()` only needs the dictionary's bytes to\noutlive\n  them.\n- `write::Encoder::with_prefix()` takes a prefix the encoder owns, and\n`bulk::Compressor::compress_with_prefix()` borrows one for a single\ncall:\n  both keep the worker threads.\n- Out of memory: failing to allocate a compression context now returns\nan\n  `OutOfMemory` error instead of panicking. The decoders report\n  `OutOfMemory` (they said `Other`), and so does zstd's own\n`memory_allocation` error, which no longer carries a `zstd::Error`. None\nof these errors allocate\n([#&#8203;414](https://redirect.github.com/gyscos/zstd-rs/issues/414),\nthanks [@&#8203;gleocadie](https://redirect.github.com/gleocadie), and\n[#&#8203;418](https://redirect.github.com/gyscos/zstd-rs/issues/418)).\n- `write::Encoder` no longer writes a second, empty frame when flushed\nwhile\n  a finish is being retried. Behaviour change: `write()` in that state\nreturns the \"encoder is finished\" error\n([#&#8203;404](https://redirect.github.com/gyscos/zstd-rs/issues/404)).\n- `AutoFinishEncoder` and `AutoFlushDecoder` no longer abort the process\nwhen the writer or callback panics while another panic unwinds\n([#&#8203;404](https://redirect.github.com/gyscos/zstd-rs/issues/404)).\n\n#### Upgrading with the `experimental` feature\n\nzstd-safe up to 8.2 has `CCtx::try_clone()` and `DCtx::try_clone()`\nbehind\n`experimental`, and they call the functions zstd 1.6.0 removed: with\n`experimental`, those versions no longer build against zstd-sys 2.2.0.\nUpdate to zstd-safe 8.4.0 (zstd 0.14.5), or stay on the previous\nzstd-sys\nwith `cargo update -p zstd-sys --precise 2.1.3+zstd.1.5.7`.\n\nThe same applies to the 0.13 line: zstd 0.13 picks up zstd-sys 2.2.0\n(and\nzstd 1.6.0) on `cargo update`, except with `experimental`.\n\n</details>\n\n---\n\n### Configuration\n\n📅 **Schedule**: (UTC)\n\n- Branch creation\n  - \"before 8am on Friday\"\n- Automerge\n  - At any time (no schedule defined)\n\n🚦 **Automerge**: Disabled by config. Please merge this manually once you\nare satisfied.\n\n♻ **Rebasing**: Whenever PR becomes conflicted, or you tick the\nrebase/retry checkbox.\n\n👻 **Immortal**: This PR will be recreated if closed unmerged. Get\n[config\nhelp](https://redirect.github.com/renovatebot/renovate/discussions) if\nthat's undesired.\n\n---\n\n- [ ] <!-- rebase-check -->If you want to rebase/retry this PR, check\nthis box\n\n---\n\nThis PR was generated by [Mend Renovate](https://mend.io/renovate/).\nView the [repository job\nlog](https://developer.mend.io/github/open-telemetry/otel-arrow).\n\n<!--renovate-debug:eyJjcmVhdGVkSW5WZXIiOiI0NC4yNDkuMSIsInVwZGF0ZWRJblZlciI6IjQ0LjI2Mi4xIiwidGFyZ2V0QnJhbmNoIjoibWFpbiIsImxhYmVscyI6WyJkZXBlbmRlbmNpZXMiXX0=-->\n\nCo-authored-by: renovate[bot] <29139614+renovate[bot]@users.noreply.github.com>",
          "timestamp": "2026-11-27T04:26:05Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/04c87cad179a51c4d3228576aed0165265851d9f"
        },
        "date": 1795888206176,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.92,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.84,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9982,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.3,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.8 MiB, error=3.2%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.23,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.6 MiB, error=2.4%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.59,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.3 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.01,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.7 MiB, error=1.7%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.87,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.4 MiB, error=1.7%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.52,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.9 MiB, error=0.8%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "renovate[bot]",
            "username": "renovate[bot]",
            "email": "29139614+renovate[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "04c87cad179a51c4d3228576aed0165265851d9f",
          "message": "chore(deps): update rust patches and stable minors (#4842)\n\nThis PR contains the following updates:\n\n| Package | Type | Update | Change |\n|---|---|---|---|\n| [ahash](https://redirect.github.com/tkaitchuck/ahash) |\nworkspace.dependencies | patch | `0.8.12` → `0.8.14` |\n| [aws-config](https://redirect.github.com/smithy-lang/smithy-rs) |\nworkspace.dependencies | patch | `1.13.3` → `1.13.4` |\n|\n[aws-msk-iam-sasl-signer](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs)\n| workspace.dependencies | patch | `1.0.1` → `1.0.2` |\n| [blake3](https://redirect.github.com/BLAKE3-team/BLAKE3) |\nworkspace.dependencies | patch | `1.8.7` → `1.8.8` |\n| [clap](https://redirect.github.com/clap-rs/clap) |\nworkspace.dependencies | patch | `4.6.9` → `4.6.10` |\n| [crc32fast](https://redirect.github.com/srijs/rust-crc32fast) |\nworkspace.dependencies | patch | `1.5.5` → `1.5.6` |\n| [hyper](https://hyper.rs)\n([source](https://redirect.github.com/hyperium/hyper)) |\nworkspace.dependencies | minor | `1.12.0` → `1.13.0` |\n| [pest](https://pest.rs/)\n([source](https://redirect.github.com/pest-parser/pest)) |\nworkspace.dependencies | patch | `2.9.6` → `2.9.7` |\n| [pest_derive](https://pest.rs/)\n([source](https://redirect.github.com/pest-parser/pest)) |\nworkspace.dependencies | patch | `2.9.6` → `2.9.7` |\n| [regex](https://redirect.github.com/rust-lang/regex) |\nworkspace.dependencies | patch | `1.13.1` → `1.13.2` |\n| [sha2](https://redirect.github.com/RustCrypto/hashes) |\nworkspace.dependencies | patch | `0.11.1` → `0.11.2` |\n| [toml](https://redirect.github.com/toml-rs/toml) |\nworkspace.dependencies | patch | `1.2.2+spec-1.1.0` → `1.2.3` |\n| [zstd](https://redirect.github.com/gyscos/zstd-rs) |\nworkspace.dependencies | patch | `0.14.4` → `0.14.5` |\n\n---\n\n### Release Notes\n\n<details>\n<summary>tkaitchuck/ahash (ahash)</summary>\n\n###\n[`v0.8.14`](https://redirect.github.com/tkaitchuck/aHash/releases/tag/v0.8.14)\n\n[Compare\nSource](https://redirect.github.com/tkaitchuck/ahash/compare/v0.8.13...v0.8.14)\n\n#### What's Changed\n\n- Fix some typos by\n[@&#8203;BaldDemian](https://redirect.github.com/BaldDemian) in\n[tkaitchuck/aHash#275](https://redirect.github.com/tkaitchuck/aHash/pull/275)\n- docs: fix typos by [@&#8203;dciug](https://redirect.github.com/dciug)\nin\n[tkaitchuck/aHash#280](https://redirect.github.com/tkaitchuck/aHash/pull/280)\n- Avoid \\[u64; 4] -> \\[u128; 2] conversion. by\n[@&#8203;briansmith](https://redirect.github.com/briansmith) in\n[tkaitchuck/aHash#266](https://redirect.github.com/tkaitchuck/aHash/pull/266)\n- feat: Update getrandom to 0.4 by\n[@&#8203;Marwes](https://redirect.github.com/Marwes) in\n[tkaitchuck/aHash#287](https://redirect.github.com/tkaitchuck/aHash/pull/287)\n- Update hashbrown benchmark link by\n[@&#8203;TheIronBorn](https://redirect.github.com/TheIronBorn) in\n[tkaitchuck/aHash#262](https://redirect.github.com/tkaitchuck/aHash/pull/262)\n- Add serialization to RandomState struct by\n[@&#8203;alexeysofin](https://redirect.github.com/alexeysofin) in\n[tkaitchuck/aHash#284](https://redirect.github.com/tkaitchuck/aHash/pull/284)\n- Fix typo in comment about Knuth's PRNG constant by\n[@&#8203;PallHaraldsson](https://redirect.github.com/PallHaraldsson) in\n[tkaitchuck/aHash#293](https://redirect.github.com/tkaitchuck/aHash/pull/293)\n- Make serde compatible with no_std feature in Cargo.toml by\n[@&#8203;Masterchef365](https://redirect.github.com/Masterchef365) in\n[tkaitchuck/aHash#289](https://redirect.github.com/tkaitchuck/aHash/pull/289)\n- Allow but don't require getrandom 0.4 by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#294](https://redirect.github.com/tkaitchuck/aHash/pull/294)\n- Bump Rust version we test with by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#296](https://redirect.github.com/tkaitchuck/aHash/pull/296)\n- Fix the quality issues raised in\n[#&#8203;292](https://redirect.github.com/tkaitchuck/ahash/issues/292).\nby [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#295](https://redirect.github.com/tkaitchuck/aHash/pull/295)\n- Update Cargo.toml for getrandom on wasm by\n[@&#8203;Its-Just-Nans](https://redirect.github.com/Its-Just-Nans) in\n[tkaitchuck/aHash#290](https://redirect.github.com/tkaitchuck/aHash/pull/290)\n- fix: ensure consistent hashing for specialized owned and reference\ntypes by [@&#8203;agmbk](https://redirect.github.com/agmbk) in\n[tkaitchuck/aHash#286](https://redirect.github.com/tkaitchuck/aHash/pull/286)\n- Strengthen no panic checks by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#297](https://redirect.github.com/tkaitchuck/aHash/pull/297)\n- Make sure we don't depend on std without the cfg by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#298](https://redirect.github.com/tkaitchuck/aHash/pull/298)\n- Fix issues on other architectures by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#302](https://redirect.github.com/tkaitchuck/aHash/pull/302)\n- Revert reference specializations from\n[#&#8203;286](https://redirect.github.com/tkaitchuck/ahash/issues/286)\n(fixes\n[#&#8203;303](https://redirect.github.com/tkaitchuck/ahash/issues/303))\nby [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#305](https://redirect.github.com/tkaitchuck/aHash/pull/305)\n- Simplify build flags for aes vs fallback by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#304](https://redirect.github.com/tkaitchuck/aHash/pull/304)\n- Merge master\n([#&#8203;302](https://redirect.github.com/tkaitchuck/ahash/issues/302),\n[#&#8203;305](https://redirect.github.com/tkaitchuck/ahash/issues/305),\n[#&#8203;304](https://redirect.github.com/tkaitchuck/ahash/issues/304))\ninto 0.8 by [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck)\nin\n[tkaitchuck/aHash#306](https://redirect.github.com/tkaitchuck/aHash/pull/306)\n- Fix quality issues in finish, and optimize related paths by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#309](https://redirect.github.com/tkaitchuck/aHash/pull/309)\n- Test with SMHasher3 instead of rurban's SMHasher by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#308](https://redirect.github.com/tkaitchuck/aHash/pull/308)\n- Override BuildHasher::hash_one on stable as well by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#310](https://redirect.github.com/tkaitchuck/aHash/pull/310)\n- Merge master into release branch by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#311](https://redirect.github.com/tkaitchuck/aHash/pull/311)\n\n#### New Contributors\n\n- [@&#8203;BaldDemian](https://redirect.github.com/BaldDemian) made\ntheir first contribution in\n[tkaitchuck/aHash#275](https://redirect.github.com/tkaitchuck/aHash/pull/275)\n- [@&#8203;dciug](https://redirect.github.com/dciug) made their first\ncontribution in\n[tkaitchuck/aHash#280](https://redirect.github.com/tkaitchuck/aHash/pull/280)\n- [@&#8203;Marwes](https://redirect.github.com/Marwes) made their first\ncontribution in\n[tkaitchuck/aHash#287](https://redirect.github.com/tkaitchuck/aHash/pull/287)\n- [@&#8203;TheIronBorn](https://redirect.github.com/TheIronBorn) made\ntheir first contribution in\n[tkaitchuck/aHash#262](https://redirect.github.com/tkaitchuck/aHash/pull/262)\n- [@&#8203;alexeysofin](https://redirect.github.com/alexeysofin) made\ntheir first contribution in\n[tkaitchuck/aHash#284](https://redirect.github.com/tkaitchuck/aHash/pull/284)\n- [@&#8203;PallHaraldsson](https://redirect.github.com/PallHaraldsson)\nmade their first contribution in\n[tkaitchuck/aHash#293](https://redirect.github.com/tkaitchuck/aHash/pull/293)\n- [@&#8203;Masterchef365](https://redirect.github.com/Masterchef365)\nmade their first contribution in\n[tkaitchuck/aHash#289](https://redirect.github.com/tkaitchuck/aHash/pull/289)\n- [@&#8203;Its-Just-Nans](https://redirect.github.com/Its-Just-Nans)\nmade their first contribution in\n[tkaitchuck/aHash#290](https://redirect.github.com/tkaitchuck/aHash/pull/290)\n- [@&#8203;agmbk](https://redirect.github.com/agmbk) made their first\ncontribution in\n[tkaitchuck/aHash#286](https://redirect.github.com/tkaitchuck/aHash/pull/286)\n\n**Full Changelog**:\n<https://github.com/tkaitchuck/aHash/compare/v0.8.13...v0.8.14>\n\n###\n[`v0.8.13`](https://redirect.github.com/tkaitchuck/aHash/releases/tag/v0.8.13)\n\n[Compare\nSource](https://redirect.github.com/tkaitchuck/ahash/compare/v0.8.12...v0.8.13)\n\n#### What's Changed\n\nFixes a number of issues most notably\n[#&#8203;292](https://redirect.github.com/tkaitchuck/ahash/issues/292)\n\n**Full Changelog**:\n<https://github.com/tkaitchuck/aHash/compare/v0.8.12...v0.8.13>\n\n</details>\n\n<details>\n<summary>yuhao-su/aws-msk-iam-sasl-signer-rs\n(aws-msk-iam-sasl-signer)</summary>\n\n###\n[`v1.0.2`](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/blob/HEAD/CHANGELOG.md#102---2026-11-26)\n\n[Compare\nSource](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/compare/v1.0.1...v1.0.2)\n\n- Cap the token lifetime at the credentials' expiry, so clients refresh\nthe token before the credentials expire\n([#&#8203;14](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/14),\n[#&#8203;17](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/17))\n- Rewrite the examples, README and API docs\n([#&#8203;13](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/13))\n\n</details>\n\n<details>\n<summary>BLAKE3-team/BLAKE3 (blake3)</summary>\n\n###\n[`v1.8.8`](https://redirect.github.com/BLAKE3-team/BLAKE3/releases/tag/1.8.8)\n\n[Compare\nSource](https://redirect.github.com/BLAKE3-team/BLAKE3/compare/1.8.7...1.8.8)\n\nversion 1.8.8\n\nChanges since 1.8.7:\n\n-\n[#&#8203;582](https://redirect.github.com/BLAKE3-team/BLAKE3/issues/582)\nadds some alignment optimizations to make performance more\n  consistent for short inputs.\n- Soundness fix in `blake3_xof_many_avx512`, which is public but hidden\n  (for benchmarks). Callers using the documented API are unaffected.\n- `Hash::to_hex` and `Hash::from_hex` are more likely to be constant\n  time.\n\n</details>\n\n<details>\n<summary>clap-rs/clap (clap)</summary>\n\n###\n[`v4.6.10`](https://redirect.github.com/clap-rs/clap/blob/HEAD/CHANGELOG.md#4610---2026-11-24)\n\n[Compare\nSource](https://redirect.github.com/clap-rs/clap/compare/v4.6.9...v4.6.10)\n\n##### Performance\n\n- Reduce per-argument parse overhead\n\n</details>\n\n<details>\n<summary>srijs/rust-crc32fast (crc32fast)</summary>\n\n###\n[`v1.5.6`](https://redirect.github.com/srijs/rust-crc32fast/compare/v1.5.5...v1.5.6)\n\n[Compare\nSource](https://redirect.github.com/srijs/rust-crc32fast/compare/v1.5.5...v1.5.6)\n\n</details>\n\n<details>\n<summary>hyperium/hyper (hyper)</summary>\n\n###\n[`v1.13.0`](https://redirect.github.com/hyperium/hyper/blob/HEAD/CHANGELOG.md#v1130-2026-11-23)\n\n[Compare\nSource](https://redirect.github.com/hyperium/hyper/compare/v1.12.0...v1.13.0)\n\n##### Bug Fixes\n\n- **client:** fail parked h2 request with connection error on close\n([#&#8203;4275](https://redirect.github.com/hyperium/hyper/issues/4275))\n([dea9acb5](https://redirect.github.com/hyperium/hyper/commit/dea9acb5344e0e34bb9196f5493464db68edd24a),\ncloses\n[#&#8203;4269](https://redirect.github.com/hyperium/hyper/issues/4269))\n- **http1:**\n- preserve streaming bodies when coercing HTTP/2 requests\n([#&#8203;4236](https://redirect.github.com/hyperium/hyper/issues/4236))\n([21da6a59](https://redirect.github.com/hyperium/hyper/commit/21da6a59db9a90631302e7b173c106b723b9065f))\n- prevent `SendRequest` from reporting ready while a request is pending\n([#&#8203;4247](https://redirect.github.com/hyperium/hyper/issues/4247))\n([47c725c4](https://redirect.github.com/hyperium/hyper/commit/47c725c459ede66e68ad705f7da9a901abbbdc17),\ncloses\n[#&#8203;4246](https://redirect.github.com/hyperium/hyper/issues/4246))\n- avoid adding connection-close to 101 responses\n([#&#8203;4248](https://redirect.github.com/hyperium/hyper/issues/4248))\n([ac3f9501](https://redirect.github.com/hyperium/hyper/commit/ac3f9501de373388fb9914e285134cfec2283bd8),\ncloses\n[#&#8203;4244](https://redirect.github.com/hyperium/hyper/issues/4244))\n- error when final body chunk is shorter than content-length\n([#&#8203;4270](https://redirect.github.com/hyperium/hyper/issues/4270))\n([75062064](https://redirect.github.com/hyperium/hyper/commit/750620646ba0777daa45be3d82bd1704dcf470b8))\n- drop Content-Length when a response also has Transfer-Encoding\n([#&#8203;4264](https://redirect.github.com/hyperium/hyper/issues/4264))\n([378f8479](https://redirect.github.com/hyperium/hyper/commit/378f8479b8b703d098b46de1cec9ea648f12ea69),\ncloses\n[#&#8203;4263](https://redirect.github.com/hyperium/hyper/issues/4263))\n- drain in-flight requests before dispatcher shutdown\n([#&#8203;4222](https://redirect.github.com/hyperium/hyper/issues/4222))\n([97fff93e](https://redirect.github.com/hyperium/hyper/commit/97fff93e53f9e6a993f2d6a25d50883b7b8752a7),\ncloses\n[#&#8203;4202](https://redirect.github.com/hyperium/hyper/issues/4202))\n- **http2:**\n- report zero body size hint for HEAD responses\n([#&#8203;4237](https://redirect.github.com/hyperium/hyper/issues/4237))\n([4e1c0fbb](https://redirect.github.com/hyperium/hyper/commit/4e1c0fbb9db68936c952c481321d96f536568283))\n- prevent requests from hanging during concurrent connection shutdown\nrace\n([#&#8203;4242](https://redirect.github.com/hyperium/hyper/issues/4242))\n([5634b91d](https://redirect.github.com/hyperium/hyper/commit/5634b91d607ba1b781699765b22f16fd6ec1c8b7))\n- strip all headers named in every Connection header\n([#&#8203;4271](https://redirect.github.com/hyperium/hyper/issues/4271))\n([a44e32a7](https://redirect.github.com/hyperium/hyper/commit/a44e32a7f85a1f98e34307ae17985c0bc1349a03))\n- keep connection open after rejecting CONNECT\n([#&#8203;4235](https://redirect.github.com/hyperium/hyper/issues/4235))\n([88520c3e](https://redirect.github.com/hyperium/hyper/commit/88520c3eaea391f8ba49591a84f8439998b76191))\n\n##### Features\n\n- **http2:** add an executor getter for server and client\n([#&#8203;4250](https://redirect.github.com/hyperium/hyper/issues/4250))\n([b638fc0d](https://redirect.github.com/hyperium/hyper/commit/b638fc0de351987f3eaffa2bdabd393c8679a9e8))\n\n</details>\n\n<details>\n<summary>pest-parser/pest (pest)</summary>\n\n###\n[`v2.9.7`](https://redirect.github.com/pest-parser/pest/releases/tag/v2.9.7)\n\n[Compare\nSource](https://redirect.github.com/pest-parser/pest/compare/v2.9.6...v2.9.7)\n\n#### What's Changed\n\n- ci: add gh actions lock by\n[@&#8203;tomtau](https://redirect.github.com/tomtau) in\n[#&#8203;1239](https://redirect.github.com/pest-parser/pest/pull/1239)\n- Reduce per-entry overhead of the stack guard and call-limit check by\n[@&#8203;tomtau](https://redirect.github.com/tomtau) in\n[#&#8203;1241](https://redirect.github.com/pest-parser/pest/pull/1241)\n\n**Full Changelog**:\n<https://github.com/pest-parser/pest/compare/v2.9.6...v2.9.7>\n\n#### Warning: Semantic Versioning\n\nNote that the node tag feature in 2.6.0 was a technically\nsemver-breaking change even though it is a backwards-compatible /\nnon-breaking change in the meta-grammar. There may be similar\nnon-breaking changes to the meta-grammar between minor versions in the\nfuture. These non-breaking changes, however, may translate into\nsemver-breaking changes due to the additional variants propagated from\nthe generated `Rule` enum.\n\nThis new feature caused issues in some Cargo version resolution\nsituations where Cargo mixed different versions of pest dependencies.\nFor this reason, these \"grammar non-breaking but semver-breaking\"\nchanges are now available only under the \"grammar-extras\" feature flag.\nIf you would like to use node tags (or other future grammar features),\nyou can do so by enabling this flag on the pest_derive crate in your\nCargo.toml:\n\n```\n...\npest_derive = { version = \"2.9\", features = [\"grammar-extras\"] }\n```\n\npest 2.9.3 and 2.9.4 required a `stacker` dependency which relies on a C\ncompiler toolchain; this was made optional for non-native targets and\ncan be opt-in enabled with the feature flag in those targets (see\n[native stack\nguard](https://redirect.github.com/pest-parser/pest#native-stack-guard)\nnotes in README):\n\n```\n...\npest = { version = \"2.9.5\", features = [\"stack-guard\"] }\n```\n\n</details>\n\n<details>\n<summary>rust-lang/regex (regex)</summary>\n\n###\n[`v1.13.2`](https://redirect.github.com/rust-lang/regex/blob/HEAD/CHANGELOG.md#1132-2026-11-17)\n\n[Compare\nSource](https://redirect.github.com/rust-lang/regex/compare/1.13.1...1.13.2)\n\n\\===================\nBug fixes:\n\n-\n[#&#8203;1333](https://redirect.github.com/rust-lang/regex/issues/1333):\n  Fix a glob syntax error in `package.include`.\n-\n[#&#8203;1388](https://redirect.github.com/rust-lang/regex/issues/1388),\n[#&#8203;1344](https://redirect.github.com/rust-lang/regex/issues/1344):\n  Panic in `BoundedBacktracker` when haystack length exceeds capacity.\n-\n[#&#8203;1389](https://redirect.github.com/rust-lang/regex/issues/1389):\n  Revert default pool capacity change.\n-\n[#&#8203;1394](https://redirect.github.com/rust-lang/regex/issues/1394),\n[#&#8203;1392](https://redirect.github.com/rust-lang/regex/issues/1392):\n  Allow Parser to be reused in `regex-syntax`.\n-\n[#&#8203;1395](https://redirect.github.com/rust-lang/regex/issues/1395),\n[#&#8203;1393](https://redirect.github.com/rust-lang/regex/issues/1393):\n  Make Position's Ord match Eq in `regex-syntax`.\n-\n[#&#8203;1400](https://redirect.github.com/rust-lang/regex/issues/1400):\nFix incorrect match offsets for alternations whose branches start with\nthe\n  same repetition.\n-\n[#&#8203;1415](https://redirect.github.com/rust-lang/regex/issues/1415):\n  Avoid PikeVM panic with excess capture slots.\n-\n[#&#8203;1417](https://redirect.github.com/rust-lang/regex/issues/1417):\n  The `Pattern` trait now requires `unsafe`.\n-\n[#&#8203;1419](https://redirect.github.com/rust-lang/regex/issues/1419):\n  Read the high half of a serialized `ByteSet` from the right offset.\n-\n[a1e367b](https://redirect.github.com/rust-lang/regex/commit/a1e367bbb6a51aaad2d0b23a74608c09a3a50b87):\n  Fix a bug when `WhichCaptures::None` is used.\n-\n[#&#8203;1406](https://redirect.github.com/rust-lang/regex/issues/1406):\n  Fix off-by-one error.\n\nEnhancements:\n\n-\n[80b9d14](https://redirect.github.com/rust-lang/regex/commit/80b9d14e4be9f0b703a742d11c064abce05f210b):\n  Add is_match_with to `regex-automata::meta::Regex`.\n\nPerformance:\n\n-\n[#&#8203;1352](https://redirect.github.com/rust-lang/regex/issues/1352):\n  Do codepoint range canonicalization in-place.\n\nDocumentation:\n\n-\n[#&#8203;1380](https://redirect.github.com/rust-lang/regex/issues/1380):\n  Document overflow for `Span::offset`.\n\n</details>\n\n<details>\n<summary>RustCrypto/hashes (sha2)</summary>\n\n###\n[`v0.11.2`](https://redirect.github.com/RustCrypto/hashes/compare/sha2-v0.11.1...sha2-v0.11.2)\n\n[Compare\nSource](https://redirect.github.com/RustCrypto/hashes/compare/sha2-v0.11.1...sha2-v0.11.2)\n\n</details>\n\n<details>\n<summary>toml-rs/toml (toml)</summary>\n\n###\n[`v1.2.3`](https://redirect.github.com/toml-rs/toml/compare/toml-v1.2.2...toml-v1.2.3)\n\n[Compare\nSource](https://redirect.github.com/toml-rs/toml/compare/toml-v1.2.2...toml-v1.2.3)\n\n</details>\n\n<details>\n<summary>gyscos/zstd-rs (zstd)</summary>\n\n###\n[`v0.14.5`](https://redirect.github.com/gyscos/zstd-rs/releases/tag/v0.14.5):\nzstd 0.14.5\n\n[Compare\nSource](https://redirect.github.com/gyscos/zstd-rs/compare/v0.14.4...v0.14.5)\n\n### zstd 0.14.5, zstd-safe 8.4.0, zstd-sys 2.2.0\n\nThis release bundles zstd 1.6.0, which fixes\n[CVE-2026-124851](https://www.cve.org/CVERecord?id=CVE-2026-124851) and\na\nbatch of memory-safety bugs ([upstream release\nnotes](https://redirect.github.com/facebook/zstd/releases/tag/v1.6.0)).\nUpdating is recommended. It also fixes three soundness issues in\nzstd-safe\n([#&#8203;401](https://redirect.github.com/gyscos/zstd-rs/issues/401),\n[#&#8203;415](https://redirect.github.com/gyscos/zstd-rs/issues/415),\n[#&#8203;416](https://redirect.github.com/gyscos/zstd-rs/issues/416)).\n\nWith `pkg-config`, the system's zstd library is used instead of the\nbundled\none: update it to 1.6.0 to get the upstream fixes.\n\nRust 1.64 remains supported.\n\n#### zstd-sys 2.2.0+zstd.1.6.0\n\n- Bundle zstd 1.6.0\n([#&#8203;420](https://redirect.github.com/gyscos/zstd-rs/issues/420),\nthanks [@&#8203;emschwartz](https://redirect.github.com/emschwartz)). It\nalso fixes the wasm build\n  with zstd 1.6.0.\n- zstd 1.6.0 made these part of its stable API, so they no longer need\nthe\n  `experimental` feature: `ZSTD_getFrameHeader`, `ZSTD_FrameHeader`,\n  `ZSTD_FrameType_e`, `ZSTD_createDDict_byReference`,\n`ZSTD_CCtx_loadDictionary_advanced`,\n`ZSTD_DCtx_loadDictionary_advanced`,\n  `ZSTD_dictContentType_e` and `ZSTD_dictLoadMethod_e`.\n- `experimental`: zstd 1.6.0 removed `ZSTD_copyCCtx` and\n`ZSTD_copyDCtx`, and\n  added `ZSTD_isDeterministicBuild`.\n- zstd 1.6.0 disables legacy format support by default, but the `legacy`\n  feature keeps working as before (on by default).\n\n#### zstd-safe 8.4.0\n\nNew API:\n\n- `get_frame_header()` returns a frame's header (`FrameHeader`, zstd's\nown\n  struct), or how much of the frame it needs (`FrameHeaderStatus`).\n  `get_frame_header_advanced()` takes a `FrameFormat` (`experimental`).\n- `CCtx::load_dictionary_advanced()` and\n`DCtx::load_dictionary_advanced()`\ntake a `DictContentType`. `ref_dictionary()` borrows the dictionary\ninstead\n  of copying it.\n- `DDict::create_by_reference()` no longer needs `experimental`.\n- Worker threads with owned data: `CCtx::set_cdict()`,\n`CCtx::set_prefix()`,\n  `CCtx::compress_with_cdict()`, `CCtx::compress_with_prefix()`,\n  `CDict::create_by_reference_owned()` (`experimental`), and\n  `CCtx::frame_workers()`, which tells how many workers a frame gets.\n\nFixes:\n\n- Leaking a `CCtx` in the middle of a multithreaded frame that reads a\nborrowed dictionary or prefix no longer lets the workers read it after\nthe\nborrow ends\n([#&#8203;401](https://redirect.github.com/gyscos/zstd-rs/issues/401),\n[#&#8203;411](https://redirect.github.com/gyscos/zstd-rs/issues/411)).\n- The block API no longer reads memory that an earlier one-shot call\nonly\nborrowed, or state zstd never set up\n([#&#8203;415](https://redirect.github.com/gyscos/zstd-rs/issues/415),\n[#&#8203;417](https://redirect.github.com/gyscos/zstd-rs/issues/417)).\n- `NoOp` no longer writes through a stale pointer when a `WriteBuf`'s\ncapacity changes between calls\n([#&#8203;416](https://redirect.github.com/gyscos/zstd-rs/issues/416),\n[#&#8203;417](https://redirect.github.com/gyscos/zstd-rs/issues/417)).\n- Worker tracking stays in step with zstd: in `compress2()` when the\n  destination panics, with stale pledged sizes, and with clamped\n`NbWorkers`\n([#&#8203;407](https://redirect.github.com/gyscos/zstd-rs/issues/407)).\n- One-shot calls end their session before the `WriteBuf` runs, so a\npanicking destination no longer leaves the context pointing at borrowed\nbuffers\n([#&#8203;409](https://redirect.github.com/gyscos/zstd-rs/issues/409)).\n\nBehaviour changes:\n\n- With worker threads, a streaming frame that reads borrowed data (a\nprefix\nfrom `ref_prefix()`, a `CDict` made by `create_by_reference()`, a\ndictionary\n  from `ref_dictionary()`) runs on the calling thread, and `JobSize`,\n`OverlapSizeLog` and `RSyncable` have no effect on it. `compress2()` and\n  the owned variants above keep the workers.\n- `NbWorkers` is refused (`parameter_unsupported`) without the `zstdmt`\n  feature, even when the linked zstd library has threads. `zstdmt` now\n  enables `alloc`.\n- `compress_block()` / `decompress_block()` run in block sessions of\ntheir\n  own: any other `&mut self` method ends the session, and a failed block\n  call poisons the context until a reset.\n- `WriteBuf`'s contract now says its capacity and pointer must not\nchange\n  while zstd-safe uses the buffer (they may between uses, as a `Vec`'s\n  does). Every implementation in this crate already did; check your own\n  `unsafe impl WriteBuf`.\n\n#### zstd 0.14.5\n\n- `DecoderDictionary::new()` and `try_new()` no longer need\n`experimental`.\n- `EncoderDictionary` is `Clone`, and `EncoderDictionary::from_cdict()`\nwraps\nany prepared dictionary. Encoders and compressors keep their own handle,\nso\n`with_prepared_dictionary()` only needs the dictionary's bytes to\noutlive\n  them.\n- `write::Encoder::with_prefix()` takes a prefix the encoder owns, and\n`bulk::Compressor::compress_with_prefix()` borrows one for a single\ncall:\n  both keep the worker threads.\n- Out of memory: failing to allocate a compression context now returns\nan\n  `OutOfMemory` error instead of panicking. The decoders report\n  `OutOfMemory` (they said `Other`), and so does zstd's own\n`memory_allocation` error, which no longer carries a `zstd::Error`. None\nof these errors allocate\n([#&#8203;414](https://redirect.github.com/gyscos/zstd-rs/issues/414),\nthanks [@&#8203;gleocadie](https://redirect.github.com/gleocadie), and\n[#&#8203;418](https://redirect.github.com/gyscos/zstd-rs/issues/418)).\n- `write::Encoder` no longer writes a second, empty frame when flushed\nwhile\n  a finish is being retried. Behaviour change: `write()` in that state\nreturns the \"encoder is finished\" error\n([#&#8203;404](https://redirect.github.com/gyscos/zstd-rs/issues/404)).\n- `AutoFinishEncoder` and `AutoFlushDecoder` no longer abort the process\nwhen the writer or callback panics while another panic unwinds\n([#&#8203;404](https://redirect.github.com/gyscos/zstd-rs/issues/404)).\n\n#### Upgrading with the `experimental` feature\n\nzstd-safe up to 8.2 has `CCtx::try_clone()` and `DCtx::try_clone()`\nbehind\n`experimental`, and they call the functions zstd 1.6.0 removed: with\n`experimental`, those versions no longer build against zstd-sys 2.2.0.\nUpdate to zstd-safe 8.4.0 (zstd 0.14.5), or stay on the previous\nzstd-sys\nwith `cargo update -p zstd-sys --precise 2.1.3+zstd.1.5.7`.\n\nThe same applies to the 0.13 line: zstd 0.13 picks up zstd-sys 2.2.0\n(and\nzstd 1.6.0) on `cargo update`, except with `experimental`.\n\n</details>\n\n---\n\n### Configuration\n\n📅 **Schedule**: (UTC)\n\n- Branch creation\n  - \"before 8am on Friday\"\n- Automerge\n  - At any time (no schedule defined)\n\n🚦 **Automerge**: Disabled by config. Please merge this manually once you\nare satisfied.\n\n♻ **Rebasing**: Whenever PR becomes conflicted, or you tick the\nrebase/retry checkbox.\n\n👻 **Immortal**: This PR will be recreated if closed unmerged. Get\n[config\nhelp](https://redirect.github.com/renovatebot/renovate/discussions) if\nthat's undesired.\n\n---\n\n- [ ] <!-- rebase-check -->If you want to rebase/retry this PR, check\nthis box\n\n---\n\nThis PR was generated by [Mend Renovate](https://mend.io/renovate/).\nView the [repository job\nlog](https://developer.mend.io/github/open-telemetry/otel-arrow).\n\n<!--renovate-debug:eyJjcmVhdGVkSW5WZXIiOiI0NC4yNDkuMSIsInVwZGF0ZWRJblZlciI6IjQ0LjI2Mi4xIiwidGFyZ2V0QnJhbmNoIjoibWFpbiIsImxhYmVscyI6WyJkZXBlbmRlbmNpZXMiXX0=-->\n\nCo-authored-by: renovate[bot] <29139614+renovate[bot]@users.noreply.github.com>",
          "timestamp": "2026-11-27T04:26:05Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/04c87cad179a51c4d3228576aed0165265851d9f"
        },
        "date": 1795916998260,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.44,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.88,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9982,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.57,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.3 MiB, error=1.7%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 14.7,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.2 MiB, error=3.4%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.1,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=0.8%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.15,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.22,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.5 MiB, error=2.5%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.36,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.6 MiB, error=0.6%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "renovate[bot]",
            "username": "renovate[bot]",
            "email": "29139614+renovate[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "04c87cad179a51c4d3228576aed0165265851d9f",
          "message": "chore(deps): update rust patches and stable minors (#4842)\n\nThis PR contains the following updates:\n\n| Package | Type | Update | Change |\n|---|---|---|---|\n| [ahash](https://redirect.github.com/tkaitchuck/ahash) |\nworkspace.dependencies | patch | `0.8.12` → `0.8.14` |\n| [aws-config](https://redirect.github.com/smithy-lang/smithy-rs) |\nworkspace.dependencies | patch | `1.13.3` → `1.13.4` |\n|\n[aws-msk-iam-sasl-signer](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs)\n| workspace.dependencies | patch | `1.0.1` → `1.0.2` |\n| [blake3](https://redirect.github.com/BLAKE3-team/BLAKE3) |\nworkspace.dependencies | patch | `1.8.7` → `1.8.8` |\n| [clap](https://redirect.github.com/clap-rs/clap) |\nworkspace.dependencies | patch | `4.6.9` → `4.6.10` |\n| [crc32fast](https://redirect.github.com/srijs/rust-crc32fast) |\nworkspace.dependencies | patch | `1.5.5` → `1.5.6` |\n| [hyper](https://hyper.rs)\n([source](https://redirect.github.com/hyperium/hyper)) |\nworkspace.dependencies | minor | `1.12.0` → `1.13.0` |\n| [pest](https://pest.rs/)\n([source](https://redirect.github.com/pest-parser/pest)) |\nworkspace.dependencies | patch | `2.9.6` → `2.9.7` |\n| [pest_derive](https://pest.rs/)\n([source](https://redirect.github.com/pest-parser/pest)) |\nworkspace.dependencies | patch | `2.9.6` → `2.9.7` |\n| [regex](https://redirect.github.com/rust-lang/regex) |\nworkspace.dependencies | patch | `1.13.1` → `1.13.2` |\n| [sha2](https://redirect.github.com/RustCrypto/hashes) |\nworkspace.dependencies | patch | `0.11.1` → `0.11.2` |\n| [toml](https://redirect.github.com/toml-rs/toml) |\nworkspace.dependencies | patch | `1.2.2+spec-1.1.0` → `1.2.3` |\n| [zstd](https://redirect.github.com/gyscos/zstd-rs) |\nworkspace.dependencies | patch | `0.14.4` → `0.14.5` |\n\n---\n\n### Release Notes\n\n<details>\n<summary>tkaitchuck/ahash (ahash)</summary>\n\n###\n[`v0.8.14`](https://redirect.github.com/tkaitchuck/aHash/releases/tag/v0.8.14)\n\n[Compare\nSource](https://redirect.github.com/tkaitchuck/ahash/compare/v0.8.13...v0.8.14)\n\n#### What's Changed\n\n- Fix some typos by\n[@&#8203;BaldDemian](https://redirect.github.com/BaldDemian) in\n[tkaitchuck/aHash#275](https://redirect.github.com/tkaitchuck/aHash/pull/275)\n- docs: fix typos by [@&#8203;dciug](https://redirect.github.com/dciug)\nin\n[tkaitchuck/aHash#280](https://redirect.github.com/tkaitchuck/aHash/pull/280)\n- Avoid \\[u64; 4] -> \\[u128; 2] conversion. by\n[@&#8203;briansmith](https://redirect.github.com/briansmith) in\n[tkaitchuck/aHash#266](https://redirect.github.com/tkaitchuck/aHash/pull/266)\n- feat: Update getrandom to 0.4 by\n[@&#8203;Marwes](https://redirect.github.com/Marwes) in\n[tkaitchuck/aHash#287](https://redirect.github.com/tkaitchuck/aHash/pull/287)\n- Update hashbrown benchmark link by\n[@&#8203;TheIronBorn](https://redirect.github.com/TheIronBorn) in\n[tkaitchuck/aHash#262](https://redirect.github.com/tkaitchuck/aHash/pull/262)\n- Add serialization to RandomState struct by\n[@&#8203;alexeysofin](https://redirect.github.com/alexeysofin) in\n[tkaitchuck/aHash#284](https://redirect.github.com/tkaitchuck/aHash/pull/284)\n- Fix typo in comment about Knuth's PRNG constant by\n[@&#8203;PallHaraldsson](https://redirect.github.com/PallHaraldsson) in\n[tkaitchuck/aHash#293](https://redirect.github.com/tkaitchuck/aHash/pull/293)\n- Make serde compatible with no_std feature in Cargo.toml by\n[@&#8203;Masterchef365](https://redirect.github.com/Masterchef365) in\n[tkaitchuck/aHash#289](https://redirect.github.com/tkaitchuck/aHash/pull/289)\n- Allow but don't require getrandom 0.4 by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#294](https://redirect.github.com/tkaitchuck/aHash/pull/294)\n- Bump Rust version we test with by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#296](https://redirect.github.com/tkaitchuck/aHash/pull/296)\n- Fix the quality issues raised in\n[#&#8203;292](https://redirect.github.com/tkaitchuck/ahash/issues/292).\nby [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#295](https://redirect.github.com/tkaitchuck/aHash/pull/295)\n- Update Cargo.toml for getrandom on wasm by\n[@&#8203;Its-Just-Nans](https://redirect.github.com/Its-Just-Nans) in\n[tkaitchuck/aHash#290](https://redirect.github.com/tkaitchuck/aHash/pull/290)\n- fix: ensure consistent hashing for specialized owned and reference\ntypes by [@&#8203;agmbk](https://redirect.github.com/agmbk) in\n[tkaitchuck/aHash#286](https://redirect.github.com/tkaitchuck/aHash/pull/286)\n- Strengthen no panic checks by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#297](https://redirect.github.com/tkaitchuck/aHash/pull/297)\n- Make sure we don't depend on std without the cfg by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#298](https://redirect.github.com/tkaitchuck/aHash/pull/298)\n- Fix issues on other architectures by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#302](https://redirect.github.com/tkaitchuck/aHash/pull/302)\n- Revert reference specializations from\n[#&#8203;286](https://redirect.github.com/tkaitchuck/ahash/issues/286)\n(fixes\n[#&#8203;303](https://redirect.github.com/tkaitchuck/ahash/issues/303))\nby [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#305](https://redirect.github.com/tkaitchuck/aHash/pull/305)\n- Simplify build flags for aes vs fallback by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#304](https://redirect.github.com/tkaitchuck/aHash/pull/304)\n- Merge master\n([#&#8203;302](https://redirect.github.com/tkaitchuck/ahash/issues/302),\n[#&#8203;305](https://redirect.github.com/tkaitchuck/ahash/issues/305),\n[#&#8203;304](https://redirect.github.com/tkaitchuck/ahash/issues/304))\ninto 0.8 by [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck)\nin\n[tkaitchuck/aHash#306](https://redirect.github.com/tkaitchuck/aHash/pull/306)\n- Fix quality issues in finish, and optimize related paths by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#309](https://redirect.github.com/tkaitchuck/aHash/pull/309)\n- Test with SMHasher3 instead of rurban's SMHasher by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#308](https://redirect.github.com/tkaitchuck/aHash/pull/308)\n- Override BuildHasher::hash_one on stable as well by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#310](https://redirect.github.com/tkaitchuck/aHash/pull/310)\n- Merge master into release branch by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#311](https://redirect.github.com/tkaitchuck/aHash/pull/311)\n\n#### New Contributors\n\n- [@&#8203;BaldDemian](https://redirect.github.com/BaldDemian) made\ntheir first contribution in\n[tkaitchuck/aHash#275](https://redirect.github.com/tkaitchuck/aHash/pull/275)\n- [@&#8203;dciug](https://redirect.github.com/dciug) made their first\ncontribution in\n[tkaitchuck/aHash#280](https://redirect.github.com/tkaitchuck/aHash/pull/280)\n- [@&#8203;Marwes](https://redirect.github.com/Marwes) made their first\ncontribution in\n[tkaitchuck/aHash#287](https://redirect.github.com/tkaitchuck/aHash/pull/287)\n- [@&#8203;TheIronBorn](https://redirect.github.com/TheIronBorn) made\ntheir first contribution in\n[tkaitchuck/aHash#262](https://redirect.github.com/tkaitchuck/aHash/pull/262)\n- [@&#8203;alexeysofin](https://redirect.github.com/alexeysofin) made\ntheir first contribution in\n[tkaitchuck/aHash#284](https://redirect.github.com/tkaitchuck/aHash/pull/284)\n- [@&#8203;PallHaraldsson](https://redirect.github.com/PallHaraldsson)\nmade their first contribution in\n[tkaitchuck/aHash#293](https://redirect.github.com/tkaitchuck/aHash/pull/293)\n- [@&#8203;Masterchef365](https://redirect.github.com/Masterchef365)\nmade their first contribution in\n[tkaitchuck/aHash#289](https://redirect.github.com/tkaitchuck/aHash/pull/289)\n- [@&#8203;Its-Just-Nans](https://redirect.github.com/Its-Just-Nans)\nmade their first contribution in\n[tkaitchuck/aHash#290](https://redirect.github.com/tkaitchuck/aHash/pull/290)\n- [@&#8203;agmbk](https://redirect.github.com/agmbk) made their first\ncontribution in\n[tkaitchuck/aHash#286](https://redirect.github.com/tkaitchuck/aHash/pull/286)\n\n**Full Changelog**:\n<https://github.com/tkaitchuck/aHash/compare/v0.8.13...v0.8.14>\n\n###\n[`v0.8.13`](https://redirect.github.com/tkaitchuck/aHash/releases/tag/v0.8.13)\n\n[Compare\nSource](https://redirect.github.com/tkaitchuck/ahash/compare/v0.8.12...v0.8.13)\n\n#### What's Changed\n\nFixes a number of issues most notably\n[#&#8203;292](https://redirect.github.com/tkaitchuck/ahash/issues/292)\n\n**Full Changelog**:\n<https://github.com/tkaitchuck/aHash/compare/v0.8.12...v0.8.13>\n\n</details>\n\n<details>\n<summary>yuhao-su/aws-msk-iam-sasl-signer-rs\n(aws-msk-iam-sasl-signer)</summary>\n\n###\n[`v1.0.2`](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/blob/HEAD/CHANGELOG.md#102---2026-11-26)\n\n[Compare\nSource](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/compare/v1.0.1...v1.0.2)\n\n- Cap the token lifetime at the credentials' expiry, so clients refresh\nthe token before the credentials expire\n([#&#8203;14](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/14),\n[#&#8203;17](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/17))\n- Rewrite the examples, README and API docs\n([#&#8203;13](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/13))\n\n</details>\n\n<details>\n<summary>BLAKE3-team/BLAKE3 (blake3)</summary>\n\n###\n[`v1.8.8`](https://redirect.github.com/BLAKE3-team/BLAKE3/releases/tag/1.8.8)\n\n[Compare\nSource](https://redirect.github.com/BLAKE3-team/BLAKE3/compare/1.8.7...1.8.8)\n\nversion 1.8.8\n\nChanges since 1.8.7:\n\n-\n[#&#8203;582](https://redirect.github.com/BLAKE3-team/BLAKE3/issues/582)\nadds some alignment optimizations to make performance more\n  consistent for short inputs.\n- Soundness fix in `blake3_xof_many_avx512`, which is public but hidden\n  (for benchmarks). Callers using the documented API are unaffected.\n- `Hash::to_hex` and `Hash::from_hex` are more likely to be constant\n  time.\n\n</details>\n\n<details>\n<summary>clap-rs/clap (clap)</summary>\n\n###\n[`v4.6.10`](https://redirect.github.com/clap-rs/clap/blob/HEAD/CHANGELOG.md#4610---2026-11-24)\n\n[Compare\nSource](https://redirect.github.com/clap-rs/clap/compare/v4.6.9...v4.6.10)\n\n##### Performance\n\n- Reduce per-argument parse overhead\n\n</details>\n\n<details>\n<summary>srijs/rust-crc32fast (crc32fast)</summary>\n\n###\n[`v1.5.6`](https://redirect.github.com/srijs/rust-crc32fast/compare/v1.5.5...v1.5.6)\n\n[Compare\nSource](https://redirect.github.com/srijs/rust-crc32fast/compare/v1.5.5...v1.5.6)\n\n</details>\n\n<details>\n<summary>hyperium/hyper (hyper)</summary>\n\n###\n[`v1.13.0`](https://redirect.github.com/hyperium/hyper/blob/HEAD/CHANGELOG.md#v1130-2026-11-23)\n\n[Compare\nSource](https://redirect.github.com/hyperium/hyper/compare/v1.12.0...v1.13.0)\n\n##### Bug Fixes\n\n- **client:** fail parked h2 request with connection error on close\n([#&#8203;4275](https://redirect.github.com/hyperium/hyper/issues/4275))\n([dea9acb5](https://redirect.github.com/hyperium/hyper/commit/dea9acb5344e0e34bb9196f5493464db68edd24a),\ncloses\n[#&#8203;4269](https://redirect.github.com/hyperium/hyper/issues/4269))\n- **http1:**\n- preserve streaming bodies when coercing HTTP/2 requests\n([#&#8203;4236](https://redirect.github.com/hyperium/hyper/issues/4236))\n([21da6a59](https://redirect.github.com/hyperium/hyper/commit/21da6a59db9a90631302e7b173c106b723b9065f))\n- prevent `SendRequest` from reporting ready while a request is pending\n([#&#8203;4247](https://redirect.github.com/hyperium/hyper/issues/4247))\n([47c725c4](https://redirect.github.com/hyperium/hyper/commit/47c725c459ede66e68ad705f7da9a901abbbdc17),\ncloses\n[#&#8203;4246](https://redirect.github.com/hyperium/hyper/issues/4246))\n- avoid adding connection-close to 101 responses\n([#&#8203;4248](https://redirect.github.com/hyperium/hyper/issues/4248))\n([ac3f9501](https://redirect.github.com/hyperium/hyper/commit/ac3f9501de373388fb9914e285134cfec2283bd8),\ncloses\n[#&#8203;4244](https://redirect.github.com/hyperium/hyper/issues/4244))\n- error when final body chunk is shorter than content-length\n([#&#8203;4270](https://redirect.github.com/hyperium/hyper/issues/4270))\n([75062064](https://redirect.github.com/hyperium/hyper/commit/750620646ba0777daa45be3d82bd1704dcf470b8))\n- drop Content-Length when a response also has Transfer-Encoding\n([#&#8203;4264](https://redirect.github.com/hyperium/hyper/issues/4264))\n([378f8479](https://redirect.github.com/hyperium/hyper/commit/378f8479b8b703d098b46de1cec9ea648f12ea69),\ncloses\n[#&#8203;4263](https://redirect.github.com/hyperium/hyper/issues/4263))\n- drain in-flight requests before dispatcher shutdown\n([#&#8203;4222](https://redirect.github.com/hyperium/hyper/issues/4222))\n([97fff93e](https://redirect.github.com/hyperium/hyper/commit/97fff93e53f9e6a993f2d6a25d50883b7b8752a7),\ncloses\n[#&#8203;4202](https://redirect.github.com/hyperium/hyper/issues/4202))\n- **http2:**\n- report zero body size hint for HEAD responses\n([#&#8203;4237](https://redirect.github.com/hyperium/hyper/issues/4237))\n([4e1c0fbb](https://redirect.github.com/hyperium/hyper/commit/4e1c0fbb9db68936c952c481321d96f536568283))\n- prevent requests from hanging during concurrent connection shutdown\nrace\n([#&#8203;4242](https://redirect.github.com/hyperium/hyper/issues/4242))\n([5634b91d](https://redirect.github.com/hyperium/hyper/commit/5634b91d607ba1b781699765b22f16fd6ec1c8b7))\n- strip all headers named in every Connection header\n([#&#8203;4271](https://redirect.github.com/hyperium/hyper/issues/4271))\n([a44e32a7](https://redirect.github.com/hyperium/hyper/commit/a44e32a7f85a1f98e34307ae17985c0bc1349a03))\n- keep connection open after rejecting CONNECT\n([#&#8203;4235](https://redirect.github.com/hyperium/hyper/issues/4235))\n([88520c3e](https://redirect.github.com/hyperium/hyper/commit/88520c3eaea391f8ba49591a84f8439998b76191))\n\n##### Features\n\n- **http2:** add an executor getter for server and client\n([#&#8203;4250](https://redirect.github.com/hyperium/hyper/issues/4250))\n([b638fc0d](https://redirect.github.com/hyperium/hyper/commit/b638fc0de351987f3eaffa2bdabd393c8679a9e8))\n\n</details>\n\n<details>\n<summary>pest-parser/pest (pest)</summary>\n\n###\n[`v2.9.7`](https://redirect.github.com/pest-parser/pest/releases/tag/v2.9.7)\n\n[Compare\nSource](https://redirect.github.com/pest-parser/pest/compare/v2.9.6...v2.9.7)\n\n#### What's Changed\n\n- ci: add gh actions lock by\n[@&#8203;tomtau](https://redirect.github.com/tomtau) in\n[#&#8203;1239](https://redirect.github.com/pest-parser/pest/pull/1239)\n- Reduce per-entry overhead of the stack guard and call-limit check by\n[@&#8203;tomtau](https://redirect.github.com/tomtau) in\n[#&#8203;1241](https://redirect.github.com/pest-parser/pest/pull/1241)\n\n**Full Changelog**:\n<https://github.com/pest-parser/pest/compare/v2.9.6...v2.9.7>\n\n#### Warning: Semantic Versioning\n\nNote that the node tag feature in 2.6.0 was a technically\nsemver-breaking change even though it is a backwards-compatible /\nnon-breaking change in the meta-grammar. There may be similar\nnon-breaking changes to the meta-grammar between minor versions in the\nfuture. These non-breaking changes, however, may translate into\nsemver-breaking changes due to the additional variants propagated from\nthe generated `Rule` enum.\n\nThis new feature caused issues in some Cargo version resolution\nsituations where Cargo mixed different versions of pest dependencies.\nFor this reason, these \"grammar non-breaking but semver-breaking\"\nchanges are now available only under the \"grammar-extras\" feature flag.\nIf you would like to use node tags (or other future grammar features),\nyou can do so by enabling this flag on the pest_derive crate in your\nCargo.toml:\n\n```\n...\npest_derive = { version = \"2.9\", features = [\"grammar-extras\"] }\n```\n\npest 2.9.3 and 2.9.4 required a `stacker` dependency which relies on a C\ncompiler toolchain; this was made optional for non-native targets and\ncan be opt-in enabled with the feature flag in those targets (see\n[native stack\nguard](https://redirect.github.com/pest-parser/pest#native-stack-guard)\nnotes in README):\n\n```\n...\npest = { version = \"2.9.5\", features = [\"stack-guard\"] }\n```\n\n</details>\n\n<details>\n<summary>rust-lang/regex (regex)</summary>\n\n###\n[`v1.13.2`](https://redirect.github.com/rust-lang/regex/blob/HEAD/CHANGELOG.md#1132-2026-11-17)\n\n[Compare\nSource](https://redirect.github.com/rust-lang/regex/compare/1.13.1...1.13.2)\n\n\\===================\nBug fixes:\n\n-\n[#&#8203;1333](https://redirect.github.com/rust-lang/regex/issues/1333):\n  Fix a glob syntax error in `package.include`.\n-\n[#&#8203;1388](https://redirect.github.com/rust-lang/regex/issues/1388),\n[#&#8203;1344](https://redirect.github.com/rust-lang/regex/issues/1344):\n  Panic in `BoundedBacktracker` when haystack length exceeds capacity.\n-\n[#&#8203;1389](https://redirect.github.com/rust-lang/regex/issues/1389):\n  Revert default pool capacity change.\n-\n[#&#8203;1394](https://redirect.github.com/rust-lang/regex/issues/1394),\n[#&#8203;1392](https://redirect.github.com/rust-lang/regex/issues/1392):\n  Allow Parser to be reused in `regex-syntax`.\n-\n[#&#8203;1395](https://redirect.github.com/rust-lang/regex/issues/1395),\n[#&#8203;1393](https://redirect.github.com/rust-lang/regex/issues/1393):\n  Make Position's Ord match Eq in `regex-syntax`.\n-\n[#&#8203;1400](https://redirect.github.com/rust-lang/regex/issues/1400):\nFix incorrect match offsets for alternations whose branches start with\nthe\n  same repetition.\n-\n[#&#8203;1415](https://redirect.github.com/rust-lang/regex/issues/1415):\n  Avoid PikeVM panic with excess capture slots.\n-\n[#&#8203;1417](https://redirect.github.com/rust-lang/regex/issues/1417):\n  The `Pattern` trait now requires `unsafe`.\n-\n[#&#8203;1419](https://redirect.github.com/rust-lang/regex/issues/1419):\n  Read the high half of a serialized `ByteSet` from the right offset.\n-\n[a1e367b](https://redirect.github.com/rust-lang/regex/commit/a1e367bbb6a51aaad2d0b23a74608c09a3a50b87):\n  Fix a bug when `WhichCaptures::None` is used.\n-\n[#&#8203;1406](https://redirect.github.com/rust-lang/regex/issues/1406):\n  Fix off-by-one error.\n\nEnhancements:\n\n-\n[80b9d14](https://redirect.github.com/rust-lang/regex/commit/80b9d14e4be9f0b703a742d11c064abce05f210b):\n  Add is_match_with to `regex-automata::meta::Regex`.\n\nPerformance:\n\n-\n[#&#8203;1352](https://redirect.github.com/rust-lang/regex/issues/1352):\n  Do codepoint range canonicalization in-place.\n\nDocumentation:\n\n-\n[#&#8203;1380](https://redirect.github.com/rust-lang/regex/issues/1380):\n  Document overflow for `Span::offset`.\n\n</details>\n\n<details>\n<summary>RustCrypto/hashes (sha2)</summary>\n\n###\n[`v0.11.2`](https://redirect.github.com/RustCrypto/hashes/compare/sha2-v0.11.1...sha2-v0.11.2)\n\n[Compare\nSource](https://redirect.github.com/RustCrypto/hashes/compare/sha2-v0.11.1...sha2-v0.11.2)\n\n</details>\n\n<details>\n<summary>toml-rs/toml (toml)</summary>\n\n###\n[`v1.2.3`](https://redirect.github.com/toml-rs/toml/compare/toml-v1.2.2...toml-v1.2.3)\n\n[Compare\nSource](https://redirect.github.com/toml-rs/toml/compare/toml-v1.2.2...toml-v1.2.3)\n\n</details>\n\n<details>\n<summary>gyscos/zstd-rs (zstd)</summary>\n\n###\n[`v0.14.5`](https://redirect.github.com/gyscos/zstd-rs/releases/tag/v0.14.5):\nzstd 0.14.5\n\n[Compare\nSource](https://redirect.github.com/gyscos/zstd-rs/compare/v0.14.4...v0.14.5)\n\n### zstd 0.14.5, zstd-safe 8.4.0, zstd-sys 2.2.0\n\nThis release bundles zstd 1.6.0, which fixes\n[CVE-2026-124851](https://www.cve.org/CVERecord?id=CVE-2026-124851) and\na\nbatch of memory-safety bugs ([upstream release\nnotes](https://redirect.github.com/facebook/zstd/releases/tag/v1.6.0)).\nUpdating is recommended. It also fixes three soundness issues in\nzstd-safe\n([#&#8203;401](https://redirect.github.com/gyscos/zstd-rs/issues/401),\n[#&#8203;415](https://redirect.github.com/gyscos/zstd-rs/issues/415),\n[#&#8203;416](https://redirect.github.com/gyscos/zstd-rs/issues/416)).\n\nWith `pkg-config`, the system's zstd library is used instead of the\nbundled\none: update it to 1.6.0 to get the upstream fixes.\n\nRust 1.64 remains supported.\n\n#### zstd-sys 2.2.0+zstd.1.6.0\n\n- Bundle zstd 1.6.0\n([#&#8203;420](https://redirect.github.com/gyscos/zstd-rs/issues/420),\nthanks [@&#8203;emschwartz](https://redirect.github.com/emschwartz)). It\nalso fixes the wasm build\n  with zstd 1.6.0.\n- zstd 1.6.0 made these part of its stable API, so they no longer need\nthe\n  `experimental` feature: `ZSTD_getFrameHeader`, `ZSTD_FrameHeader`,\n  `ZSTD_FrameType_e`, `ZSTD_createDDict_byReference`,\n`ZSTD_CCtx_loadDictionary_advanced`,\n`ZSTD_DCtx_loadDictionary_advanced`,\n  `ZSTD_dictContentType_e` and `ZSTD_dictLoadMethod_e`.\n- `experimental`: zstd 1.6.0 removed `ZSTD_copyCCtx` and\n`ZSTD_copyDCtx`, and\n  added `ZSTD_isDeterministicBuild`.\n- zstd 1.6.0 disables legacy format support by default, but the `legacy`\n  feature keeps working as before (on by default).\n\n#### zstd-safe 8.4.0\n\nNew API:\n\n- `get_frame_header()` returns a frame's header (`FrameHeader`, zstd's\nown\n  struct), or how much of the frame it needs (`FrameHeaderStatus`).\n  `get_frame_header_advanced()` takes a `FrameFormat` (`experimental`).\n- `CCtx::load_dictionary_advanced()` and\n`DCtx::load_dictionary_advanced()`\ntake a `DictContentType`. `ref_dictionary()` borrows the dictionary\ninstead\n  of copying it.\n- `DDict::create_by_reference()` no longer needs `experimental`.\n- Worker threads with owned data: `CCtx::set_cdict()`,\n`CCtx::set_prefix()`,\n  `CCtx::compress_with_cdict()`, `CCtx::compress_with_prefix()`,\n  `CDict::create_by_reference_owned()` (`experimental`), and\n  `CCtx::frame_workers()`, which tells how many workers a frame gets.\n\nFixes:\n\n- Leaking a `CCtx` in the middle of a multithreaded frame that reads a\nborrowed dictionary or prefix no longer lets the workers read it after\nthe\nborrow ends\n([#&#8203;401](https://redirect.github.com/gyscos/zstd-rs/issues/401),\n[#&#8203;411](https://redirect.github.com/gyscos/zstd-rs/issues/411)).\n- The block API no longer reads memory that an earlier one-shot call\nonly\nborrowed, or state zstd never set up\n([#&#8203;415](https://redirect.github.com/gyscos/zstd-rs/issues/415),\n[#&#8203;417](https://redirect.github.com/gyscos/zstd-rs/issues/417)).\n- `NoOp` no longer writes through a stale pointer when a `WriteBuf`'s\ncapacity changes between calls\n([#&#8203;416](https://redirect.github.com/gyscos/zstd-rs/issues/416),\n[#&#8203;417](https://redirect.github.com/gyscos/zstd-rs/issues/417)).\n- Worker tracking stays in step with zstd: in `compress2()` when the\n  destination panics, with stale pledged sizes, and with clamped\n`NbWorkers`\n([#&#8203;407](https://redirect.github.com/gyscos/zstd-rs/issues/407)).\n- One-shot calls end their session before the `WriteBuf` runs, so a\npanicking destination no longer leaves the context pointing at borrowed\nbuffers\n([#&#8203;409](https://redirect.github.com/gyscos/zstd-rs/issues/409)).\n\nBehaviour changes:\n\n- With worker threads, a streaming frame that reads borrowed data (a\nprefix\nfrom `ref_prefix()`, a `CDict` made by `create_by_reference()`, a\ndictionary\n  from `ref_dictionary()`) runs on the calling thread, and `JobSize`,\n`OverlapSizeLog` and `RSyncable` have no effect on it. `compress2()` and\n  the owned variants above keep the workers.\n- `NbWorkers` is refused (`parameter_unsupported`) without the `zstdmt`\n  feature, even when the linked zstd library has threads. `zstdmt` now\n  enables `alloc`.\n- `compress_block()` / `decompress_block()` run in block sessions of\ntheir\n  own: any other `&mut self` method ends the session, and a failed block\n  call poisons the context until a reset.\n- `WriteBuf`'s contract now says its capacity and pointer must not\nchange\n  while zstd-safe uses the buffer (they may between uses, as a `Vec`'s\n  does). Every implementation in this crate already did; check your own\n  `unsafe impl WriteBuf`.\n\n#### zstd 0.14.5\n\n- `DecoderDictionary::new()` and `try_new()` no longer need\n`experimental`.\n- `EncoderDictionary` is `Clone`, and `EncoderDictionary::from_cdict()`\nwraps\nany prepared dictionary. Encoders and compressors keep their own handle,\nso\n`with_prepared_dictionary()` only needs the dictionary's bytes to\noutlive\n  them.\n- `write::Encoder::with_prefix()` takes a prefix the encoder owns, and\n`bulk::Compressor::compress_with_prefix()` borrows one for a single\ncall:\n  both keep the worker threads.\n- Out of memory: failing to allocate a compression context now returns\nan\n  `OutOfMemory` error instead of panicking. The decoders report\n  `OutOfMemory` (they said `Other`), and so does zstd's own\n`memory_allocation` error, which no longer carries a `zstd::Error`. None\nof these errors allocate\n([#&#8203;414](https://redirect.github.com/gyscos/zstd-rs/issues/414),\nthanks [@&#8203;gleocadie](https://redirect.github.com/gleocadie), and\n[#&#8203;418](https://redirect.github.com/gyscos/zstd-rs/issues/418)).\n- `write::Encoder` no longer writes a second, empty frame when flushed\nwhile\n  a finish is being retried. Behaviour change: `write()` in that state\nreturns the \"encoder is finished\" error\n([#&#8203;404](https://redirect.github.com/gyscos/zstd-rs/issues/404)).\n- `AutoFinishEncoder` and `AutoFlushDecoder` no longer abort the process\nwhen the writer or callback panics while another panic unwinds\n([#&#8203;404](https://redirect.github.com/gyscos/zstd-rs/issues/404)).\n\n#### Upgrading with the `experimental` feature\n\nzstd-safe up to 8.2 has `CCtx::try_clone()` and `DCtx::try_clone()`\nbehind\n`experimental`, and they call the functions zstd 1.6.0 removed: with\n`experimental`, those versions no longer build against zstd-sys 2.2.0.\nUpdate to zstd-safe 8.4.0 (zstd 0.14.5), or stay on the previous\nzstd-sys\nwith `cargo update -p zstd-sys --precise 2.1.3+zstd.1.5.7`.\n\nThe same applies to the 0.13 line: zstd 0.13 picks up zstd-sys 2.2.0\n(and\nzstd 1.6.0) on `cargo update`, except with `experimental`.\n\n</details>\n\n---\n\n### Configuration\n\n📅 **Schedule**: (UTC)\n\n- Branch creation\n  - \"before 8am on Friday\"\n- Automerge\n  - At any time (no schedule defined)\n\n🚦 **Automerge**: Disabled by config. Please merge this manually once you\nare satisfied.\n\n♻ **Rebasing**: Whenever PR becomes conflicted, or you tick the\nrebase/retry checkbox.\n\n👻 **Immortal**: This PR will be recreated if closed unmerged. Get\n[config\nhelp](https://redirect.github.com/renovatebot/renovate/discussions) if\nthat's undesired.\n\n---\n\n- [ ] <!-- rebase-check -->If you want to rebase/retry this PR, check\nthis box\n\n---\n\nThis PR was generated by [Mend Renovate](https://mend.io/renovate/).\nView the [repository job\nlog](https://developer.mend.io/github/open-telemetry/otel-arrow).\n\n<!--renovate-debug:eyJjcmVhdGVkSW5WZXIiOiI0NC4yNDkuMSIsInVwZGF0ZWRJblZlciI6IjQ0LjI2Mi4xIiwidGFyZ2V0QnJhbmNoIjoibWFpbiIsImxhYmVscyI6WyJkZXBlbmRlbmNpZXMiXX0=-->\n\nCo-authored-by: renovate[bot] <29139614+renovate[bot]@users.noreply.github.com>",
          "timestamp": "2026-11-27T04:26:05Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/04c87cad179a51c4d3228576aed0165265851d9f"
        },
        "date": 1795973737416,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.91,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.82,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9995,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.76,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.7 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.32,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.5 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.25,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.2 MiB, error=0.3%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.41,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=0.3%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.4,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.0 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.2 MiB, error=0.4%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "renovate[bot]",
            "username": "renovate[bot]",
            "email": "29139614+renovate[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "04c87cad179a51c4d3228576aed0165265851d9f",
          "message": "chore(deps): update rust patches and stable minors (#4842)\n\nThis PR contains the following updates:\n\n| Package | Type | Update | Change |\n|---|---|---|---|\n| [ahash](https://redirect.github.com/tkaitchuck/ahash) |\nworkspace.dependencies | patch | `0.8.12` → `0.8.14` |\n| [aws-config](https://redirect.github.com/smithy-lang/smithy-rs) |\nworkspace.dependencies | patch | `1.13.3` → `1.13.4` |\n|\n[aws-msk-iam-sasl-signer](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs)\n| workspace.dependencies | patch | `1.0.1` → `1.0.2` |\n| [blake3](https://redirect.github.com/BLAKE3-team/BLAKE3) |\nworkspace.dependencies | patch | `1.8.7` → `1.8.8` |\n| [clap](https://redirect.github.com/clap-rs/clap) |\nworkspace.dependencies | patch | `4.6.9` → `4.6.10` |\n| [crc32fast](https://redirect.github.com/srijs/rust-crc32fast) |\nworkspace.dependencies | patch | `1.5.5` → `1.5.6` |\n| [hyper](https://hyper.rs)\n([source](https://redirect.github.com/hyperium/hyper)) |\nworkspace.dependencies | minor | `1.12.0` → `1.13.0` |\n| [pest](https://pest.rs/)\n([source](https://redirect.github.com/pest-parser/pest)) |\nworkspace.dependencies | patch | `2.9.6` → `2.9.7` |\n| [pest_derive](https://pest.rs/)\n([source](https://redirect.github.com/pest-parser/pest)) |\nworkspace.dependencies | patch | `2.9.6` → `2.9.7` |\n| [regex](https://redirect.github.com/rust-lang/regex) |\nworkspace.dependencies | patch | `1.13.1` → `1.13.2` |\n| [sha2](https://redirect.github.com/RustCrypto/hashes) |\nworkspace.dependencies | patch | `0.11.1` → `0.11.2` |\n| [toml](https://redirect.github.com/toml-rs/toml) |\nworkspace.dependencies | patch | `1.2.2+spec-1.1.0` → `1.2.3` |\n| [zstd](https://redirect.github.com/gyscos/zstd-rs) |\nworkspace.dependencies | patch | `0.14.4` → `0.14.5` |\n\n---\n\n### Release Notes\n\n<details>\n<summary>tkaitchuck/ahash (ahash)</summary>\n\n###\n[`v0.8.14`](https://redirect.github.com/tkaitchuck/aHash/releases/tag/v0.8.14)\n\n[Compare\nSource](https://redirect.github.com/tkaitchuck/ahash/compare/v0.8.13...v0.8.14)\n\n#### What's Changed\n\n- Fix some typos by\n[@&#8203;BaldDemian](https://redirect.github.com/BaldDemian) in\n[tkaitchuck/aHash#275](https://redirect.github.com/tkaitchuck/aHash/pull/275)\n- docs: fix typos by [@&#8203;dciug](https://redirect.github.com/dciug)\nin\n[tkaitchuck/aHash#280](https://redirect.github.com/tkaitchuck/aHash/pull/280)\n- Avoid \\[u64; 4] -> \\[u128; 2] conversion. by\n[@&#8203;briansmith](https://redirect.github.com/briansmith) in\n[tkaitchuck/aHash#266](https://redirect.github.com/tkaitchuck/aHash/pull/266)\n- feat: Update getrandom to 0.4 by\n[@&#8203;Marwes](https://redirect.github.com/Marwes) in\n[tkaitchuck/aHash#287](https://redirect.github.com/tkaitchuck/aHash/pull/287)\n- Update hashbrown benchmark link by\n[@&#8203;TheIronBorn](https://redirect.github.com/TheIronBorn) in\n[tkaitchuck/aHash#262](https://redirect.github.com/tkaitchuck/aHash/pull/262)\n- Add serialization to RandomState struct by\n[@&#8203;alexeysofin](https://redirect.github.com/alexeysofin) in\n[tkaitchuck/aHash#284](https://redirect.github.com/tkaitchuck/aHash/pull/284)\n- Fix typo in comment about Knuth's PRNG constant by\n[@&#8203;PallHaraldsson](https://redirect.github.com/PallHaraldsson) in\n[tkaitchuck/aHash#293](https://redirect.github.com/tkaitchuck/aHash/pull/293)\n- Make serde compatible with no_std feature in Cargo.toml by\n[@&#8203;Masterchef365](https://redirect.github.com/Masterchef365) in\n[tkaitchuck/aHash#289](https://redirect.github.com/tkaitchuck/aHash/pull/289)\n- Allow but don't require getrandom 0.4 by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#294](https://redirect.github.com/tkaitchuck/aHash/pull/294)\n- Bump Rust version we test with by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#296](https://redirect.github.com/tkaitchuck/aHash/pull/296)\n- Fix the quality issues raised in\n[#&#8203;292](https://redirect.github.com/tkaitchuck/ahash/issues/292).\nby [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#295](https://redirect.github.com/tkaitchuck/aHash/pull/295)\n- Update Cargo.toml for getrandom on wasm by\n[@&#8203;Its-Just-Nans](https://redirect.github.com/Its-Just-Nans) in\n[tkaitchuck/aHash#290](https://redirect.github.com/tkaitchuck/aHash/pull/290)\n- fix: ensure consistent hashing for specialized owned and reference\ntypes by [@&#8203;agmbk](https://redirect.github.com/agmbk) in\n[tkaitchuck/aHash#286](https://redirect.github.com/tkaitchuck/aHash/pull/286)\n- Strengthen no panic checks by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#297](https://redirect.github.com/tkaitchuck/aHash/pull/297)\n- Make sure we don't depend on std without the cfg by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#298](https://redirect.github.com/tkaitchuck/aHash/pull/298)\n- Fix issues on other architectures by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#302](https://redirect.github.com/tkaitchuck/aHash/pull/302)\n- Revert reference specializations from\n[#&#8203;286](https://redirect.github.com/tkaitchuck/ahash/issues/286)\n(fixes\n[#&#8203;303](https://redirect.github.com/tkaitchuck/ahash/issues/303))\nby [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#305](https://redirect.github.com/tkaitchuck/aHash/pull/305)\n- Simplify build flags for aes vs fallback by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#304](https://redirect.github.com/tkaitchuck/aHash/pull/304)\n- Merge master\n([#&#8203;302](https://redirect.github.com/tkaitchuck/ahash/issues/302),\n[#&#8203;305](https://redirect.github.com/tkaitchuck/ahash/issues/305),\n[#&#8203;304](https://redirect.github.com/tkaitchuck/ahash/issues/304))\ninto 0.8 by [@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck)\nin\n[tkaitchuck/aHash#306](https://redirect.github.com/tkaitchuck/aHash/pull/306)\n- Fix quality issues in finish, and optimize related paths by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#309](https://redirect.github.com/tkaitchuck/aHash/pull/309)\n- Test with SMHasher3 instead of rurban's SMHasher by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#308](https://redirect.github.com/tkaitchuck/aHash/pull/308)\n- Override BuildHasher::hash_one on stable as well by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#310](https://redirect.github.com/tkaitchuck/aHash/pull/310)\n- Merge master into release branch by\n[@&#8203;tkaitchuck](https://redirect.github.com/tkaitchuck) in\n[tkaitchuck/aHash#311](https://redirect.github.com/tkaitchuck/aHash/pull/311)\n\n#### New Contributors\n\n- [@&#8203;BaldDemian](https://redirect.github.com/BaldDemian) made\ntheir first contribution in\n[tkaitchuck/aHash#275](https://redirect.github.com/tkaitchuck/aHash/pull/275)\n- [@&#8203;dciug](https://redirect.github.com/dciug) made their first\ncontribution in\n[tkaitchuck/aHash#280](https://redirect.github.com/tkaitchuck/aHash/pull/280)\n- [@&#8203;Marwes](https://redirect.github.com/Marwes) made their first\ncontribution in\n[tkaitchuck/aHash#287](https://redirect.github.com/tkaitchuck/aHash/pull/287)\n- [@&#8203;TheIronBorn](https://redirect.github.com/TheIronBorn) made\ntheir first contribution in\n[tkaitchuck/aHash#262](https://redirect.github.com/tkaitchuck/aHash/pull/262)\n- [@&#8203;alexeysofin](https://redirect.github.com/alexeysofin) made\ntheir first contribution in\n[tkaitchuck/aHash#284](https://redirect.github.com/tkaitchuck/aHash/pull/284)\n- [@&#8203;PallHaraldsson](https://redirect.github.com/PallHaraldsson)\nmade their first contribution in\n[tkaitchuck/aHash#293](https://redirect.github.com/tkaitchuck/aHash/pull/293)\n- [@&#8203;Masterchef365](https://redirect.github.com/Masterchef365)\nmade their first contribution in\n[tkaitchuck/aHash#289](https://redirect.github.com/tkaitchuck/aHash/pull/289)\n- [@&#8203;Its-Just-Nans](https://redirect.github.com/Its-Just-Nans)\nmade their first contribution in\n[tkaitchuck/aHash#290](https://redirect.github.com/tkaitchuck/aHash/pull/290)\n- [@&#8203;agmbk](https://redirect.github.com/agmbk) made their first\ncontribution in\n[tkaitchuck/aHash#286](https://redirect.github.com/tkaitchuck/aHash/pull/286)\n\n**Full Changelog**:\n<https://github.com/tkaitchuck/aHash/compare/v0.8.13...v0.8.14>\n\n###\n[`v0.8.13`](https://redirect.github.com/tkaitchuck/aHash/releases/tag/v0.8.13)\n\n[Compare\nSource](https://redirect.github.com/tkaitchuck/ahash/compare/v0.8.12...v0.8.13)\n\n#### What's Changed\n\nFixes a number of issues most notably\n[#&#8203;292](https://redirect.github.com/tkaitchuck/ahash/issues/292)\n\n**Full Changelog**:\n<https://github.com/tkaitchuck/aHash/compare/v0.8.12...v0.8.13>\n\n</details>\n\n<details>\n<summary>yuhao-su/aws-msk-iam-sasl-signer-rs\n(aws-msk-iam-sasl-signer)</summary>\n\n###\n[`v1.0.2`](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/blob/HEAD/CHANGELOG.md#102---2026-11-26)\n\n[Compare\nSource](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/compare/v1.0.1...v1.0.2)\n\n- Cap the token lifetime at the credentials' expiry, so clients refresh\nthe token before the credentials expire\n([#&#8203;14](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/14),\n[#&#8203;17](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/17))\n- Rewrite the examples, README and API docs\n([#&#8203;13](https://redirect.github.com/yuhao-su/aws-msk-iam-sasl-signer-rs/issues/13))\n\n</details>\n\n<details>\n<summary>BLAKE3-team/BLAKE3 (blake3)</summary>\n\n###\n[`v1.8.8`](https://redirect.github.com/BLAKE3-team/BLAKE3/releases/tag/1.8.8)\n\n[Compare\nSource](https://redirect.github.com/BLAKE3-team/BLAKE3/compare/1.8.7...1.8.8)\n\nversion 1.8.8\n\nChanges since 1.8.7:\n\n-\n[#&#8203;582](https://redirect.github.com/BLAKE3-team/BLAKE3/issues/582)\nadds some alignment optimizations to make performance more\n  consistent for short inputs.\n- Soundness fix in `blake3_xof_many_avx512`, which is public but hidden\n  (for benchmarks). Callers using the documented API are unaffected.\n- `Hash::to_hex` and `Hash::from_hex` are more likely to be constant\n  time.\n\n</details>\n\n<details>\n<summary>clap-rs/clap (clap)</summary>\n\n###\n[`v4.6.10`](https://redirect.github.com/clap-rs/clap/blob/HEAD/CHANGELOG.md#4610---2026-11-24)\n\n[Compare\nSource](https://redirect.github.com/clap-rs/clap/compare/v4.6.9...v4.6.10)\n\n##### Performance\n\n- Reduce per-argument parse overhead\n\n</details>\n\n<details>\n<summary>srijs/rust-crc32fast (crc32fast)</summary>\n\n###\n[`v1.5.6`](https://redirect.github.com/srijs/rust-crc32fast/compare/v1.5.5...v1.5.6)\n\n[Compare\nSource](https://redirect.github.com/srijs/rust-crc32fast/compare/v1.5.5...v1.5.6)\n\n</details>\n\n<details>\n<summary>hyperium/hyper (hyper)</summary>\n\n###\n[`v1.13.0`](https://redirect.github.com/hyperium/hyper/blob/HEAD/CHANGELOG.md#v1130-2026-11-23)\n\n[Compare\nSource](https://redirect.github.com/hyperium/hyper/compare/v1.12.0...v1.13.0)\n\n##### Bug Fixes\n\n- **client:** fail parked h2 request with connection error on close\n([#&#8203;4275](https://redirect.github.com/hyperium/hyper/issues/4275))\n([dea9acb5](https://redirect.github.com/hyperium/hyper/commit/dea9acb5344e0e34bb9196f5493464db68edd24a),\ncloses\n[#&#8203;4269](https://redirect.github.com/hyperium/hyper/issues/4269))\n- **http1:**\n- preserve streaming bodies when coercing HTTP/2 requests\n([#&#8203;4236](https://redirect.github.com/hyperium/hyper/issues/4236))\n([21da6a59](https://redirect.github.com/hyperium/hyper/commit/21da6a59db9a90631302e7b173c106b723b9065f))\n- prevent `SendRequest` from reporting ready while a request is pending\n([#&#8203;4247](https://redirect.github.com/hyperium/hyper/issues/4247))\n([47c725c4](https://redirect.github.com/hyperium/hyper/commit/47c725c459ede66e68ad705f7da9a901abbbdc17),\ncloses\n[#&#8203;4246](https://redirect.github.com/hyperium/hyper/issues/4246))\n- avoid adding connection-close to 101 responses\n([#&#8203;4248](https://redirect.github.com/hyperium/hyper/issues/4248))\n([ac3f9501](https://redirect.github.com/hyperium/hyper/commit/ac3f9501de373388fb9914e285134cfec2283bd8),\ncloses\n[#&#8203;4244](https://redirect.github.com/hyperium/hyper/issues/4244))\n- error when final body chunk is shorter than content-length\n([#&#8203;4270](https://redirect.github.com/hyperium/hyper/issues/4270))\n([75062064](https://redirect.github.com/hyperium/hyper/commit/750620646ba0777daa45be3d82bd1704dcf470b8))\n- drop Content-Length when a response also has Transfer-Encoding\n([#&#8203;4264](https://redirect.github.com/hyperium/hyper/issues/4264))\n([378f8479](https://redirect.github.com/hyperium/hyper/commit/378f8479b8b703d098b46de1cec9ea648f12ea69),\ncloses\n[#&#8203;4263](https://redirect.github.com/hyperium/hyper/issues/4263))\n- drain in-flight requests before dispatcher shutdown\n([#&#8203;4222](https://redirect.github.com/hyperium/hyper/issues/4222))\n([97fff93e](https://redirect.github.com/hyperium/hyper/commit/97fff93e53f9e6a993f2d6a25d50883b7b8752a7),\ncloses\n[#&#8203;4202](https://redirect.github.com/hyperium/hyper/issues/4202))\n- **http2:**\n- report zero body size hint for HEAD responses\n([#&#8203;4237](https://redirect.github.com/hyperium/hyper/issues/4237))\n([4e1c0fbb](https://redirect.github.com/hyperium/hyper/commit/4e1c0fbb9db68936c952c481321d96f536568283))\n- prevent requests from hanging during concurrent connection shutdown\nrace\n([#&#8203;4242](https://redirect.github.com/hyperium/hyper/issues/4242))\n([5634b91d](https://redirect.github.com/hyperium/hyper/commit/5634b91d607ba1b781699765b22f16fd6ec1c8b7))\n- strip all headers named in every Connection header\n([#&#8203;4271](https://redirect.github.com/hyperium/hyper/issues/4271))\n([a44e32a7](https://redirect.github.com/hyperium/hyper/commit/a44e32a7f85a1f98e34307ae17985c0bc1349a03))\n- keep connection open after rejecting CONNECT\n([#&#8203;4235](https://redirect.github.com/hyperium/hyper/issues/4235))\n([88520c3e](https://redirect.github.com/hyperium/hyper/commit/88520c3eaea391f8ba49591a84f8439998b76191))\n\n##### Features\n\n- **http2:** add an executor getter for server and client\n([#&#8203;4250](https://redirect.github.com/hyperium/hyper/issues/4250))\n([b638fc0d](https://redirect.github.com/hyperium/hyper/commit/b638fc0de351987f3eaffa2bdabd393c8679a9e8))\n\n</details>\n\n<details>\n<summary>pest-parser/pest (pest)</summary>\n\n###\n[`v2.9.7`](https://redirect.github.com/pest-parser/pest/releases/tag/v2.9.7)\n\n[Compare\nSource](https://redirect.github.com/pest-parser/pest/compare/v2.9.6...v2.9.7)\n\n#### What's Changed\n\n- ci: add gh actions lock by\n[@&#8203;tomtau](https://redirect.github.com/tomtau) in\n[#&#8203;1239](https://redirect.github.com/pest-parser/pest/pull/1239)\n- Reduce per-entry overhead of the stack guard and call-limit check by\n[@&#8203;tomtau](https://redirect.github.com/tomtau) in\n[#&#8203;1241](https://redirect.github.com/pest-parser/pest/pull/1241)\n\n**Full Changelog**:\n<https://github.com/pest-parser/pest/compare/v2.9.6...v2.9.7>\n\n#### Warning: Semantic Versioning\n\nNote that the node tag feature in 2.6.0 was a technically\nsemver-breaking change even though it is a backwards-compatible /\nnon-breaking change in the meta-grammar. There may be similar\nnon-breaking changes to the meta-grammar between minor versions in the\nfuture. These non-breaking changes, however, may translate into\nsemver-breaking changes due to the additional variants propagated from\nthe generated `Rule` enum.\n\nThis new feature caused issues in some Cargo version resolution\nsituations where Cargo mixed different versions of pest dependencies.\nFor this reason, these \"grammar non-breaking but semver-breaking\"\nchanges are now available only under the \"grammar-extras\" feature flag.\nIf you would like to use node tags (or other future grammar features),\nyou can do so by enabling this flag on the pest_derive crate in your\nCargo.toml:\n\n```\n...\npest_derive = { version = \"2.9\", features = [\"grammar-extras\"] }\n```\n\npest 2.9.3 and 2.9.4 required a `stacker` dependency which relies on a C\ncompiler toolchain; this was made optional for non-native targets and\ncan be opt-in enabled with the feature flag in those targets (see\n[native stack\nguard](https://redirect.github.com/pest-parser/pest#native-stack-guard)\nnotes in README):\n\n```\n...\npest = { version = \"2.9.5\", features = [\"stack-guard\"] }\n```\n\n</details>\n\n<details>\n<summary>rust-lang/regex (regex)</summary>\n\n###\n[`v1.13.2`](https://redirect.github.com/rust-lang/regex/blob/HEAD/CHANGELOG.md#1132-2026-11-17)\n\n[Compare\nSource](https://redirect.github.com/rust-lang/regex/compare/1.13.1...1.13.2)\n\n\\===================\nBug fixes:\n\n-\n[#&#8203;1333](https://redirect.github.com/rust-lang/regex/issues/1333):\n  Fix a glob syntax error in `package.include`.\n-\n[#&#8203;1388](https://redirect.github.com/rust-lang/regex/issues/1388),\n[#&#8203;1344](https://redirect.github.com/rust-lang/regex/issues/1344):\n  Panic in `BoundedBacktracker` when haystack length exceeds capacity.\n-\n[#&#8203;1389](https://redirect.github.com/rust-lang/regex/issues/1389):\n  Revert default pool capacity change.\n-\n[#&#8203;1394](https://redirect.github.com/rust-lang/regex/issues/1394),\n[#&#8203;1392](https://redirect.github.com/rust-lang/regex/issues/1392):\n  Allow Parser to be reused in `regex-syntax`.\n-\n[#&#8203;1395](https://redirect.github.com/rust-lang/regex/issues/1395),\n[#&#8203;1393](https://redirect.github.com/rust-lang/regex/issues/1393):\n  Make Position's Ord match Eq in `regex-syntax`.\n-\n[#&#8203;1400](https://redirect.github.com/rust-lang/regex/issues/1400):\nFix incorrect match offsets for alternations whose branches start with\nthe\n  same repetition.\n-\n[#&#8203;1415](https://redirect.github.com/rust-lang/regex/issues/1415):\n  Avoid PikeVM panic with excess capture slots.\n-\n[#&#8203;1417](https://redirect.github.com/rust-lang/regex/issues/1417):\n  The `Pattern` trait now requires `unsafe`.\n-\n[#&#8203;1419](https://redirect.github.com/rust-lang/regex/issues/1419):\n  Read the high half of a serialized `ByteSet` from the right offset.\n-\n[a1e367b](https://redirect.github.com/rust-lang/regex/commit/a1e367bbb6a51aaad2d0b23a74608c09a3a50b87):\n  Fix a bug when `WhichCaptures::None` is used.\n-\n[#&#8203;1406](https://redirect.github.com/rust-lang/regex/issues/1406):\n  Fix off-by-one error.\n\nEnhancements:\n\n-\n[80b9d14](https://redirect.github.com/rust-lang/regex/commit/80b9d14e4be9f0b703a742d11c064abce05f210b):\n  Add is_match_with to `regex-automata::meta::Regex`.\n\nPerformance:\n\n-\n[#&#8203;1352](https://redirect.github.com/rust-lang/regex/issues/1352):\n  Do codepoint range canonicalization in-place.\n\nDocumentation:\n\n-\n[#&#8203;1380](https://redirect.github.com/rust-lang/regex/issues/1380):\n  Document overflow for `Span::offset`.\n\n</details>\n\n<details>\n<summary>RustCrypto/hashes (sha2)</summary>\n\n###\n[`v0.11.2`](https://redirect.github.com/RustCrypto/hashes/compare/sha2-v0.11.1...sha2-v0.11.2)\n\n[Compare\nSource](https://redirect.github.com/RustCrypto/hashes/compare/sha2-v0.11.1...sha2-v0.11.2)\n\n</details>\n\n<details>\n<summary>toml-rs/toml (toml)</summary>\n\n###\n[`v1.2.3`](https://redirect.github.com/toml-rs/toml/compare/toml-v1.2.2...toml-v1.2.3)\n\n[Compare\nSource](https://redirect.github.com/toml-rs/toml/compare/toml-v1.2.2...toml-v1.2.3)\n\n</details>\n\n<details>\n<summary>gyscos/zstd-rs (zstd)</summary>\n\n###\n[`v0.14.5`](https://redirect.github.com/gyscos/zstd-rs/releases/tag/v0.14.5):\nzstd 0.14.5\n\n[Compare\nSource](https://redirect.github.com/gyscos/zstd-rs/compare/v0.14.4...v0.14.5)\n\n### zstd 0.14.5, zstd-safe 8.4.0, zstd-sys 2.2.0\n\nThis release bundles zstd 1.6.0, which fixes\n[CVE-2026-124851](https://www.cve.org/CVERecord?id=CVE-2026-124851) and\na\nbatch of memory-safety bugs ([upstream release\nnotes](https://redirect.github.com/facebook/zstd/releases/tag/v1.6.0)).\nUpdating is recommended. It also fixes three soundness issues in\nzstd-safe\n([#&#8203;401](https://redirect.github.com/gyscos/zstd-rs/issues/401),\n[#&#8203;415](https://redirect.github.com/gyscos/zstd-rs/issues/415),\n[#&#8203;416](https://redirect.github.com/gyscos/zstd-rs/issues/416)).\n\nWith `pkg-config`, the system's zstd library is used instead of the\nbundled\none: update it to 1.6.0 to get the upstream fixes.\n\nRust 1.64 remains supported.\n\n#### zstd-sys 2.2.0+zstd.1.6.0\n\n- Bundle zstd 1.6.0\n([#&#8203;420](https://redirect.github.com/gyscos/zstd-rs/issues/420),\nthanks [@&#8203;emschwartz](https://redirect.github.com/emschwartz)). It\nalso fixes the wasm build\n  with zstd 1.6.0.\n- zstd 1.6.0 made these part of its stable API, so they no longer need\nthe\n  `experimental` feature: `ZSTD_getFrameHeader`, `ZSTD_FrameHeader`,\n  `ZSTD_FrameType_e`, `ZSTD_createDDict_byReference`,\n`ZSTD_CCtx_loadDictionary_advanced`,\n`ZSTD_DCtx_loadDictionary_advanced`,\n  `ZSTD_dictContentType_e` and `ZSTD_dictLoadMethod_e`.\n- `experimental`: zstd 1.6.0 removed `ZSTD_copyCCtx` and\n`ZSTD_copyDCtx`, and\n  added `ZSTD_isDeterministicBuild`.\n- zstd 1.6.0 disables legacy format support by default, but the `legacy`\n  feature keeps working as before (on by default).\n\n#### zstd-safe 8.4.0\n\nNew API:\n\n- `get_frame_header()` returns a frame's header (`FrameHeader`, zstd's\nown\n  struct), or how much of the frame it needs (`FrameHeaderStatus`).\n  `get_frame_header_advanced()` takes a `FrameFormat` (`experimental`).\n- `CCtx::load_dictionary_advanced()` and\n`DCtx::load_dictionary_advanced()`\ntake a `DictContentType`. `ref_dictionary()` borrows the dictionary\ninstead\n  of copying it.\n- `DDict::create_by_reference()` no longer needs `experimental`.\n- Worker threads with owned data: `CCtx::set_cdict()`,\n`CCtx::set_prefix()`,\n  `CCtx::compress_with_cdict()`, `CCtx::compress_with_prefix()`,\n  `CDict::create_by_reference_owned()` (`experimental`), and\n  `CCtx::frame_workers()`, which tells how many workers a frame gets.\n\nFixes:\n\n- Leaking a `CCtx` in the middle of a multithreaded frame that reads a\nborrowed dictionary or prefix no longer lets the workers read it after\nthe\nborrow ends\n([#&#8203;401](https://redirect.github.com/gyscos/zstd-rs/issues/401),\n[#&#8203;411](https://redirect.github.com/gyscos/zstd-rs/issues/411)).\n- The block API no longer reads memory that an earlier one-shot call\nonly\nborrowed, or state zstd never set up\n([#&#8203;415](https://redirect.github.com/gyscos/zstd-rs/issues/415),\n[#&#8203;417](https://redirect.github.com/gyscos/zstd-rs/issues/417)).\n- `NoOp` no longer writes through a stale pointer when a `WriteBuf`'s\ncapacity changes between calls\n([#&#8203;416](https://redirect.github.com/gyscos/zstd-rs/issues/416),\n[#&#8203;417](https://redirect.github.com/gyscos/zstd-rs/issues/417)).\n- Worker tracking stays in step with zstd: in `compress2()` when the\n  destination panics, with stale pledged sizes, and with clamped\n`NbWorkers`\n([#&#8203;407](https://redirect.github.com/gyscos/zstd-rs/issues/407)).\n- One-shot calls end their session before the `WriteBuf` runs, so a\npanicking destination no longer leaves the context pointing at borrowed\nbuffers\n([#&#8203;409](https://redirect.github.com/gyscos/zstd-rs/issues/409)).\n\nBehaviour changes:\n\n- With worker threads, a streaming frame that reads borrowed data (a\nprefix\nfrom `ref_prefix()`, a `CDict` made by `create_by_reference()`, a\ndictionary\n  from `ref_dictionary()`) runs on the calling thread, and `JobSize`,\n`OverlapSizeLog` and `RSyncable` have no effect on it. `compress2()` and\n  the owned variants above keep the workers.\n- `NbWorkers` is refused (`parameter_unsupported`) without the `zstdmt`\n  feature, even when the linked zstd library has threads. `zstdmt` now\n  enables `alloc`.\n- `compress_block()` / `decompress_block()` run in block sessions of\ntheir\n  own: any other `&mut self` method ends the session, and a failed block\n  call poisons the context until a reset.\n- `WriteBuf`'s contract now says its capacity and pointer must not\nchange\n  while zstd-safe uses the buffer (they may between uses, as a `Vec`'s\n  does). Every implementation in this crate already did; check your own\n  `unsafe impl WriteBuf`.\n\n#### zstd 0.14.5\n\n- `DecoderDictionary::new()` and `try_new()` no longer need\n`experimental`.\n- `EncoderDictionary` is `Clone`, and `EncoderDictionary::from_cdict()`\nwraps\nany prepared dictionary. Encoders and compressors keep their own handle,\nso\n`with_prepared_dictionary()` only needs the dictionary's bytes to\noutlive\n  them.\n- `write::Encoder::with_prefix()` takes a prefix the encoder owns, and\n`bulk::Compressor::compress_with_prefix()` borrows one for a single\ncall:\n  both keep the worker threads.\n- Out of memory: failing to allocate a compression context now returns\nan\n  `OutOfMemory` error instead of panicking. The decoders report\n  `OutOfMemory` (they said `Other`), and so does zstd's own\n`memory_allocation` error, which no longer carries a `zstd::Error`. None\nof these errors allocate\n([#&#8203;414](https://redirect.github.com/gyscos/zstd-rs/issues/414),\nthanks [@&#8203;gleocadie](https://redirect.github.com/gleocadie), and\n[#&#8203;418](https://redirect.github.com/gyscos/zstd-rs/issues/418)).\n- `write::Encoder` no longer writes a second, empty frame when flushed\nwhile\n  a finish is being retried. Behaviour change: `write()` in that state\nreturns the \"encoder is finished\" error\n([#&#8203;404](https://redirect.github.com/gyscos/zstd-rs/issues/404)).\n- `AutoFinishEncoder` and `AutoFlushDecoder` no longer abort the process\nwhen the writer or callback panics while another panic unwinds\n([#&#8203;404](https://redirect.github.com/gyscos/zstd-rs/issues/404)).\n\n#### Upgrading with the `experimental` feature\n\nzstd-safe up to 8.2 has `CCtx::try_clone()` and `DCtx::try_clone()`\nbehind\n`experimental`, and they call the functions zstd 1.6.0 removed: with\n`experimental`, those versions no longer build against zstd-sys 2.2.0.\nUpdate to zstd-safe 8.4.0 (zstd 0.14.5), or stay on the previous\nzstd-sys\nwith `cargo update -p zstd-sys --precise 2.1.3+zstd.1.5.7`.\n\nThe same applies to the 0.13 line: zstd 0.13 picks up zstd-sys 2.2.0\n(and\nzstd 1.6.0) on `cargo update`, except with `experimental`.\n\n</details>\n\n---\n\n### Configuration\n\n📅 **Schedule**: (UTC)\n\n- Branch creation\n  - \"before 8am on Friday\"\n- Automerge\n  - At any time (no schedule defined)\n\n🚦 **Automerge**: Disabled by config. Please merge this manually once you\nare satisfied.\n\n♻ **Rebasing**: Whenever PR becomes conflicted, or you tick the\nrebase/retry checkbox.\n\n👻 **Immortal**: This PR will be recreated if closed unmerged. Get\n[config\nhelp](https://redirect.github.com/renovatebot/renovate/discussions) if\nthat's undesired.\n\n---\n\n- [ ] <!-- rebase-check -->If you want to rebase/retry this PR, check\nthis box\n\n---\n\nThis PR was generated by [Mend Renovate](https://mend.io/renovate/).\nView the [repository job\nlog](https://developer.mend.io/github/open-telemetry/otel-arrow).\n\n<!--renovate-debug:eyJjcmVhdGVkSW5WZXIiOiI0NC4yNDkuMSIsInVwZGF0ZWRJblZlciI6IjQ0LjI2Mi4xIiwidGFyZ2V0QnJhbmNoIjoibWFpbiIsImxhYmVscyI6WyJkZXBlbmRlbmNpZXMiXX0=-->\n\nCo-authored-by: renovate[bot] <29139614+renovate[bot]@users.noreply.github.com>",
          "timestamp": "2026-11-27T04:26:05Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/04c87cad179a51c4d3228576aed0165265851d9f"
        },
        "date": 1796003410029,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.99,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.85,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9979,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.08,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.8 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.66,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.7 MiB, error=0.1%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.74,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.4 MiB, error=3.9%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.77,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.8 MiB, error=0.1%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.29,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.6 MiB, error=2.5%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.88,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.2 MiB, error=0.7%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Drew Relmas",
            "username": "drewrelmas",
            "email": "drewrelmas@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "d5f73513647111ca5f04d9fabf829db00b3f2e89",
          "message": "chore(release): Avoid full lockfile generation during prepare phase (#4957)\n\n# Chore Summary\n\nPreserve third-party dependency versions during Rust release\npreparation.\n\nUpdate only workspace packages instead of regenerating the lockfile.\n\n## Related issue\n\n- Closes #4892.",
          "timestamp": "2026-11-30T16:40:49Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/d5f73513647111ca5f04d9fabf829db00b3f2e89"
        },
        "date": 1796060505362,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.98,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.82,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9987,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.35,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.8 MiB, error=3.1%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.59,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.6 MiB, error=0.1%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.32,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.2 MiB, error=0.5%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.64,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.57,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.0 MiB, error=2.0%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.78,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.1 MiB, error=0.8%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Yash Verma",
            "username": "yashdotrv",
            "email": "yashraj.dns@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "92c9008f740ad1c89a7a342d1706d157c0923186",
          "message": "feat(syslog): add TCP/UDP exporter for encoded syslog-batch passthrough (#4655)\n\n# Change summary\n\nAdds `exporter:syslog_cef` (`urn:otel:exporter:syslog_cef`) for OTAP\nDataflow under the existing `syslog-cef` feature flag. The exporter\nencodes native OTAP log payloads into the `syslog-batch` representation\nusing the codec from #4739 before transmission, and also supports direct\npassthrough forwarding of pre-encoded `syslog-batch` payloads.\n\nMessages are exported over TCP (newline or RFC 6587 octet-counted\nframing) or UDP (one message per datagram), with full batch-level\nvalidation, multi-IP DNS resolution fallback, robust shutdown draining,\nand telemetry adhering to the shared `exporter.attempted.*` boundary\ncontract.\n\n## Key Capabilities & Improvements\n\n- **Native Log Encoding & Passthrough**: Automatically resolves the\n`syslog-batch` encoding plan to encode incoming OTAP logs via\n`encode_owned`, while continuing to forward existing `syslog-batch`\npayloads directly.\n- **Transports & Framing**:\n- TCP with newline framing (`\\n`) and RFC 6587 octet-counted framing\n(`<len> <msg>`).\n- UDP forwarding with single-datagram delivery and multi-IP address\nresolution fallback.\n- Sockets reset on send errors to ensure proper DNS re-resolution on\nretry.\n- **Config & Endpoint Validation**:\n- Validates endpoints at configuration time (requires non-empty host,\nports in `1..=65535`, and trims whitespace).\n- Configurable `io_timeout` and `batch_timeout` (clocked from the start\nof `export()`).\n- **NACK Classification & Shutdown Safety**:\n- Emits `NackCause::Refused` for non-retryable client input errors\n(unsupported signals, invalid payload, framing violations) so upstream\nreceivers map them to HTTP 400 / gRPC `INVALID_ARGUMENT`.\n- Gracefully handles pipeline shutdown during in-flight sends:\nforce-drained queued batches receive retryable NACKs and refused attempt\ntelemetry rather than being dropped.\n- **Telemetry**: Records per-message `exporter.attempted.*` metrics\n(outcomes, duration, items, payload bytes) as required by the shared\nmetrics contract.\n- **Codeowners**: Added `@utpilla` alongside `@drewrelmas` in\n`metadata.yaml`.\n\n## End-to-End Demo Topology\n\nUpdated `configs/trafficgen-syslog-semconv-console.yaml` to demonstrate\nan end-to-end two-pipeline topology:\n- **Pipeline 1**: `trafficgen` (with Weaver semantic conventions) ->\n`debug_processor` -> `syslog_cef_exporter` (TCP 5140)\n- **Pipeline 2**: `syslog_cef_receiver` (TCP 5140) -> `console_exporter`\n\nEvents exiting `debug_processor` match the events received and rendered\nby `console_exporter`.\n\n## Related issue\n\n* Closes #4643\n\n## Validation\n\n- `cargo test -p otel-arrow-dfe-core-nodes --features syslog-cef --lib\n-- exporters::syslog_cef_exporter` (13/13 tests pass)\n- `cargo clippy -p otel-arrow-dfe-core-nodes --features syslog-cef -- -D\nwarnings` (clean, 0 warnings)\n- `cargo fmt --check` (clean)\n- `cargo run -p xtask -- component-inventory --check` (passes)\n- End-to-end topology verified with `df_engine`\n\n## User-facing changes\n\nAdds `exporter:syslog_cef` supporting TCP and UDP delivery of encoded\nSyslog and CEF logs, configuration via `syslog_cef_exporter/config.rs`,\nand updated release notes in\n`.chloggen/syslog-exporter-passthrough.yaml`.\n\n## Additional notes (PR size / XL)\n\nThis PR introduces a brand-new component (`exporter:syslog_cef`).\n- **Over half consists of unit tests and test fixtures** added to\nthoroughly cover edge cases (shutdown force-draining, batch timeouts,\nframing violations, and connection refusal).\n- The core production exporter code itself is self-contained in `mod.rs`\nand `config.rs`.\n\n---------\n\nCo-authored-by: Drew Relmas <drewrelmas@gmail.com>",
          "timestamp": "2026-11-30T23:03:00Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/92c9008f740ad1c89a7a342d1706d157c0923186"
        },
        "date": 1796090213735,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.91,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.81,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9924,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 13.94,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.7 MiB, error=5.6%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.64,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.5 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.51,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.2 MiB, error=3.9%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.31,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.4 MiB, error=4.3%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.99,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=26.9 MiB, error=3.9%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.2,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=39.9 MiB, error=1.7%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lalit Kumar Bhasin",
            "username": "lalitb",
            "email": "lalit_fin@yahoo.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "3a75c9026fa059583b3eb19cb2e09fe1a62f40df",
          "message": "chore(filelog): frame short ASCII lines in one scheduler step (#4970)\n\n## Summary\n\nFilelog currently returns to the scheduler between decoded characters,\neven when a complete line is already buffered. With this change,\nstandalone UTF-8 line mode emits a complete ASCII line in one scheduler\nstep when the newline falls within the first 512 bytes and the body fits\nthe configured limit. Longer lines and partial input continue through\nthe existing framer.\n\nPart of #2844 (Task 29).\n\n## Benchmarks\n\nEach run read a 128 MB cached file on one pipeline core in a Linux test\nenvironment. All builds used the #4945 runtime at `192ce6a5a`, the same\ncancellation optimization, and default batch and checkpoint settings.\nResults are medians measured through receipt of the final record at the\nsink.\n\n| Line size | Build | Process CPU | Elapsed | Records/s |\n| --- | --- | ---: | ---: | ---: |\n| 128 B | Before | 10.125 s | 14.692 s | 68,065 |\n| 128 B | This PR | 0.483 s | 4.907 s | 203,806 |\n| 1 KiB | Before | 9.725 s | 11.203 s | 11,157 |\n| 1 KiB | This PR | 10.068 s | 11.554 s | 10,819 |\n\nOn 128-byte lines, median throughput reached 2.99× the baseline and\nmedian process CPU time fell by 95.2% across three paired runs. On 1 KiB\nlines, throughput fell 3.0% and CPU rose 3.5% across six runs per build.\nFor those longer lines, the newline falls outside the 512-byte window,\nso the worker still checks fast-path eligibility on each scalar step\nwhile processing the line one character at a time. We’ll investigate\nframing longer ASCII lines in bounded chunks as part of Task 29 in\n#2844.\n\nEvery run reopened at the expected checkpoint offset of 128,000,000\nbytes.\n\n## Validation\n\nAll six focused Filelog tests and the full `cargo xtask check` passed on\nLinux.",
          "timestamp": "2026-12-01T17:30:27Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/3a75c9026fa059583b3eb19cb2e09fe1a62f40df"
        },
        "date": 1796148095526,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.91,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.81,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9973,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.01,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.7 MiB, error=2.0%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.72,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.5 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.17,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.1 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.32,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.4 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 25.86,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=26.8 MiB, error=3.7%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.18,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=39.7 MiB, error=1.1%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lalit Kumar Bhasin",
            "username": "lalitb",
            "email": "lalit_fin@yahoo.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "8f32b348c1235a684e8f00e31f5f1ce47937e44e",
          "message": "chore(engine): add opt-in delivery requirements for direct topic routes (#4949)\n\n## Summary\n\nA receiver that saves its position after an Ack can advance too early if\na topic exporter acknowledges a batch as soon as it enters the queue.\nThis PR lets a source declare two independent requirements for a\ndirectly connected topic exporter:\n\n- `SUBSCRIBER_ACK` requires `ack_propagation.mode: auto` so publications\nrequesting feedback wait for\n  the subscriber outcome.\n- `SINGLE_SUBSCRIBER` limits each publication to at most one subscriber.\nThe in-memory topic provides\n  this with balanced subscriptions in one shared consumer group.\n\nThe engine checks both requirements at pipeline build time.\n`WiringContract::topic_requirements` defaults to empty, and\n`PipelineContext::input_topic_requirements()` gives the destination the\ncombined requirements of its direct sources. A topic backend must\nexplicitly report support for single-subscriber delivery. The two\nfan-out factories use the existing `at_most_per_output(1)` constructor\nto preserve their current limit.\n\nExisting production nodes use the empty default. Filelog will opt into\nboth requirements in #4945.\n\n## Related issue\n\nPart of #4001, which tracks end-to-end Ack validation for checkpointed\nsources. This PR covers the direct `source -> topic exporter`\nconnection. On a longer route, a fan-out processor using `await_ack:\nnone` or a second topic hop with propagation disabled can still Ack\nbefore the final subscriber handles the batch.\n\n  ## Validation\n\n  Added three pipeline-build tests that verify:\n\n- A source requiring a subscriber Ack rejects a topic that acknowledges\non queue admission.\n- A source can require at most one subscriber independently of Ack\npropagation.\n- When two sources feed the same topic exporter, the exporter receives\nboth requirements.",
          "timestamp": "2026-12-01T23:39:28Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/8f32b348c1235a684e8f00e31f5f1ce47937e44e"
        },
        "date": 1796179112922,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.93,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.81,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9988,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.78,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.7 MiB, error=0.3%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.32,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.6 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.93,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.2 MiB, error=1.4%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.05,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.4 MiB, error=3.0%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.71,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=26.9 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.87,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=39.9 MiB, error=0.0%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lalit Kumar Bhasin",
            "username": "lalitb",
            "email": "lalit_fin@yahoo.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "8f32b348c1235a684e8f00e31f5f1ce47937e44e",
          "message": "chore(engine): add opt-in delivery requirements for direct topic routes (#4949)\n\n## Summary\n\nA receiver that saves its position after an Ack can advance too early if\na topic exporter acknowledges a batch as soon as it enters the queue.\nThis PR lets a source declare two independent requirements for a\ndirectly connected topic exporter:\n\n- `SUBSCRIBER_ACK` requires `ack_propagation.mode: auto` so publications\nrequesting feedback wait for\n  the subscriber outcome.\n- `SINGLE_SUBSCRIBER` limits each publication to at most one subscriber.\nThe in-memory topic provides\n  this with balanced subscriptions in one shared consumer group.\n\nThe engine checks both requirements at pipeline build time.\n`WiringContract::topic_requirements` defaults to empty, and\n`PipelineContext::input_topic_requirements()` gives the destination the\ncombined requirements of its direct sources. A topic backend must\nexplicitly report support for single-subscriber delivery. The two\nfan-out factories use the existing `at_most_per_output(1)` constructor\nto preserve their current limit.\n\nExisting production nodes use the empty default. Filelog will opt into\nboth requirements in #4945.\n\n## Related issue\n\nPart of #4001, which tracks end-to-end Ack validation for checkpointed\nsources. This PR covers the direct `source -> topic exporter`\nconnection. On a longer route, a fan-out processor using `await_ack:\nnone` or a second topic hop with propagation disabled can still Ack\nbefore the final subscriber handles the batch.\n\n  ## Validation\n\n  Added three pipeline-build tests that verify:\n\n- A source requiring a subscriber Ack rejects a topic that acknowledges\non queue admission.\n- A source can require at most one subscriber independently of Ack\npropagation.\n- When two sources feed the same topic exporter, the exporter receives\nboth requirements.",
          "timestamp": "2026-12-01T23:39:28Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/8f32b348c1235a684e8f00e31f5f1ce47937e44e"
        },
        "date": 1796233007384,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 14.04,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.81,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9919,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.04,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.9 MiB, error=5.8%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.18,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.7 MiB, error=3.2%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 18.91,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.3 MiB, error=8.6%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.64,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=0.5%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.51,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.0 MiB, error=2.0%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.11,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.0 MiB, error=0.2%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Drew Relmas",
            "username": "drewrelmas",
            "email": "drewrelmas@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "62d3e797087c83145ecb393720544c120c6a97bc",
          "message": "chore(repo): Add 5 new triagers to CONTRIBUTING.md (#4988)\n\n# Chore Summary\n\n- Closes #4987",
          "timestamp": "2026-12-02T21:54:36Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/62d3e797087c83145ecb393720544c120c6a97bc"
        },
        "date": 1796262908395,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.43,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.89,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9954,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.68,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.3 MiB, error=2.5%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 13.96,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.2 MiB, error=8.9%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.04,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=0.4%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.13,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=2.9%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.16,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.6 MiB, error=2.0%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.37,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.8 MiB, error=0.9%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Ben Du",
            "username": "bendu",
            "email": "5668844+bendu@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "d034733cc60c53bf6f03cf16a5fe95d2cf2215f7",
          "message": "feat(scraper): Support explicit event-time columns for database receivers (#4897)\n\n# Change summary\n\n> Chore PR? Open **Preview**, then [use the chore\ntemplate](?template=chore.md).\n\n<!--Replace with a brief summary of the change in this PR-->\n\nAdd `query.event_time_column` to the Oracle, PostgreSQL, and SQL Server\nreceivers for snapshots and non-timestamp scalar watermarks. The\nselected column sets OTLP event time without changing observation time,\npaging, or checkpoints.\n\n## Related issue\n\n<!--We highly recommend correlation of every PR to an issue-->\n\n* Relates to #3918\n\n## Validation\n\n<!--How did you confirm your change has the intended effect?-->\n\nFrom `rust/otap-dataflow`:\n- `cargo clippy --offline --quiet -p otel-arrow-dfe-scraper -p\notel-arrow-dfe-contrib-nodes --no-default-features --features\noracle,postgresql,sql-server --lib --tests -- -D warnings` — passed.\n- `cargo test --offline --quiet -p otel-arrow-dfe-scraper -p\notel-arrow-dfe-contrib-nodes --no-default-features --features\noracle,postgresql,sql-server --lib event_time_column` — 11 passed.\n- `cargo xtask check` — failed on an unrelated Kafka exporter test\nbecause the local Kafka build lacks Snappy support.\n\n## User-facing changes\n\n<!--\nDescribe the impact, or write `None`.\nUser-facing changes require a `.chloggen/*.yaml` entry. If no entry is\nneeded,\ninclude `chore` in the PR title. Documentation-only changes are exempt.\n-->\n\nSet `query.event_time_column` to a timestamp column or alias returned by\nthe query. Existing configurations keep their current behavior. A\nchangelog entry is included.\n\n---------\n\nCo-authored-by: Copilot App <223556219+Copilot@users.noreply.github.com>",
          "timestamp": "2026-12-03T17:22:57Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/d034733cc60c53bf6f03cf16a5fe95d2cf2215f7"
        },
        "date": 1796321287396,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.43,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.86,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9968,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.67,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.3 MiB, error=2.6%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.09,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.1 MiB, error=0.4%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.54,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=16.9 MiB, error=1.9%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.87,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.3 MiB, error=2.8%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.19,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.1 MiB, error=3.7%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.23,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.9 MiB, error=0.9%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "renovate[bot]",
            "username": "renovate[bot]",
            "email": "29139614+renovate[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "de4b0fa000ece223a1cbcaf13e1c4de16c594205",
          "message": "chore(deps): update otel/opentelemetry-collector-contrib docker tag to v0.166.0 (#5018)\n\nThis PR contains the following updates:\n\n| Package | Type | Update | Change |\n|---|---|---|---|\n|\n[otel/opentelemetry-collector-contrib](https://redirect.github.com/open-telemetry/opentelemetry-collector-releases)\n| final | minor | `0.165.0` → `0.166.0` |\n\n---\n\n### Release Notes\n\n<details>\n<summary>open-telemetry/opentelemetry-collector-releases\n(otel/opentelemetry-collector-contrib)</summary>\n\n###\n[`v0.166.0`](https://redirect.github.com/open-telemetry/opentelemetry-collector-releases/blob/HEAD/CHANGELOG.md#v01660)\n\n[Compare\nSource](https://redirect.github.com/open-telemetry/opentelemetry-collector-releases/compare/v0.165.0...v0.166.0)\n\n##### 💡 Enhancements 💡\n\n- `all`: Generate config schema for each distribution\n([#&#8203;1757](https://redirect.github.com/open-telemetry/opentelemetry-collector-releases/issues/1757))\n- `otelcol-k8s`: Add Windows binaries for 386 and arm64. Windows\ncontainer images stay amd64 only.\n([#&#8203;412](https://redirect.github.com/open-telemetry/opentelemetry-collector-releases/issues/412))\n\n</details>\n\n---\n\n### Configuration\n\n📅 **Schedule**: (UTC)\n\n- Branch creation\n  - \"before 8am on Friday\"\n- Automerge\n  - At any time (no schedule defined)\n\n🚦 **Automerge**: Disabled by config. Please merge this manually once you\nare satisfied.\n\n♻ **Rebasing**: Whenever PR becomes conflicted, or you tick the\nrebase/retry checkbox.\n\n🔕 **Ignore**: Close this PR and you won't be reminded about this update\nagain.\n\n---\n\n- [ ] <!-- rebase-check -->If you want to rebase/retry this PR, check\nthis box\n\n---\n\nThis PR was generated by [Mend Renovate](https://mend.io/renovate/).\nView the [repository job\nlog](https://developer.mend.io/github/open-telemetry/otel-arrow).\n\n<!--renovate-debug:eyJjcmVhdGVkSW5WZXIiOiI0NS4xMi4wIiwidXBkYXRlZEluVmVyIjoiNDUuMTIuMCIsInRhcmdldEJyYW5jaCI6Im1haW4iLCJsYWJlbHMiOlsiZGVwZW5kZW5jaWVzIl19-->\n\nCo-authored-by: renovate[bot] <29139614+renovate[bot]@users.noreply.github.com>",
          "timestamp": "2026-12-04T03:55:53Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/de4b0fa000ece223a1cbcaf13e1c4de16c594205"
        },
        "date": 1796360361268,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.31,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.88,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9989,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.68,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.2 MiB, error=3.3%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.09,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.1 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.25,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=16.8 MiB, error=3.5%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.42,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.3 MiB, error=0.4%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.22,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.4 MiB, error=0.5%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.52,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.4 MiB, error=0.2%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Utkarsh Umesan Pillai",
            "username": "utpilla",
            "email": "66651184+utpilla@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "31ff8bbd9365e9f0837ce3ac720bf3cd7e5e68b9",
          "message": "chore: add syslog owners to the Rust codec (#5031)\n\n# Chore Summary\n\nAllow the syslog component owners (@drewrelmas and @utpilla) to satisfy\nthe code-owner review requirement for the Rust syslog codec. Keep all\nfour existing pdata owners eligible and list the six handles\nalphabetically (case-insensitive). Ownership elsewhere and the required\napproval count are unchanged.\n\n## Related issue\n\n<!-- Link the related issue if one exists. -->\n\nFollow-up to #4903.\n\nCo-authored-by: Utkarsh Umesan Pillai <utpilla@users.noreply.github.com>\nCo-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>",
          "timestamp": "2026-12-04T19:04:05Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/31ff8bbd9365e9f0837ce3ac720bf3cd7e5e68b9"
        },
        "date": 1796414348257,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.65,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.84,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.998,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.56,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.5 MiB, error=0.5%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 14.88,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=3.0%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.8,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.6,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.4 MiB, error=1.0%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.87,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.1 MiB, error=2.7%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.23,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.6 MiB, error=0.9%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Laurent Quérel",
            "username": "lquerel",
            "email": "l.querel@f5.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f1fe383a11d7142dd6b20f2072bca329cac56f8c",
          "message": "chore(semconv): check registry drift against engine instrumentation (#4977)\n\nAdds `cargo xtask semconv-check` to CI to compare the Weaver v2 registry\nfrom #4967 with production Rust declarations. It checks events, metrics,\nmetric-set membership, and resource vs. instrumentation-scope\nattributes. Use `cargo xtask semconv-inventory` to inspect the source\ninventory as JSON.\n\nThe first run caught the host-metrics migration in #4353. This PR\nupdates the registry and its Rust metric-set mapping to match those\ndeclarations; it does not change what the engine emits.\n\n**Stack:** review this against `main` first. #4978 adds the entity map\non top.\n\n**Review guide:** Start with `Inventory::discover` (what Rust emits),\nthen `Registry::check` (what is compared), and finally the regression\ntests in `xtask/src/semconv.rs`. `semconv-codegen/metric-sets.yaml` is\nthe declarative Rust mapping, not another implementation of the checker.\n\n---------\n\nSigned-off-by: Laurent Querel <l.querel@f5.com>",
          "timestamp": "2026-12-04T23:53:08Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/f1fe383a11d7142dd6b20f2072bca329cac56f8c"
        },
        "date": 1796443234896,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.95,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.81,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9995,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.8 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.78,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.6 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.98,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.2 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.28,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=0.8%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.76,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.0 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.1,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.0 MiB, error=0.4%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Laurent Quérel",
            "username": "lquerel",
            "email": "l.querel@f5.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f1fe383a11d7142dd6b20f2072bca329cac56f8c",
          "message": "chore(semconv): check registry drift against engine instrumentation (#4977)\n\nAdds `cargo xtask semconv-check` to CI to compare the Weaver v2 registry\nfrom #4967 with production Rust declarations. It checks events, metrics,\nmetric-set membership, and resource vs. instrumentation-scope\nattributes. Use `cargo xtask semconv-inventory` to inspect the source\ninventory as JSON.\n\nThe first run caught the host-metrics migration in #4353. This PR\nupdates the registry and its Rust metric-set mapping to match those\ndeclarations; it does not change what the engine emits.\n\n**Stack:** review this against `main` first. #4978 adds the entity map\non top.\n\n**Review guide:** Start with `Inventory::discover` (what Rust emits),\nthen `Registry::check` (what is compared), and finally the regression\ntests in `xtask/src/semconv.rs`. `semconv-codegen/metric-sets.yaml` is\nthe declarative Rust mapping, not another implementation of the checker.\n\n---------\n\nSigned-off-by: Laurent Querel <l.querel@f5.com>",
          "timestamp": "2026-12-04T23:53:08Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/f1fe383a11d7142dd6b20f2072bca329cac56f8c"
        },
        "date": 1796492117382,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.67,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.85,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.996,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 13.76,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.5 MiB, error=5.6%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.07,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.4 MiB, error=2.1%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.76,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.1 MiB, error=3.8%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.39,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=4.1%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.92,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.3 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.97,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.0 MiB, error=0.1%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Laurent Quérel",
            "username": "lquerel",
            "email": "l.querel@f5.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f1fe383a11d7142dd6b20f2072bca329cac56f8c",
          "message": "chore(semconv): check registry drift against engine instrumentation (#4977)\n\nAdds `cargo xtask semconv-check` to CI to compare the Weaver v2 registry\nfrom #4967 with production Rust declarations. It checks events, metrics,\nmetric-set membership, and resource vs. instrumentation-scope\nattributes. Use `cargo xtask semconv-inventory` to inspect the source\ninventory as JSON.\n\nThe first run caught the host-metrics migration in #4353. This PR\nupdates the registry and its Rust metric-set mapping to match those\ndeclarations; it does not change what the engine emits.\n\n**Stack:** review this against `main` first. #4978 adds the entity map\non top.\n\n**Review guide:** Start with `Inventory::discover` (what Rust emits),\nthen `Registry::check` (what is compared), and finally the regression\ntests in `xtask/src/semconv.rs`. `semconv-codegen/metric-sets.yaml` is\nthe declarative Rust mapping, not another implementation of the checker.\n\n---------\n\nSigned-off-by: Laurent Querel <l.querel@f5.com>",
          "timestamp": "2026-12-04T23:53:08Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/f1fe383a11d7142dd6b20f2072bca329cac56f8c"
        },
        "date": 1796521722538,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.66,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.84,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9982,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 13.83,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.5 MiB, error=4.9%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.85,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=3.2%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.22,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=1.1%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.19,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.4 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.41,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.1 MiB, error=1.1%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.4,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.5 MiB, error=0.3%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Laurent Quérel",
            "username": "lquerel",
            "email": "l.querel@f5.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f1fe383a11d7142dd6b20f2072bca329cac56f8c",
          "message": "chore(semconv): check registry drift against engine instrumentation (#4977)\n\nAdds `cargo xtask semconv-check` to CI to compare the Weaver v2 registry\nfrom #4967 with production Rust declarations. It checks events, metrics,\nmetric-set membership, and resource vs. instrumentation-scope\nattributes. Use `cargo xtask semconv-inventory` to inspect the source\ninventory as JSON.\n\nThe first run caught the host-metrics migration in #4353. This PR\nupdates the registry and its Rust metric-set mapping to match those\ndeclarations; it does not change what the engine emits.\n\n**Stack:** review this against `main` first. #4978 adds the entity map\non top.\n\n**Review guide:** Start with `Inventory::discover` (what Rust emits),\nthen `Registry::check` (what is compared), and finally the regression\ntests in `xtask/src/semconv.rs`. `semconv-codegen/metric-sets.yaml` is\nthe declarative Rust mapping, not another implementation of the checker.\n\n---------\n\nSigned-off-by: Laurent Querel <l.querel@f5.com>",
          "timestamp": "2026-12-04T23:53:08Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/f1fe383a11d7142dd6b20f2072bca329cac56f8c"
        },
        "date": 1796578834357,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.66,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.83,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9983,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.68,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.5 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 14.84,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=3.3%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.32,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 19.99,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.3 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.56,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.0 MiB, error=1.9%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.18,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.4 MiB, error=0.5%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Laurent Quérel",
            "username": "lquerel",
            "email": "l.querel@f5.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f1fe383a11d7142dd6b20f2072bca329cac56f8c",
          "message": "chore(semconv): check registry drift against engine instrumentation (#4977)\n\nAdds `cargo xtask semconv-check` to CI to compare the Weaver v2 registry\nfrom #4967 with production Rust declarations. It checks events, metrics,\nmetric-set membership, and resource vs. instrumentation-scope\nattributes. Use `cargo xtask semconv-inventory` to inspect the source\ninventory as JSON.\n\nThe first run caught the host-metrics migration in #4353. This PR\nupdates the registry and its Rust metric-set mapping to match those\ndeclarations; it does not change what the engine emits.\n\n**Stack:** review this against `main` first. #4978 adds the entity map\non top.\n\n**Review guide:** Start with `Inventory::discover` (what Rust emits),\nthen `Registry::check` (what is compared), and finally the regression\ntests in `xtask/src/semconv.rs`. `semconv-codegen/metric-sets.yaml` is\nthe declarative Rust mapping, not another implementation of the checker.\n\n---------\n\nSigned-off-by: Laurent Querel <l.querel@f5.com>",
          "timestamp": "2026-12-04T23:53:08Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/f1fe383a11d7142dd6b20f2072bca329cac56f8c"
        },
        "date": 1796608134754,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 14.16,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.86,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9991,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.12,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.0 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.58,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.9 MiB, error=1.9%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.34,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.6 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.38,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=21.1 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.34,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=28.0 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.56,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.8 MiB, error=0.5%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Laurent Quérel",
            "username": "lquerel",
            "email": "l.querel@f5.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f1fe383a11d7142dd6b20f2072bca329cac56f8c",
          "message": "chore(semconv): check registry drift against engine instrumentation (#4977)\n\nAdds `cargo xtask semconv-check` to CI to compare the Weaver v2 registry\nfrom #4967 with production Rust declarations. It checks events, metrics,\nmetric-set membership, and resource vs. instrumentation-scope\nattributes. Use `cargo xtask semconv-inventory` to inspect the source\ninventory as JSON.\n\nThe first run caught the host-metrics migration in #4353. This PR\nupdates the registry and its Rust metric-set mapping to match those\ndeclarations; it does not change what the engine emits.\n\n**Stack:** review this against `main` first. #4978 adds the entity map\non top.\n\n**Review guide:** Start with `Inventory::discover` (what Rust emits),\nthen `Registry::check` (what is compared), and finally the regression\ntests in `xtask/src/semconv.rs`. `semconv-codegen/metric-sets.yaml` is\nthe declarative Rust mapping, not another implementation of the checker.\n\n---------\n\nSigned-off-by: Laurent Querel <l.querel@f5.com>",
          "timestamp": "2026-12-04T23:53:08Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/f1fe383a11d7142dd6b20f2072bca329cac56f8c"
        },
        "date": 1796668244392,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.69,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.85,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9988,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.16,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.5 MiB, error=4.1%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.25,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.4 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.89,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.1 MiB, error=1.1%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.09,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=1.9%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.18,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.2 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.92,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.8 MiB, error=0.3%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Laurent Quérel",
            "username": "lquerel",
            "email": "l.querel@f5.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f1fe383a11d7142dd6b20f2072bca329cac56f8c",
          "message": "chore(semconv): check registry drift against engine instrumentation (#4977)\n\nAdds `cargo xtask semconv-check` to CI to compare the Weaver v2 registry\nfrom #4967 with production Rust declarations. It checks events, metrics,\nmetric-set membership, and resource vs. instrumentation-scope\nattributes. Use `cargo xtask semconv-inventory` to inspect the source\ninventory as JSON.\n\nThe first run caught the host-metrics migration in #4353. This PR\nupdates the registry and its Rust metric-set mapping to match those\ndeclarations; it does not change what the engine emits.\n\n**Stack:** review this against `main` first. #4978 adds the entity map\non top.\n\n**Review guide:** Start with `Inventory::discover` (what Rust emits),\nthen `Registry::check` (what is compared), and finally the regression\ntests in `xtask/src/semconv.rs`. `semconv-codegen/metric-sets.yaml` is\nthe declarative Rust mapping, not another implementation of the checker.\n\n---------\n\nSigned-off-by: Laurent Querel <l.querel@f5.com>",
          "timestamp": "2026-12-04T23:53:08Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/f1fe383a11d7142dd6b20f2072bca329cac56f8c"
        },
        "date": 1796699934360,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.59,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.84,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9998,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.5,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.4 MiB, error=0.5%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.21,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=0.3%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.84,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=16.9 MiB, error=0.6%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.48,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.3 MiB, error=1.0%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.77,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.0 MiB, error=0.8%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.42,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.4 MiB, error=0.2%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "otelbot-arrow[bot]",
            "username": "otelbot-arrow[bot]",
            "email": "289780372+otelbot-arrow[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "77674d532eba90fec763c497846b98ce46f49f73",
          "message": "chore(release): Prepare Go v0.60.5 and Rust v0.69.0 (#5053)\n\n## Go v0.60.5 and Rust v0.69.0\n\nThis PR contains the automatically calculated release plan.\n\n```json\n{\n  \"schema_version\": 1,\n  \"base_sha\": \"f1fe383a11d7142dd6b20f2072bca329cac56f8c\",\n  \"branch\": \"otelbot/release-go-v0.60.5-rust-v0.69.0\",\n  \"summary\": \"Go v0.60.5 and Rust v0.69.0\",\n  \"go\": {\n    \"target\": \"go\",\n    \"has_changes\": true,\n    \"impact\": \"patch\",\n    \"entry_count\": 1,\n    \"last_tag\": \"go/v0.60.4\",\n    \"last_version\": \"0.60.4\",\n    \"next_version\": \"0.60.5\"\n  },\n  \"rust\": {\n    \"target\": \"rust\",\n    \"has_changes\": true,\n    \"impact\": \"minor\",\n    \"entry_count\": 22,\n    \"last_tag\": \"rust/otap-dataflow/v0.68.0\",\n    \"last_version\": \"0.68.0\",\n    \"next_version\": \"0.69.0\"\n  }\n}\n```\n\n## What's Changed (Go :hamster:)\n\n### :bulb: Enhancements :bulb:\n\n- `dependencies`: Upgrade various Go dependencies.\n([#4946](https://github.com/open-telemetry/otel-arrow/issues/4946),\n[#5010](https://github.com/open-telemetry/otel-arrow/issues/5010),\n[#5016](https://github.com/open-telemetry/otel-arrow/issues/5016))\n\n## What's Changed (Rust :crab:)\n\n### :stop_sign: Breaking changes :stop_sign:\n\n- `pipeline`: Host metrics receiver replaces legacy scrape counters and\ntiming with shared receiver.pulled.attempts and\nreceiver.processing.duration.\n([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))\n\n- `pipeline`: Remove the deprecated OTAP receiver `compression_method`\nsetting.\n([#4390](https://github.com/open-telemetry/otel-arrow/issues/4390))\n\n### :rocket: New components :rocket:\n\n- `pipeline`: Add an opt-in Linux Filelog receiver for a single stable\nfile and a direct destination that acknowledges delivery.\n([#2844](https://github.com/open-telemetry/otel-arrow/issues/2844))\n- `pipeline`: Add a Syslog CEF exporter that encodes and forwards syslog\nand CEF log payloads over TCP or UDP.\n([#4643](https://github.com/open-telemetry/otel-arrow/issues/4643))\n\n### :bulb: Enhancements :bulb:\n\n- `dependencies`: Upgrade various Rust dependencies.\n([#4968](https://github.com/open-telemetry/otel-arrow/issues/4968),\n[#5019](https://github.com/open-telemetry/otel-arrow/issues/5019),\n[#5020](https://github.com/open-telemetry/otel-arrow/issues/5020),\n[#5021](https://github.com/open-telemetry/otel-arrow/issues/5021),\n[#5022](https://github.com/open-telemetry/otel-arrow/issues/5022))\n- `engine`: Allow disabling the HTTP admin server with\nengine.http_admin.enabled.\n([#4981](https://github.com/open-telemetry/otel-arrow/issues/4981))\n- `observability`: Document engine metrics, events, and their entities\nin a Weaver v2 registry and validate internal events against it in CI.\n([#1613](https://github.com/open-telemetry/otel-arrow/issues/1613))\n- `observability`: Open the interactive entity map from the\nSelf-observability guide to explore events, metric sets, and attributes,\nor download the SVG for offline use.\n([#1613](https://github.com/open-telemetry/otel-arrow/issues/1613))\n- `pipeline`: Add Unix domain datagram socket (unix_datagram) transport\nsupport to the Syslog CEF exporter.\n([#4972](https://github.com/open-telemetry/otel-arrow/issues/4972))\n- `pipeline`: Allow the Geneva exporter to add identity components, such\nas Region, to each upload's identity so Geneva can scope by them.\n([#5036](https://github.com/open-telemetry/otel-arrow/issues/5036))\n- `pipeline`: Oracle, PostgreSQL, and SQL Server receivers can use a\nseparate event-time column regardless of watermark mode.\n([#3918](https://github.com/open-telemetry/otel-arrow/issues/3918))\n- `pipeline`: Decode syslog and CEF messages selected from JSON objects\nor arrays with Kafka logs encoding: syslog_in_json.\n([#4635](https://github.com/open-telemetry/otel-arrow/issues/4635))\n\n- `pipeline`: SQL receivers accept explicit login/schema context to\nreject incompatible saved progress while identifying configured database\nsources independently of checkpoint paths.\n([#4001](https://github.com/open-telemetry/otel-arrow/issues/4001))\n- `query-engine`: Add is_transport_header_string() and\ntransport_header_string_value() metadata functions for transform queries\n([#3310](https://github.com/open-telemetry/otel-arrow/issues/3310))\n\n- `query-engine`: OTTL now supports field path expressions rooted at the\nrecord name, such as set(log.severity_text, \"ERROR\")\n([#2736](https://github.com/open-telemetry/otel-arrow/issues/2736))\n\n### :toolbox: Bug fixes :toolbox:\n\n- `otap`: When the OTAP receiver cannot form a batch's context, it\nreturns an INTERNAL status with that batch's ID before closing the\nstream.\n([#4815](https://github.com/open-telemetry/otel-arrow/issues/4815))\n- `pdata`: RFC 5424 syslog decoding and encoding now keep the message\nseparate from structured data when an element ID or parameter name\ncontains `[`.\n([#4773](https://github.com/open-telemetry/otel-arrow/issues/4773),\n[#4994](https://github.com/open-telemetry/otel-arrow/issues/4994),\n[#4995](https://github.com/open-telemetry/otel-arrow/issues/4995))\n- `pipeline`: Bound SQL checkpoint cleanup work per write and retry\nstale-file removal failures without blocking committed progress.\n([#4110](https://github.com/open-telemetry/otel-arrow/issues/4110))\n- `pipeline`: SQL receiver checkpoints reject symlinks and non-regular\nfiles without blocking on Unix FIFOs or falling back to older progress.\n([#4110](https://github.com/open-telemetry/otel-arrow/issues/4110))\n- `pipeline`: Oracle query.timeout now bounds a complete query operation\ninstead of each native call.\n([#4162](https://github.com/open-telemetry/otel-arrow/issues/4162),\n[#4163](https://github.com/open-telemetry/otel-arrow/issues/4163))\n\n- `pipeline`: The batch processor no longer fails when input arrives\nduring a shutdown drain; such input stays buffered until Shutdown.\n([#4915](https://github.com/open-telemetry/otel-arrow/issues/4915))\n- `pipeline`: SQL receivers reject incomplete empty results and partial\nsnapshots before emitting records or advancing checkpoints.\n([#4291](https://github.com/open-telemetry/otel-arrow/issues/4291))\n\n\nAfter this PR merges, Push Release starts automatically and waits for\napproval from the protected `release` environment.\n\nCo-authored-by: otelbot-arrow[bot] <289780372+otelbot-arrow[bot]@users.noreply.github.com>",
          "timestamp": "2026-12-08T17:57:10Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/77674d532eba90fec763c497846b98ce46f49f73"
        },
        "date": 1796754950756,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.75,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.84,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9948,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 13.68,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.6 MiB, error=6.7%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.41,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.4 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.99,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.1 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.78,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=5.8%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.44,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.3 MiB, error=0.6%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.42,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.8 MiB, error=0.9%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Ma0x",
            "username": "MaxUaLLM",
            "email": "202429860+MaxUaLLM@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "d4e5b99d2ad4eee7893af173af01b88be0d963f5",
          "message": "chore(recordset-kql): use safe slicing in protobuf reader read_bytes (#5048)\n\n# Change summary\n\n`ProtobufReader::read_bytes` checked the length against the remaining\ninput and then sliced with `get_unchecked`. I replaced that with\n`split_at_checked`, which does the same check in safe code. Empty, valid\nand truncated fields behave as before, including how far the reader\nadvances. I also added unit tests for those three cases. The `unsafe` in\n`read_varint64` stays as is, since the issue leaves it out of scope.\n\n## Related issue\n\n* Closes #5040\n\n## Validation\n\n- `cargo test -p otel-arrow-dfe-contrib-nodes --features recordset-kql\n--lib`: 54 passed, including the 3 new `read_bytes` tests.\n- The new tests also pass against the old `unsafe` version, so behavior\nis unchanged.\n- `cargo fmt --check` and `cargo clippy --features recordset-kql --lib\n--tests -D warnings` are clean.\n\n## User-facing changes\n\nNone (internal refactor, hence `chore` in the title).\n\n<sub>Made with [GitRanks\nContribute](https://gitranks.com/contribute/pr/6b155c7931632c7c74651b96)\nand Claude Code (Opus) · Reviewed and submitted by\n@MaxUaLLM<br>Something off? [Tell us or opt out in one\nstep](https://gitranks.com/contribute/maintainers?from=6b155c7931632c7c74651b96).\nMaintainers are always in control.</sub>\n\nCo-authored-by: Joshua MacDonald <jmacd@users.noreply.github.com>",
          "timestamp": "2026-12-08T23:29:02Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/d4e5b99d2ad4eee7893af173af01b88be0d963f5"
        },
        "date": 1796780878217,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 14.37,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.78,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9971,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.26,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.2 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.76,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.9 MiB, error=1.1%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.06,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.5 MiB, error=2.5%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.59,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.6 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.81,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=26.9 MiB, error=3.4%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 38.99,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=39.4 MiB, error=1.0%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Mikel Blanchard",
            "username": "CodeBlanch",
            "email": "mblanchard@macrosssoftware.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "be13cc03620a028e5503f76270756108d0d4fff8",
          "message": "[query-engine] Columnar Engine variable scalar expression (#5057)\n\nRelates to #3554\n\n# Changes\n\n* Implements the `Variable` scalar expression\n* Use variables to complete `initialize` in `engine`\n* Refactor tests and benchmarks so there is less boilerplate",
          "timestamp": "2026-12-09T18:03:25Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/be13cc03620a028e5503f76270756108d0d4fff8"
        },
        "date": 1796842048278,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 14.22,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.82,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9971,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.78,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.0 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.17,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.9 MiB, error=4.5%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.67,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.5 MiB, error=1.1%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.4,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.7 MiB, error=3.0%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.76,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.3 MiB, error=1.7%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.96,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.3 MiB, error=0.9%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Yuxiang Jiang",
            "username": "1yuxiangJ",
            "email": "y7760794@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "6d9c7d04792554ff7926b3ec7fc2d399a3961c31",
          "message": "perf(otap-dataflow): remove mimalloc debug feature (#5079)\n\n# Change summary\n\nRemove the `debug` feature from the `mimalloc` workspace dependency in\n`rust/otap-dataflow/Cargo.toml` so production builds using `mimalloc` do\nnot incur debug overhead.\n\n## Related issue\n\n* Closes #5076\n\n## Validation\n\n* Verified no other `Cargo.toml` or source file in the repository relies\non `mimalloc`'s `debug` feature (`src/main.rs` only wires\n`mimalloc::MiMalloc` as the global allocator).\n* Ran `python3 ./tools/sanitycheck.py` and `cargo metadata --locked\n--no-deps --manifest-path rust/otap-dataflow/Cargo.toml`.\n\n## User-facing changes\n\nAdded a changelog entry at\n`rust/otap-dataflow/.chloggen/remove-mimalloc-debug-feature.yaml` noting\nthe removal of the `debug` feature from `mimalloc`.\n\n---------\n\nSigned-off-by: Yuxiang Jiang <286394628+1yuxiangJ@users.noreply.github.com>\nCo-authored-by: Yuxiang Jiang <286394628+1yuxiangJ@users.noreply.github.com>\nCo-authored-by: Joshua MacDonald <jmacd@users.noreply.github.com>",
          "timestamp": "2026-12-09T23:21:59Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/6d9c7d04792554ff7926b3ec7fc2d399a3961c31"
        },
        "date": 1796872015333,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.93,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.83,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9982,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.11,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.8 MiB, error=4.7%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.74,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.6 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.85,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.3 MiB, error=3.3%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.74,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.6 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.04,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.3 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.64,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.6 MiB, error=0.0%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Yuxiang Jiang",
            "username": "1yuxiangJ",
            "email": "y7760794@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "6d9c7d04792554ff7926b3ec7fc2d399a3961c31",
          "message": "perf(otap-dataflow): remove mimalloc debug feature (#5079)\n\n# Change summary\n\nRemove the `debug` feature from the `mimalloc` workspace dependency in\n`rust/otap-dataflow/Cargo.toml` so production builds using `mimalloc` do\nnot incur debug overhead.\n\n## Related issue\n\n* Closes #5076\n\n## Validation\n\n* Verified no other `Cargo.toml` or source file in the repository relies\non `mimalloc`'s `debug` feature (`src/main.rs` only wires\n`mimalloc::MiMalloc` as the global allocator).\n* Ran `python3 ./tools/sanitycheck.py` and `cargo metadata --locked\n--no-deps --manifest-path rust/otap-dataflow/Cargo.toml`.\n\n## User-facing changes\n\nAdded a changelog entry at\n`rust/otap-dataflow/.chloggen/remove-mimalloc-debug-feature.yaml` noting\nthe removal of the `debug` feature from `mimalloc`.\n\n---------\n\nSigned-off-by: Yuxiang Jiang <286394628+1yuxiangJ@users.noreply.github.com>\nCo-authored-by: Yuxiang Jiang <286394628+1yuxiangJ@users.noreply.github.com>\nCo-authored-by: Joshua MacDonald <jmacd@users.noreply.github.com>",
          "timestamp": "2026-12-09T23:21:59Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/6d9c7d04792554ff7926b3ec7fc2d399a3961c31"
        },
        "date": 1796928302805,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.81,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.84,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9993,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.39,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.7 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.54,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.5 MiB, error=0.3%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.64,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.2 MiB, error=2.7%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.37,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=0.8%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.11,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.3 MiB, error=0.5%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.76,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.7 MiB, error=0.2%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lalit Kumar Bhasin",
            "username": "lalitb",
            "email": "lalit_fin@yahoo.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "89c861b29f4a1e2be7d4abe2af50e9b313f2aef5",
          "message": "perf(filelog): process UTF-8 lines in bounded chunks (#5052)\n\n## Change summary\n\nImprove the performance of the experimental Linux Filelog receiver when\nprocessing long ASCII lines and non-ASCII UTF-8 input.\n\nPreviously, only complete ASCII lines up to 512 bytes were processed in\nbulk. Longer lines and non-ASCII input fell back to per-character\ndecoding, significantly increasing CPU usage.\n\nThis change processes valid UTF-8 input in bounded chunks of up to 4\nKiB, while preserving scheduling fairness, malformed-input handling,\nsource-byte offsets, and checkpoint semantics.\n\nNo configuration changes are required.\n\n## Related issue\n\nCloses #5049.\nPart of #2844.\n\n## Performance\n\nLinux release benchmarks against `main` (`f1fe383a1`), using default\nreceiver settings and identical checkpoint durability. Results are\nmedians of five paired runs.\n\n| Input | CPU reduction | Before (records/s) | After (records/s) |\n|---|---:|---:|---:|\n| 128 B ASCII | 2.1% | 263,000 | 261,200 |\n| 128 B UTF-8 | 95.3% | 70,800 | 258,500 |\n| 512 B ASCII | 20.8% | 241,300 | 251,300 |\n| 513 B ASCII | 98.6% | 22,400 | 252,100 |\n| 1 KiB ASCII | 99.2% | 11,600 | 236,900 |\n| 1 KiB UTF-8 | 99.1% | 11,500 | 230,300 |\n| 4 KiB UTF-8 JSON | 99.4% | 3,000 | 159,600 |\n\nThe previous performance drop at 513 bytes is eliminated. Short ASCII\nthroughput remains comparable.\n\nAll 90 receiver benchmark runs verified record contents, ordering, and\nfinal checkpoint offsets.\n\nSustained malformed input remains close to baseline CPU cost. With\nlarger batch settings, peak RSS increased from approximately 30 MiB to\n44 MiB on long-line workloads. Configured memory bounds remain\nunchanged.\n\n## Validation\n\nPassed on Linux:\n\n- Compilation and Clippy with `experimental-filelog` enabled.\n- Core library tests (1,936 passed, 5 ignored).\n- Filelog framing and allocation regression tests.\n- Compatibility testing with the multi-file changes in #5037.\n\n## User-facing changes\n\nLower CPU usage and higher throughput for long ASCII and valid UTF-8 log\nlines. Multiline processing is unchanged.\n\n---------\n\nCo-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>\nCopilot-Session: f9b57db3-d08f-4771-a422-506b1a49f7fb",
          "timestamp": "2026-12-10T23:55:39Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/89c861b29f4a1e2be7d4abe2af50e9b313f2aef5"
        },
        "date": 1796953910423,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.46,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.84,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9963,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 13.9,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.3 MiB, error=2.9%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 14.82,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.2 MiB, error=2.2%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.65,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=16.8 MiB, error=4.6%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 19.71,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.2 MiB, error=2.6%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.74,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.0 MiB, error=2.8%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.18,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.5 MiB, error=0.8%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "David Ashpole",
            "username": "dashpole",
            "email": "dashpole@google.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "9f0fe748c27eb0c6a66713581233f9d8af8e34ae",
          "message": "chore(policy-engine): add OTAP Arrow accessors, CBOR reader, and columnar predicate kernels (#5028)\n\n## Summary\n\nPart of #4726 (PR 3 of 6 split from #4795, following #4928 and #4984).\n\nI added the OTAP Arrow inspection helpers, zero-copy streaming RFC 8949\nCBOR reader, and columnar predicate evaluation kernels to\n`otel-arrow-dfe-policy-engine`:\n\n- **OTAP Arrow accessors & CBOR reader (`src/otap_ops.rs`)**:\n- `ExtractedValue` with typed scalar equality and substring/element\ncontainment matching `policy.md` semantics (`NaN != NaN`, exact\n`i64`/`f64` cross-comparison).\n- Zero-copy streaming RFC 8949 CBOR cursor (`decode_cbor_value`,\n`extract_cbor_path`, `extract_cbor_path_status`,\n`visit_cbor_path_status`, `cbor_item_depth`,\n`is_valid_single_cbor_item`, `parse_cbor_map_entries`) supporting\ndefinite and indefinite containers/strings/bytes, binary16/32/64 floats,\n`MAX_CBOR_DEPTH` bounds, upfront container-count validation, and\ndistinguishing CBOR `null` (`0xf6`) from absent keys.\n- `LogsBatchView` (with lazy `log.id -> row_idx` indexing),\n`ParentIdColumn`, `extract_anyval`, and `filter_otap_logs_by_bitmap`\nover `otel-arrow-dfe-pdata` (reusing\n`pdata::arrays::{MaybeDictArrayAccessor, ByteArrayAccessor}` with added\n`dict_values`, `dict_len`, `valid_dict_idx`, `valid_dict_entry`, and\n`as_array` helpers).\n- **Columnar predicate kernels (`src/columnar.rs`)**:\n- Exact `Int64CmpOp` / `Int32CmpOp` predicate reduction preserving `>\n2^53` integer precision and IEEE-754 `NaN` / `-0.0` semantics.\n- `arrow_ord::cmp` SIMD kernels and validity-bitmap helpers for\n`AnyValue` (`Int`, `Double`, `Bool`, `Bytes`, `Str`, `type_mask`,\n`logs.body` `Exists`), root string `Exists`, `SeverityNumber` (`0`\ntreated as absent), and fixed-size `TraceId` / `SpanId` columns.\n- **Bitset helpers (`src/bitset.rs`)**:\n- Made `DenseBitset::word_at` `pub(crate)` for word-wise mask iteration\nand added `DenseBitset::count_ones_prefix` for prefix-exact row count\nchecks in `filter_otap_logs_by_bitmap`.\n- **Dependencies**:\n- Promoted already-locked `arrow-ord = \"59.3\"` to\n`[workspace.dependencies]` and kept granular Arrow dependencies\n(`arrow-array`, `arrow-buffer`, `arrow-ord`, `arrow-schema`) without\ndepending directly on the umbrella `arrow` crate; added `ciborium` under\n`[dev-dependencies]`. No new third-party crates were added to\n`Cargo.lock`.\n- **Tests (`src/tests/otap_ops.rs`, `src/tests/columnar.rs`,\n`src/tests/helpers.rs`)**:\n- Added direct unit tests covering CBOR streaming/validation, Arrow\ndictionary/null/out-of-bounds accessors, `LogsBatchView`,\n`filter_otap_logs_by_bitmap`, exhaustive `Int64CmpOp`/`Int32CmpOp`\nparity, IEEE-754 `-0.0`/`NaN` checks, `FixedSizeBinary(0)` and width\nmismatches, sliced `Float64Array` offsets, `SeverityNumber`,\n`TraceId`/`SpanId`, and `AnyValue` kernels.\n\nModules remain crate-internal (`mod otap_ops;`, `mod columnar;`) with\ntemporary `#![allow(dead_code)]` until PRs 4-5 wire up policy\ncompilation, filter orchestration, and log transforms.\n\n## Testing\n\n- `cargo test --locked -p otel-arrow-dfe-policy-engine --lib` (28\npassed, 0 failed)\n- `clippy-driver` (`-D warnings --all-targets`) on\n`otel-arrow-dfe-policy-engine` (0 warnings)\n- `rustfmt --edition 2024 --check` on all added/modified Rust files\n- `python3 tools/sanitycheck.py` (passed)",
          "timestamp": "2026-12-11T16:02:00Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/9f0fe748c27eb0c6a66713581233f9d8af8e34ae"
        },
        "date": 1797012250438,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.64,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.84,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9997,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.41,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.5 MiB, error=0.5%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.2,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=0.8%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.31,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=1.7%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.24,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.4 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.2,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.1 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.6,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.6 MiB, error=0.1%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Aaron Marten",
            "username": "AaronRM",
            "email": "AaronRM@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "cbe0dde890ee9b3c9a49e624f8b85517da070d0c",
          "message": "feat(wasm-host): enhance WASM processor to support multiple outputs with bounded delivery tracking (#4778)\n\n# Change summary\n\n- Allow WASM processors to return zero or more outputs routed to default\nor named ports.\n- Add connected-port discovery and shallow pdata cloning for\nguest-driven fanout.\n- Bound output counts and in-flight inputs, preserve downstream\nbackpressure, and aggregate child completions into one upstream\nAck/Nack.\n- Preserve original input for requested recovery and add fanout-aware\ntelemetry and integration coverage.\n\n## Related issue\n\n* Related to #2973.\n\n## Validation\n\nAdded tests covering:\n\n- Real WASM guests returning zero, one, or multiple outputs, including\nnamed/default routing, repeated destinations, and output-limit\nenforcement.\n- Port discovery reflecting actual connections and configured limits,\nwith distinct unavailable/throttled errors.\n- Out-of-order downstream completions producing exactly one upstream\nAck/Nack with correct retry classification, and reopening admission only\nafter all children settle.\n- Channel backpressure, partial dispatch failures, invalid destinations,\nresource ownership violations, and cancellation cleanup.\n- Shallow cloning with independent filtering, metadata preservation, and\nrecovery of original encoded input.\n- Fanout-aware node/flow telemetry, including emitted versus\nguest-produced rows and upstream compute time counted once.\n\n## User-facing changes\n\nExperimental WASM plugins can discover connected ports and return\nmultiple outputs. Host configuration adds `max_outputs_per_call`\n(default 64) and `max_inflight_inputs` (default 128).\n\nThe host acknowledges an input after all outputs succeed. All-transient\nfailures produce a retryable Nack; mixed success/failure or any\npermanent failure produces a permanent Nack.\n\nThe WIT package is `0.2.0`; existing plugins require source updates and\nrebuilding against the matching SDK. The wasm feature remains\nexperimental and disabled by default.\n\nChangelog entry:\n`rust/otap-dataflow/.chloggen/wasm-processor-multiple-outputs.yaml`.",
          "timestamp": "2026-12-12T00:53:42Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/cbe0dde890ee9b3c9a49e624f8b85517da070d0c"
        },
        "date": 1797040061389,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.58,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.84,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9996,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.17,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.4 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.43,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=1.1%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.2,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=16.9 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.12,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.3 MiB, error=1.0%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.09,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.1 MiB, error=0.1%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.53,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.5 MiB, error=0.0%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Aaron Marten",
            "username": "AaronRM",
            "email": "AaronRM@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "cbe0dde890ee9b3c9a49e624f8b85517da070d0c",
          "message": "feat(wasm-host): enhance WASM processor to support multiple outputs with bounded delivery tracking (#4778)\n\n# Change summary\n\n- Allow WASM processors to return zero or more outputs routed to default\nor named ports.\n- Add connected-port discovery and shallow pdata cloning for\nguest-driven fanout.\n- Bound output counts and in-flight inputs, preserve downstream\nbackpressure, and aggregate child completions into one upstream\nAck/Nack.\n- Preserve original input for requested recovery and add fanout-aware\ntelemetry and integration coverage.\n\n## Related issue\n\n* Related to #2973.\n\n## Validation\n\nAdded tests covering:\n\n- Real WASM guests returning zero, one, or multiple outputs, including\nnamed/default routing, repeated destinations, and output-limit\nenforcement.\n- Port discovery reflecting actual connections and configured limits,\nwith distinct unavailable/throttled errors.\n- Out-of-order downstream completions producing exactly one upstream\nAck/Nack with correct retry classification, and reopening admission only\nafter all children settle.\n- Channel backpressure, partial dispatch failures, invalid destinations,\nresource ownership violations, and cancellation cleanup.\n- Shallow cloning with independent filtering, metadata preservation, and\nrecovery of original encoded input.\n- Fanout-aware node/flow telemetry, including emitted versus\nguest-produced rows and upstream compute time counted once.\n\n## User-facing changes\n\nExperimental WASM plugins can discover connected ports and return\nmultiple outputs. Host configuration adds `max_outputs_per_call`\n(default 64) and `max_inflight_inputs` (default 128).\n\nThe host acknowledges an input after all outputs succeed. All-transient\nfailures produce a retryable Nack; mixed success/failure or any\npermanent failure produces a permanent Nack.\n\nThe WIT package is `0.2.0`; existing plugins require source updates and\nrebuilding against the matching SDK. The wasm feature remains\nexperimental and disabled by default.\n\nChangelog entry:\n`rust/otap-dataflow/.chloggen/wasm-processor-multiple-outputs.yaml`.",
          "timestamp": "2026-12-12T00:53:42Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/cbe0dde890ee9b3c9a49e624f8b85517da070d0c"
        },
        "date": 1797096748268,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.52,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.88,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9996,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.35,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.4 MiB, error=0.3%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.53,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.76,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=1.7%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.45,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.6 MiB, error=0.5%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.84,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.6 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.57,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.7 MiB, error=0.2%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Aaron Marten",
            "username": "AaronRM",
            "email": "AaronRM@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "cbe0dde890ee9b3c9a49e624f8b85517da070d0c",
          "message": "feat(wasm-host): enhance WASM processor to support multiple outputs with bounded delivery tracking (#4778)\n\n# Change summary\n\n- Allow WASM processors to return zero or more outputs routed to default\nor named ports.\n- Add connected-port discovery and shallow pdata cloning for\nguest-driven fanout.\n- Bound output counts and in-flight inputs, preserve downstream\nbackpressure, and aggregate child completions into one upstream\nAck/Nack.\n- Preserve original input for requested recovery and add fanout-aware\ntelemetry and integration coverage.\n\n## Related issue\n\n* Related to #2973.\n\n## Validation\n\nAdded tests covering:\n\n- Real WASM guests returning zero, one, or multiple outputs, including\nnamed/default routing, repeated destinations, and output-limit\nenforcement.\n- Port discovery reflecting actual connections and configured limits,\nwith distinct unavailable/throttled errors.\n- Out-of-order downstream completions producing exactly one upstream\nAck/Nack with correct retry classification, and reopening admission only\nafter all children settle.\n- Channel backpressure, partial dispatch failures, invalid destinations,\nresource ownership violations, and cancellation cleanup.\n- Shallow cloning with independent filtering, metadata preservation, and\nrecovery of original encoded input.\n- Fanout-aware node/flow telemetry, including emitted versus\nguest-produced rows and upstream compute time counted once.\n\n## User-facing changes\n\nExperimental WASM plugins can discover connected ports and return\nmultiple outputs. Host configuration adds `max_outputs_per_call`\n(default 64) and `max_inflight_inputs` (default 128).\n\nThe host acknowledges an input after all outputs succeed. All-transient\nfailures produce a retryable Nack; mixed success/failure or any\npermanent failure produces a permanent Nack.\n\nThe WIT package is `0.2.0`; existing plugins require source updates and\nrebuilding against the matching SDK. The wasm feature remains\nexperimental and disabled by default.\n\nChangelog entry:\n`rust/otap-dataflow/.chloggen/wasm-processor-multiple-outputs.yaml`.",
          "timestamp": "2026-12-12T00:53:42Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/cbe0dde890ee9b3c9a49e624f8b85517da070d0c"
        },
        "date": 1797126635698,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 14.27,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.83,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9988,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.28,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.1 MiB, error=1.2%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.95,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.9 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.45,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.6 MiB, error=0.8%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.18,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.9 MiB, error=1.4%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.89,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.5 MiB, error=2.3%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.98,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.7 MiB, error=0.6%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Aaron Marten",
            "username": "AaronRM",
            "email": "AaronRM@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "cbe0dde890ee9b3c9a49e624f8b85517da070d0c",
          "message": "feat(wasm-host): enhance WASM processor to support multiple outputs with bounded delivery tracking (#4778)\n\n# Change summary\n\n- Allow WASM processors to return zero or more outputs routed to default\nor named ports.\n- Add connected-port discovery and shallow pdata cloning for\nguest-driven fanout.\n- Bound output counts and in-flight inputs, preserve downstream\nbackpressure, and aggregate child completions into one upstream\nAck/Nack.\n- Preserve original input for requested recovery and add fanout-aware\ntelemetry and integration coverage.\n\n## Related issue\n\n* Related to #2973.\n\n## Validation\n\nAdded tests covering:\n\n- Real WASM guests returning zero, one, or multiple outputs, including\nnamed/default routing, repeated destinations, and output-limit\nenforcement.\n- Port discovery reflecting actual connections and configured limits,\nwith distinct unavailable/throttled errors.\n- Out-of-order downstream completions producing exactly one upstream\nAck/Nack with correct retry classification, and reopening admission only\nafter all children settle.\n- Channel backpressure, partial dispatch failures, invalid destinations,\nresource ownership violations, and cancellation cleanup.\n- Shallow cloning with independent filtering, metadata preservation, and\nrecovery of original encoded input.\n- Fanout-aware node/flow telemetry, including emitted versus\nguest-produced rows and upstream compute time counted once.\n\n## User-facing changes\n\nExperimental WASM plugins can discover connected ports and return\nmultiple outputs. Host configuration adds `max_outputs_per_call`\n(default 64) and `max_inflight_inputs` (default 128).\n\nThe host acknowledges an input after all outputs succeed. All-transient\nfailures produce a retryable Nack; mixed success/failure or any\npermanent failure produces a permanent Nack.\n\nThe WIT package is `0.2.0`; existing plugins require source updates and\nrebuilding against the matching SDK. The wasm feature remains\nexperimental and disabled by default.\n\nChangelog entry:\n`rust/otap-dataflow/.chloggen/wasm-processor-multiple-outputs.yaml`.",
          "timestamp": "2026-12-12T00:53:42Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/cbe0dde890ee9b3c9a49e624f8b85517da070d0c"
        },
        "date": 1797190510730,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.79,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.85,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9968,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.11,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.6 MiB, error=3.2%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 14.56,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.5 MiB, error=6.3%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.7,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.2 MiB, error=2.9%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.82,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.6 MiB, error=1.2%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.88,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.4 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.08,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.9 MiB, error=0.4%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Aaron Marten",
            "username": "AaronRM",
            "email": "AaronRM@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "cbe0dde890ee9b3c9a49e624f8b85517da070d0c",
          "message": "feat(wasm-host): enhance WASM processor to support multiple outputs with bounded delivery tracking (#4778)\n\n# Change summary\n\n- Allow WASM processors to return zero or more outputs routed to default\nor named ports.\n- Add connected-port discovery and shallow pdata cloning for\nguest-driven fanout.\n- Bound output counts and in-flight inputs, preserve downstream\nbackpressure, and aggregate child completions into one upstream\nAck/Nack.\n- Preserve original input for requested recovery and add fanout-aware\ntelemetry and integration coverage.\n\n## Related issue\n\n* Related to #2973.\n\n## Validation\n\nAdded tests covering:\n\n- Real WASM guests returning zero, one, or multiple outputs, including\nnamed/default routing, repeated destinations, and output-limit\nenforcement.\n- Port discovery reflecting actual connections and configured limits,\nwith distinct unavailable/throttled errors.\n- Out-of-order downstream completions producing exactly one upstream\nAck/Nack with correct retry classification, and reopening admission only\nafter all children settle.\n- Channel backpressure, partial dispatch failures, invalid destinations,\nresource ownership violations, and cancellation cleanup.\n- Shallow cloning with independent filtering, metadata preservation, and\nrecovery of original encoded input.\n- Fanout-aware node/flow telemetry, including emitted versus\nguest-produced rows and upstream compute time counted once.\n\n## User-facing changes\n\nExperimental WASM plugins can discover connected ports and return\nmultiple outputs. Host configuration adds `max_outputs_per_call`\n(default 64) and `max_inflight_inputs` (default 128).\n\nThe host acknowledges an input after all outputs succeed. All-transient\nfailures produce a retryable Nack; mixed success/failure or any\npermanent failure produces a permanent Nack.\n\nThe WIT package is `0.2.0`; existing plugins require source updates and\nrebuilding against the matching SDK. The wasm feature remains\nexperimental and disabled by default.\n\nChangelog entry:\n`rust/otap-dataflow/.chloggen/wasm-processor-multiple-outputs.yaml`.",
          "timestamp": "2026-12-12T00:53:42Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/cbe0dde890ee9b3c9a49e624f8b85517da070d0c"
        },
        "date": 1797213027106,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.56,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.86,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9977,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.08,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.4 MiB, error=2.4%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 14.92,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=2.4%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.99,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=0.1%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.86,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=1.9%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.1,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.3 MiB, error=2.7%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.68,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.1 MiB, error=1.1%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Aaron Marten",
            "username": "AaronRM",
            "email": "AaronRM@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "cbe0dde890ee9b3c9a49e624f8b85517da070d0c",
          "message": "feat(wasm-host): enhance WASM processor to support multiple outputs with bounded delivery tracking (#4778)\n\n# Change summary\n\n- Allow WASM processors to return zero or more outputs routed to default\nor named ports.\n- Add connected-port discovery and shallow pdata cloning for\nguest-driven fanout.\n- Bound output counts and in-flight inputs, preserve downstream\nbackpressure, and aggregate child completions into one upstream\nAck/Nack.\n- Preserve original input for requested recovery and add fanout-aware\ntelemetry and integration coverage.\n\n## Related issue\n\n* Related to #2973.\n\n## Validation\n\nAdded tests covering:\n\n- Real WASM guests returning zero, one, or multiple outputs, including\nnamed/default routing, repeated destinations, and output-limit\nenforcement.\n- Port discovery reflecting actual connections and configured limits,\nwith distinct unavailable/throttled errors.\n- Out-of-order downstream completions producing exactly one upstream\nAck/Nack with correct retry classification, and reopening admission only\nafter all children settle.\n- Channel backpressure, partial dispatch failures, invalid destinations,\nresource ownership violations, and cancellation cleanup.\n- Shallow cloning with independent filtering, metadata preservation, and\nrecovery of original encoded input.\n- Fanout-aware node/flow telemetry, including emitted versus\nguest-produced rows and upstream compute time counted once.\n\n## User-facing changes\n\nExperimental WASM plugins can discover connected ports and return\nmultiple outputs. Host configuration adds `max_outputs_per_call`\n(default 64) and `max_inflight_inputs` (default 128).\n\nThe host acknowledges an input after all outputs succeed. All-transient\nfailures produce a retryable Nack; mixed success/failure or any\npermanent failure produces a permanent Nack.\n\nThe WIT package is `0.2.0`; existing plugins require source updates and\nrebuilding against the matching SDK. The wasm feature remains\nexperimental and disabled by default.\n\nChangelog entry:\n`rust/otap-dataflow/.chloggen/wasm-processor-multiple-outputs.yaml`.",
          "timestamp": "2026-12-12T00:53:42Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/cbe0dde890ee9b3c9a49e624f8b85517da070d0c"
        },
        "date": 1797270067060,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.64,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.81,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9989,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 13.88,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.5 MiB, error=4.1%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.49,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.09,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=16.9 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.33,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.1 MiB, error=1.1%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.5,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=26.5 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.39,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=39.4 MiB, error=0.1%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "albertlockett",
            "username": "albertlockett",
            "email": "a.lockett@f5.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "a8317eec064c0b7f93e288c151fbe0fb4f918901",
          "message": "feat(transform): support OTTL metric_statements for metrics (#5128)\n\n# Change summary\n\nThe transform processor's OTTL frontend accepted only log_statements and\ntrace_statements. Add metric_statements so OTTL set(...) statements can\ntransform metrics.\n\nBasic support only. Additional kinds of statements and metric datapoint\naccess not yet supported (left for future PRs).\n\n<!--Replace with a brief summary of the change in this PR-->\n\n## Related issue\n\n<!--We highly recommend correlation of every PR to an issue-->\n\n* Relates to #2736 \n\n## Validation\n\nunit test\n\n<!--How did you confirm your change has the intended effect?-->\n\n## User-facing changes\n\nyes transform processor change\n\n<!--\nDescribe the impact, or write `None`.\nUser-facing changes require a `.chloggen/*.yaml` entry. If no entry is\nneeded,\ninclude `chore` in the PR title. Documentation-only changes are exempt.\n-->",
          "timestamp": "2026-12-14T23:56:22Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/a8317eec064c0b7f93e288c151fbe0fb4f918901"
        },
        "date": 1797299938639,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.78,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.85,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.998,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.87,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.6 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.24,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.5 MiB, error=1.7%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.34,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.2 MiB, error=0.8%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.01,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.6 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.66,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.5 MiB, error=3.0%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.42,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.1 MiB, error=0.7%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Ben Du",
            "username": "bendu",
            "email": "5668844+bendu@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "afff3c820f8f943b8938de595682d1eaefff000e",
          "message": "fix(sql): resume catch-up sooner after temporary backpressure (#5093)\n\n# Change summary\n\nResume SQL catch-up after a brief output queue stall using a cooldown of\n`min(interval, 1s)`, rather than the full polling interval. Recovery\nwaits for successful send, ACK, and checkpoint completion and preserves\nthe current cycle's page/time budgets.\n\n## Related issue\n\nAddresses the non-blocking feedback on #4161:\n\nhttps://github.com/open-telemetry/otel-arrow/pull/4161#discussion_r4122594792\n\n## Validation\n\n90 controller tests passed, including seven recovery regressions.\nCompile, Clippy, formatting, and documentation checks passed.\n\n## User-facing changes\n\nLess backlog delay after temporary output backpressure; no new\nconfiguration. Hard memory pressure, exhausted budgets, snapshots, and\nsingle-page cycles retain the full interval.\n\nChangelog: `sql-backpressure-recovery.yaml`.\n\n---------\n\nCo-authored-by: Copilot App <223556219+Copilot@users.noreply.github.com>\nCo-authored-by: Tina Tan <43687093+athomas9195@users.noreply.github.com>",
          "timestamp": "2026-12-15T16:05:42Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/afff3c820f8f943b8938de595682d1eaefff000e"
        },
        "date": 1797356053068,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.29,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.86,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9991,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.21,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.1 MiB, error=0.5%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 14.98,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.0 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.08,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=16.7 MiB, error=2.1%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.02,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.2 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.52,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.0 MiB, error=1.9%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.8 MiB, error=0.6%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Ben Du",
            "username": "bendu",
            "email": "5668844+bendu@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "27cda93fa7bc245a67f5a2ec46615d59fe32b5c1",
          "message": "chore: reuse Linux partition for checkpoint mount qualification (#5096)\n\n# Chore Summary\n\n<!-- Briefly describe the maintenance work in this PR. -->\n\nReject root helper invocation and reuse Linux partition 1's extracted\nnextest artifacts for required mount qualification. Preserve ordinary\ntest coverage and fail-closed gating; update invocation docs.\n\n## Related issue\n\n<!-- Link the related issue if one exists. -->\n\nFollow-ups to #5075.\n\nCo-authored-by: Copilot App <223556219+Copilot@users.noreply.github.com>",
          "timestamp": "2026-12-15T22:28:58Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/27cda93fa7bc245a67f5a2ec46615d59fe32b5c1"
        },
        "date": 1797385602174,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.65,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.88,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9994,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.94,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.5 MiB, error=2.8%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.41,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.4 MiB, error=0.0%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.06,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.2 MiB, error=0.6%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.37,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.7 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.55,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.7 MiB, error=0.6%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.95,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.8 MiB, error=0.4%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "David Ashpole",
            "username": "dashpole",
            "email": "dashpole@google.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "d2dd1e587d514004d2d9cfd5c44c9450177c3ed6",
          "message": "feat(pdata): add shared streaming CBOR cursor and reuse in OTAP views and policy-engine (#5047)\n\n# Change summary\n\nThis PR extracts a zero-copy streaming RFC 8949 CBOR cursor into\n`otel_arrow_dfe_pdata::cbor` (`crates/pdata/src/cbor.rs`) and reuses it\nfrom both `pdata`'s OTAP CBOR views\n(`crates/pdata/src/views/otap/common.rs`) and\n`otel-arrow-dfe-policy-engine` (`crates/policy-engine/src/otap_ops.rs`),\nremoving `policy-engine`'s private cursor copy:\n\n- Adds `CborCursor`, `CborArg`, `CborSimple`, `CborReadError`,\n`decode_f16`, `item_depth`, `DEFAULT_MAX_DEPTH`, and RFC 8949\nmajor-type/marker constants in `crates/pdata/src/cbor.rs`.\n- Supports configurable nesting depth (`CborCursor::with_max_depth`,\ndefaulting to `128` for OTAP views while letting `policy-engine` keep\n`64`), definite and indefinite strings/bytes/arrays/maps, per-chunk\nUTF-8 validation, upfront forged container-count rejection, RFC 8949\nSection 3.3 1-byte simple value (`< 32`) rejection, semantic tags, and\nIEEE 754 binary16/32/64 float decoding.\n- Migrates `cbor_value_type`, `decode_validated_cbor_item`,\n`CborArrayIter`, and `CborMapIter` in\n`crates/pdata/src/views/otap/common.rs` onto `crate::cbor`:\n- Decodes binary16 (16-bit float) CBOR items (such as `1.5`) as `Double`\ninstead of `Empty` and fails closed on invalid UTF-8 in CBOR text\nstrings.\n- Limits `OtapAnyValueView::Serialized`'s `value_type()` classification\nto composites (`Array` / `KeyValueList`, otherwise `Empty`) so\n`value_type()` never contradicts `as_*()`.\n- Enforces the exact `DEFAULT_MAX_DEPTH` cap in `CborArrayIter` and\n`CborMapIter`, avoids repeated subtree rescans on nested containers, and\nkeeps iterators fused after malformed items/keys.\n- Migrates `crates/policy-engine/src/otap_ops.rs` onto\n`otel_arrow_dfe_pdata::cbor`, deleting its private `CborCursor`,\n`CborArg`, `CborReadError`, and `decode_cbor_f16` copies while keeping\npredicate extraction and path evaluation inside `policy-engine`.\n\n## Related issue\n\n* Closes #5045\n* Related to #4726 and #5028 (raised in\nhttps://github.com/open-telemetry/otel-arrow/pull/5028#discussion_r4806924202)\n\n## Validation\n\n* `cargo test --locked -p otel-arrow-dfe-pdata --lib -- cbor\nviews::otap` (54 passed, 0 failed), including boundary tests for\n`decode_f16`, binary16 array elements (`1.5`),\n`OtapAnyValueView::Serialized` non-composite `value_type()` parity,\n`i64` boundaries, indefinite byte/text strings, malformed indefinite\nencodings, forged container counts, exact `DEFAULT_MAX_DEPTH` vs\n`DEFAULT_MAX_DEPTH + 1` array/map nesting limits, and iterator fusing.\n* `cargo test --locked -p otel-arrow-dfe-policy-engine --lib` (28\npassed, 0 failed).\n* `clippy-driver` (`-D warnings`) on `otel-arrow-dfe-policy-engine --lib\n--tests` and `otel-arrow-dfe-pdata --lib` (0 warnings).\n* `rustfmt --edition 2024 --check` on all added/modified Rust files.\n* `python3 tools/sanitycheck.py` (passed).\n\n## User-facing changes\n\nOTAP views now decode RFC 8949 16-bit CBOR floating-point values as\n`Double` instead of `Empty` and enforce RFC 8949 UTF-8 and container\nvalidation. Changelog entry added (`enhancement`, `pdata`).\n\n---------\n\nCo-authored-by: albertlockett <a.lockett@f5.com>",
          "timestamp": "2026-12-16T16:41:39Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/d2dd1e587d514004d2d9cfd5c44c9450177c3ed6"
        },
        "date": 1797442559374,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.47,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.84,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9987,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.66,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.3 MiB, error=2.3%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 14.92,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.2 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.32,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=16.8 MiB, error=3.2%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.65,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.2 MiB, error=2.1%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.01,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.0 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.38,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.4 MiB, error=0.2%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Dipanshu singh",
            "username": "Dipanshusinghh",
            "email": "161134993+Dipanshusinghh@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "8ed52ee5b9cb7997c197222771d5f4449e649f5b",
          "message": "refactor(metrics): migrate contrib auth extensions to outcome attributes (#3530) (#4641)\n\n## Change summary\n\nMigrates the 8 background-refresh auth extensions in\n`crates/contrib-extensions` to the shared `extension.auth` metric set\n(`acquisitions`, `duration` in `s`) with `extension.type` and `outcome`\nattributes, as part of #3530.\n\n- Added `AuthExtensionRegistrationAttributes` (`extension.type`),\n`AuthExtensionAcquisitionMetrics` (`extension.auth`), and\n`register_auth_extension_metrics` in `common/background_refresh`\n(dropping `publishes` in favor of `acquisitions` with\n`outcome=\"success\"`).\n- Added `ExtensionContext::extension_telemetry_handle`\n(`ExtensionTelemetryHandle` in `crates/engine`) and\n`ExtensionBundleBuilder::with_telemetry` so extension metric sets are\ntracked on the entity guard and unregistered on shutdown, pruning, or\nconstruction failure.\n- Migrated all 8 auth extensions (`azure_identity_auth`,\n`azure_key_vault_sasl_auth`, `azure_key_vault_user_pass_auth`,\n`flat_file_api_key_auth`, `flat_file_sasl_auth`,\n`flat_file_user_pass_auth`, `gcp_auth`, `oauth2_client_auth`) to\nregister `extension.auth` directly from their factories and removed the\n8 per-extension `metrics.rs` wrappers.\n- Updated `format_line_protocol` in `crates/admin` to emit item\nattributes alongside scope tags and disambiguate colliding scope keys\nwith an `otel_scope_` prefix.\n- Replaced the 8 per-extension semconv files with `extension-auth.yaml`,\nadded `extension.type` in `attributes.yaml`, updated\n`semconv-codegen/metric-sets.yaml` and `entity-signal-graph.svg`, and\nupdated extension docs, `azure_data_explorer_exporter/telemetry.md`, and\n`.chloggen/contrib_auth_extensions_metrics.yaml`.\n\n## Related issue\n\n* Fixes part of #3530\n\n## Validation\n\n- `cargo test --locked -p otel-arrow-dfe-contrib-extensions\n--no-default-features --features contrib-extensions,crypto-ring --lib\n--tests` (`310 passed; 0 failed; 8 ignored`) and `--no-default-features\n--features \"oauth2-client-auth,crypto-ring\" --lib --tests` (`90 passed`)\n- `cargo test --locked -p otel-arrow-dfe-admin --all-targets` (`103\npassed`) and `cargo test --locked -p otel-arrow-dfe-engine --lib\n--tests` (`935 passed`)\n- `cargo clippy --locked ... -- -D warnings`, `cargo fmt --all --\n--check`, `cargo doc --locked --no-deps ...`\n- `weaver registry check --v2`, `cargo xtask semconv-check`, `cargo\nxtask semconv-graph`, `cargo xtask structure-check`, `cargo xtask\ncrates-publish check`, `cargo xtask component-inventory --check`,\n`python semconv-codegen/tests/test_entity_map.py`, `markdownlint-cli2`,\n`chloggen validate`\n\n## User-facing changes\n\nBreaking change: replaces the 8 per-extension auth metric sets with the\nshared `extension.auth` metric set (`acquisitions`, `duration` in `s`)\npartitioned by `extension.type` and `outcome`, and drops `publishes`.\nSee `.chloggen/contrib_auth_extensions_metrics.yaml` for migration\ndetails.\n\n---------\n\nCo-authored-by: Joshua MacDonald <jmacd@users.noreply.github.com>",
          "timestamp": "2026-12-16T20:01:15Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/8ed52ee5b9cb7997c197222771d5f4449e649f5b"
        },
        "date": 1797471734963,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.34,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.86,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9973,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.11,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.2 MiB, error=0.6%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 14.86,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.1 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.1,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=16.8 MiB, error=1.9%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 19.58,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.2 MiB, error=3.1%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.94,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.1 MiB, error=3.2%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.46,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.8 MiB, error=0.8%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Swapnil Ashtekar",
            "username": "swashtek",
            "email": "46826200+swashtek@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f7a59fc9c9a6f571b454dfd258bab95d0316d2f2",
          "message": "chore(etw_receiver): emit payload GUID fields as standard GUID strings (#5090)\n\n# Change summary\nGUID fields in ETW event payloads were passed through as raw bytes and\nhex-encoded by the Arrow encoder, so a correlation ID logged as\n`fb66daf4-b995-48fe-b7da-1a7d724a3036` arrived as\n`f4da66fb95b9fe48b7da1a7d724a3036` : no dashes, and Data1/Data2/Data3\nstill in little-endian memory order. Searching for the logged GUID found\nnothing.\n\nDecode a 16-byte \"guid\" field through CanonicalGuid, the same conversion\nused for `etw.provider.id` and `etw.activity.id`, and emit the standard\ndashed string. A \"guid\" of any other length still falls back to raw\nbytes.\n\nUpdate the Windows e2e test, which asserted the old 32-char hex form, to\ncheck the exact GUID string the producer wrote.\n\n## Validation\nLocal validation\nCI, Integration tests\n\n## User-facing changes\nNone",
          "timestamp": "2026-12-17T15:17:29Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/f7a59fc9c9a6f571b454dfd258bab95d0316d2f2"
        },
        "date": 1797528709483,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.56,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.81,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.999,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.02,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.4 MiB, error=2.5%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.13,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.2 MiB, error=0.4%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.11,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=16.8 MiB, error=1.7%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.47,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.1 MiB, error=1.9%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.31,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=26.6 MiB, error=1.1%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.66,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=39.6 MiB, error=0.1%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Ekansh Gupta",
            "username": "eKuG",
            "email": "ekansh.gupta@dynatrace.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "7d00054a8a0e361ce59a5b9682315e098b65a811",
          "message": "fix(go): keep resources and scopes with different attributes apart (#5082)\n\n# Change summary\n\nThe Go producer groups rows by `ResourceID` and `ScopeID`\n(`go/pkg/otel/common/otlp/ids.go`). These ids wrote attribute values as\nplain text: no value type, no escaping of the separators, nothing for an\nempty value, and the scope name and version were not delimited.\nDifferent resources or scopes could therefore get the same id; the\nproducer merged them and the attributes of the second were lost. Traces,\nlogs and metrics all use these two functions.\n\nThis change writes keys and string values (and the scope name and\nversion) with their length first, and puts a one-letter type tag before\nevery value (maps and slices keep their `{` / `[` framing). The encoding\nis now prefix-free, so two inputs that differ in any key, value, value\ntype or number of entries get different ids. Attribute order is still\nignored. The rest of the id layout is unchanged, and the existing golden\ntests (which depend on the order of resources in a batch) pass without\nedits.\n\n## Related issue\n\n* Closes #5081\n\n## Validation\n\n- New tests, all failing on `main` and passing with this change:\n- `TestIDsSeparateDifferentAttributes`: 10 pairs that used to share an\nid (string vs int, bool vs string, int vs double, string vs bytes, `\"\"`\nvs empty value, empty value vs no attribute, separators in top-level,\nnested map and slice values, map vs string that looks like a map),\nchecked for both `ResourceID` and `ScopeID`.\n- `TestScopeIDSeparatesNameAndVersion`: name `a|version:b` vs name `a` +\nversion `b|version:`.\n- `TestProducerConsumerTracesKeepsDistinctResources`: producer to\nconsumer round trip keeps two resources, each with its own span and\nattribute types.\n- `TestIDsIgnoreAttributeOrder` checks that equal attributes in a\ndifferent order (also inside a nested map) still share an id.\n- The reproduction program from #5081 now prints two resources in each\nof its four cases. In the `\"\"` vs empty-value case the encoder still\ndrops the empty-valued attribute, as before; that is separate from this\nfix.\n- The same round trip run for logs and metrics: two resources and two\nscopes each.\n- `go test ./...` in `go/` passes, except `TestWError` in `pkg/werror`,\nwhich is untouched here and fails the same way on `main` on my machine\n(macOS arm64, Go 1.27.4).\n- `make chlog-validate` passes.\n\n## User-facing changes\n\nThe Go producer (and so the Collector's `otelarrow` exporter) no longer\nmerges resources or scopes that differ only in a value type (for example\nstring `\"1\"` vs int `1`, `true` vs `\"true\"`), in an empty value, or in\nvalues containing `,` `:` `|` `{` `}`.\n\nChangelog entry:\n`go/.chloggen/fix-resource-scope-id-collisions.yaml`.",
          "timestamp": "2026-12-17T23:15:03Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/7d00054a8a0e361ce59a5b9682315e098b65a811"
        },
        "date": 1797559768551,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.56,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.86,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9972,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 13.93,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.4 MiB, error=3.5%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.46,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=1.2%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.38,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=2.2%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 19.86,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.4 MiB, error=2.8%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.07,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.3 MiB, error=2.8%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.71,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.0 MiB, error=0.7%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Bartlomiej Plotka",
            "username": "bwplotka",
            "email": "bwplotka@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e0ab7e652ea588832c716fe3aafe4c924d2334f7",
          "message": "fix(attributes-processor): scope metrics signal domain to data point attributes (#4689)\n\nIn\n[`payload_sets::METRICS_SIGNAL`](https://github.com/open-telemetry/otel-arrow/blob/036748eaa/rust/otap-dataflow/crates/core-nodes/src/processors/attributes_processor/mod.rs#L592-L599),\n`ArrowPayloadType::MetricAttrs` and exemplar attribute payloads\n(`NumberDpExemplarAttrs`, `HistogramDpExemplarAttrs`) were included\nalongside data point attributes, while `ExpHistogramDpAttrs` was\nomitted.\n\nIn OTLP and OTAP, `MetricAttrs` encodes into `Metric.metadata`\n([`otlp/metrics.rs#L702-L710`](https://github.com/open-telemetry/otel-arrow/blob/036748eaa/rust/otap-dataflow/crates/pdata/src/otlp/metrics.rs#L702-L710))\nand `*_DpExemplarAttrs` encodes into `Exemplar.filtered_attributes`\n([`otlp/metrics/exemplar.rs#L73-L80`](https://github.com/open-telemetry/otel-arrow/blob/036748eaa/rust/otap-dataflow/crates/pdata/src/otlp/metrics/exemplar.rs#L73-L80)),\nwhich must only hold attributes filtered out by the aggregator. Because\n[`apply_attribute_transform`](https://github.com/open-telemetry/otel-arrow/blob/036748eaa/rust/otap-dataflow/crates/pdata/src/otap/transform.rs#L1101-L1122)\nmaterializes missing attribute batches on `insert`/`upsert`, running\n`urn:otel:processor:attribute` with `apply_to: [\"signal\"]` silently\nmutated `Metric.metadata` and copied data point attributes into\n`Exemplar.filtered_attributes` while skipping `ExponentialHistogram`\ndata points.\n\nChanges:\n- Remove `MetricAttrs`, `NumberDpExemplarAttrs`, and\n`HistogramDpExemplarAttrs` from `payload_sets::METRICS_SIGNAL` and add\n`ExpHistogramDpAttrs`, matching OTel Collector `attributesprocessor` and\n`query-engine`.\n- Document the metrics `signal` domain scope in `README.md` and `Config`\nrustdoc.\n- Add unit tests covering `upsert`, `insert`, `delete`, `rename`,\n`update`, and `hash` across `Gauge`, `Sum`, `Histogram`,\n`ExponentialHistogram` (multiple data points), and `Summary` metrics\nwith `Metric.metadata` and exemplars, plus native OTAP `MetricAttrs`\nabsence.\n- Add `.chloggen/attributes-processor-metrics-signal-domain.yaml`.\n\n<details>\n<summary>Commits</summary>\n\n- `fa3564b78` fix(attributes-processor): exclude MetricAttrs from signal\ndomain and add ExpHistogramDpAttrs\n- `8b5b0d44a` fix(attributes-processor): exclude exemplar\nfiltered_attributes from metrics signal domain\n- `fcf58939b` docs(attributes-processor): document metrics signal domain\nscope\n- `a8a37fa5f` test(attributes-processor): add Scenario and Guarantees\ncomments to metrics tests\n- `4b428b957` test(attributes-processor): cover all metric data point\ntypes and exemplars\n- `7ee611e90` test(attributes-processor): cover non-creating actions and\nOTAP MetricAttrs absence\n- `29ffe8324` chore(changelog): add entry for attributes processor\nmetrics signal fix\n\n</details>\n\n---------\n\nSigned-off-by: Bartek Plotka <bwplotka@gmail.com>\nCo-authored-by: albertlockett <a.lockett@f5.com>",
          "timestamp": "2026-12-18T13:59:16Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/e0ab7e652ea588832c716fe3aafe4c924d2334f7"
        },
        "date": 1797615740821,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.6,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.84,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9968,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.33,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.4 MiB, error=0.8%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.13,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=1.0%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.26,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=4.4%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.21,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.3 MiB, error=4.1%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.55,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.1 MiB, error=1.7%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.24,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.6 MiB, error=0.8%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Yash Verma",
            "username": "yashdotrv",
            "email": "yashraj.dns@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "3dec0768c3c5fbb47af2498c9267cc39a4f58bd3",
          "message": "feat(Syslog_cef): add Unix domain stream socket transport support (#5080)\n\n## Related issue\n\n* Addresses the #5035\n\n# Change summary\n\nAdds Unix domain stream socket (`unix_stream`) transport support to\n`exporter:syslog_cef`, allowing operators on Unix platforms to forward\nencoded syslog/CEF messages to local syslog daemons listening on\n`SOCK_STREAM` sockets:\n\n- **Configuration & path validation (`config.rs`)**:\n- Generalized `TcpFraming` into `StreamFraming` (`newline` default,\n`octet_counting`), keeping `pub type TcpFraming = StreamFraming;` for\nbackward compatibility.\n- Added `UnixStreamConfig` (`protocol.unix_stream.path` and\n`protocol.unix_stream.framing`) and `Protocol::UnixStream`.\n- Shared `sanitize_and_validate_unix_path` across `unix_datagram` and\n`unix_stream` (trimming UTF-8 whitespace, rejecting empty paths, and\nvalidating with `SocketAddr::from_pathname`), while rejecting\n`unix_stream` on non-Unix targets.\n- **Stream transport & shared framing (`mod.rs`)**:\n- Added `unix_stream: Option<UnixStream>` to `TransportState` (reset on\ntransport error for clean reconnection) and `#[cfg(not(unix))]`\n`Unsupported` error handling.\n- Shared `validate_stream_framing` (batch-wide pre-send checks for empty\nmessages, embedded LF, and 16 KiB newline limit) and\n`write_framed_message` (`io_timeout`-bounded writes) between `tcp` and\n`unix_stream`, with `io_timeout` applied to `UnixStream::connect`.\n- Updated `syslog_cef_exporter/README.md` and `core-nodes/README.md`,\nand added `.chloggen/syslog-cef-unix-stream.yaml`.\n\n## Validation\n\nRan inside `rust/otap-dataflow`:\n- cargo fmt --check, and cargo clippy --locked -p\notel-arrow-dfe-core-nodes --no-default-features --features syslog-cef\n--all-targets -- -D warnings\n- cargo clippy --locked -p otel-arrow-dfe-core-nodes --all-targets\n--all-features -- -D warnings\n- cargo test --locked -p otel-arrow-dfe-core-nodes --no-default-features\n--features syslog-cef --lib exporters::syslog_cef_exporter\n- cargo test --locked -p otel-arrow-dfe-core-nodes --all-features --lib\nexporters::syslog_cef_exporter\n\n## User-facing changes\n\nOperators on Unix platforms can now configure `protocol.unix_stream`\n(`path`, plus optional `framing: newline | octet_counting`) on\n`exporter:syslog_cef`. Added `.chloggen/syslog-cef-unix-stream.yaml`.",
          "timestamp": "2026-12-18T23:18:29Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/3dec0768c3c5fbb47af2498c9267cc39a4f58bd3"
        },
        "date": 1797644463303,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.77,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.83,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9995,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.66,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.6 MiB, error=0.4%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.14,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.4 MiB, error=2.0%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.41,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.1 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.5,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.4 MiB, error=0.4%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.88,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.1 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.44,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.4 MiB, error=0.1%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "renovate[bot]",
            "username": "renovate[bot]",
            "email": "29139614+renovate[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "55368303d0deebd7f841adcd3228ab7327e74c43",
          "message": "chore(deps): update rust crate itertools to 0.16.0 (#5189)\n\nThis PR contains the following updates:\n\n| Package | Type | Update | Change |\n|---|---|---|---|\n| [itertools](https://redirect.github.com/rust-itertools/itertools) |\nworkspace.dependencies | minor | `0.15.0` → `0.16.0` |\n\n---\n\n### Release Notes\n\n<details>\n<summary>rust-itertools/itertools (itertools)</summary>\n\n###\n[`v0.16.0`](https://redirect.github.com/rust-itertools/itertools/blob/HEAD/CHANGELOG.md#0160)\n\n##### Breaking\n\n- Implement `Update` in terms of `MapSpecialCase`\n- Take consuming key in `position_{min,max,minmax}_by_key()`\n- Derive `Copy` for `EitherOrBoth`\n\n##### Added\n\n- Implement `FusedIterator` for `MapSpecialCase`\n- Implement `ExactSizeIterator` for `ArrayWindows`\n- Add `dedup_by_key`\n- Implement `DoubleEndedIterator` for `ZipEq`\n\n##### Changed\n\n- Deprecate `fold_while` (use `try_fold` instead)\n- Deprecate `while_some` (use `map_while` instead)\n- Only implement FusedIterator for TakeWhileInclusive when the inner\niterator is fused\n([#&#8203;1088](https://redirect.github.com/rust-itertools/itertools/issues/1088))\n\n##### Notable Internal Changes\n\n- Compute each key only once in `position_{min,max,minmax}_by_key`\n\n</details>\n\n---\n\n### Configuration\n\n📅 **Schedule**: (UTC)\n\n- Branch creation\n  - \"before 8am on Friday\"\n- Automerge\n  - At any time (no schedule defined)\n\n🚦 **Automerge**: Disabled by config. Please merge this manually once you\nare satisfied.\n\n♻ **Rebasing**: Whenever PR becomes conflicted, or you tick the\nrebase/retry checkbox.\n\n🔕 **Ignore**: Close this PR and you won't be reminded about this update\nagain.\n\n---\n\n- [ ] <!-- rebase-check -->If you want to rebase/retry this PR, check\nthis box\n\n---\n\nThis PR was generated by [Mend Renovate](https://mend.io/renovate/).\nView the [repository job\nlog](https://developer.mend.io/github/open-telemetry/otel-arrow).\n\n<!--renovate-debug:eyJjcmVhdGVkSW5WZXIiOiI0NS4zNi4wIiwibGFiZWxzIjpbImRlcGVuZGVuY2llcyJdLCJ0YXJnZXRCcmFuY2giOiJtYWluIiwidXBkYXRlZEluVmVyIjoiNDUuMzYuMCJ9-->\n\nCo-authored-by: renovate[bot] <29139614+renovate[bot]@users.noreply.github.com>",
          "timestamp": "2026-12-19T16:42:16Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/55368303d0deebd7f841adcd3228ab7327e74c43"
        },
        "date": 1797701438189,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.78,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.84,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9992,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.05,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.6 MiB, error=2.8%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.23,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.5 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.16,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.2 MiB, error=0.0%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.52,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=0.1%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.94,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.3 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.97,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.8 MiB, error=0.4%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "renovate[bot]",
            "username": "renovate[bot]",
            "email": "29139614+renovate[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "55368303d0deebd7f841adcd3228ab7327e74c43",
          "message": "chore(deps): update rust crate itertools to 0.16.0 (#5189)\n\nThis PR contains the following updates:\n\n| Package | Type | Update | Change |\n|---|---|---|---|\n| [itertools](https://redirect.github.com/rust-itertools/itertools) |\nworkspace.dependencies | minor | `0.15.0` → `0.16.0` |\n\n---\n\n### Release Notes\n\n<details>\n<summary>rust-itertools/itertools (itertools)</summary>\n\n###\n[`v0.16.0`](https://redirect.github.com/rust-itertools/itertools/blob/HEAD/CHANGELOG.md#0160)\n\n##### Breaking\n\n- Implement `Update` in terms of `MapSpecialCase`\n- Take consuming key in `position_{min,max,minmax}_by_key()`\n- Derive `Copy` for `EitherOrBoth`\n\n##### Added\n\n- Implement `FusedIterator` for `MapSpecialCase`\n- Implement `ExactSizeIterator` for `ArrayWindows`\n- Add `dedup_by_key`\n- Implement `DoubleEndedIterator` for `ZipEq`\n\n##### Changed\n\n- Deprecate `fold_while` (use `try_fold` instead)\n- Deprecate `while_some` (use `map_while` instead)\n- Only implement FusedIterator for TakeWhileInclusive when the inner\niterator is fused\n([#&#8203;1088](https://redirect.github.com/rust-itertools/itertools/issues/1088))\n\n##### Notable Internal Changes\n\n- Compute each key only once in `position_{min,max,minmax}_by_key`\n\n</details>\n\n---\n\n### Configuration\n\n📅 **Schedule**: (UTC)\n\n- Branch creation\n  - \"before 8am on Friday\"\n- Automerge\n  - At any time (no schedule defined)\n\n🚦 **Automerge**: Disabled by config. Please merge this manually once you\nare satisfied.\n\n♻ **Rebasing**: Whenever PR becomes conflicted, or you tick the\nrebase/retry checkbox.\n\n🔕 **Ignore**: Close this PR and you won't be reminded about this update\nagain.\n\n---\n\n- [ ] <!-- rebase-check -->If you want to rebase/retry this PR, check\nthis box\n\n---\n\nThis PR was generated by [Mend Renovate](https://mend.io/renovate/).\nView the [repository job\nlog](https://developer.mend.io/github/open-telemetry/otel-arrow).\n\n<!--renovate-debug:eyJjcmVhdGVkSW5WZXIiOiI0NS4zNi4wIiwibGFiZWxzIjpbImRlcGVuZGVuY2llcyJdLCJ0YXJnZXRCcmFuY2giOiJtYWluIiwidXBkYXRlZEluVmVyIjoiNDUuMzYuMCJ9-->\n\nCo-authored-by: renovate[bot] <29139614+renovate[bot]@users.noreply.github.com>",
          "timestamp": "2026-12-19T16:42:16Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/55368303d0deebd7f841adcd3228ab7327e74c43"
        },
        "date": 1797731026491,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 14.23,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.83,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9985,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.74,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.1 MiB, error=2.2%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.2,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.9 MiB, error=1.9%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.14,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.6 MiB, error=2.5%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.49,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.9 MiB, error=2.7%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.49,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.6 MiB, error=0.3%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.82,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.9 MiB, error=0.2%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Tina Tan",
            "username": "athomas9195",
            "email": "43687093+athomas9195@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "b28ac084d866d361e5fa2d8aa90499811ff3af63",
          "message": "chore(mysql): add bounded TLS sessions and workers (#5168)\n\n# Chore Summary\n\nAdd verified-TLS sessions, bounded worker ownership, cancellation and\navailability recovery.\n\n### `mysql_async` dependency workaround\n\nhttps://github.com/blackbeam/mysql_async/pull/415 (pre-auth custom\npacket limits and metadata-block count/byte caps) is merged upstream but\nhas not yet been published to crates.io (latest release is `0.37.1`).\nThis PR switches back to published `mysql_async = \"0.37.1\"` with\n`mysql_common = \"=0.37.3\"` to unblock until new crate is released.\n\n- **Still enforced while using `0.37.1`:** default 4 MiB pre-auth and\npost-auth packet caps, process buffer-pool limits, mandatory verified\nTLS, explicit `lookup_host` -> `OptsBuilder::resolved_ips` DNS handling\n(so transient DNS errors report `Unavailable`), connect-scoped\ncredential checks, `pub(super)` worker/session visibility, clean\nstartup-failure teardown, and non-blocking Unix FIFO protection in\nshared `otap::tls_utils`.\n- **Deferred until `mysql_async > 0.37.1` publishes:** custom pre-auth\npacket overrides and result-set/prepare metadata-block count/byte\nlimits.\n\nExisting database behavior is unchanged. This layer remains\nregistry-only with no runtime factory.\n\nValidation: 94 `mysql_receiver` unit tests, `cargo check --lib`\n(`contrib-nodes --features mysql` and `otap`), strict `--no-deps` Clippy\n(`--lib` and `--tests`), `cargo doc --no-deps`, `cargo fmt --check`,\n`cargo xtask structure-check` (including MySQL semconv wire events),\n`cargo xtask crates-publish check`, and ASCII-only checks passed.\nMulti-round review hardening by GPT-6.3 Astra + Gemini 4 Carbon\n(adjudicated by Gemini 4 Neon) converged clean with 0\nCritical/High/Medium findings. CI for the latest revision is pending.\n\n## Related issue\n\nRelates to #4452.\n\n---------\n\nCo-authored-by: Ben Du <5668844+bendu@users.noreply.github.com>\nCo-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>\nCopilot-Session: 0e046838-8ad6-432a-8205-b5cbdbcc4e12\nCopilot-Session: 50e87a5e-5b68-4836-a0e1-3cc7fb56a561",
          "timestamp": "2026-12-20T16:32:43Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/b28ac084d866d361e5fa2d8aa90499811ff3af63"
        },
        "date": 1797788129523,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.72,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.86,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9988,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.35,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.6 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.22,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.4 MiB, error=1.4%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.63,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.1 MiB, error=2.8%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.28,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.6 MiB, error=1.4%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.82,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.4 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.93,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.1 MiB, error=0.4%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Tina Tan",
            "username": "athomas9195",
            "email": "43687093+athomas9195@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "b28ac084d866d361e5fa2d8aa90499811ff3af63",
          "message": "chore(mysql): add bounded TLS sessions and workers (#5168)\n\n# Chore Summary\n\nAdd verified-TLS sessions, bounded worker ownership, cancellation and\navailability recovery.\n\n### `mysql_async` dependency workaround\n\nhttps://github.com/blackbeam/mysql_async/pull/415 (pre-auth custom\npacket limits and metadata-block count/byte caps) is merged upstream but\nhas not yet been published to crates.io (latest release is `0.37.1`).\nThis PR switches back to published `mysql_async = \"0.37.1\"` with\n`mysql_common = \"=0.37.3\"` to unblock until new crate is released.\n\n- **Still enforced while using `0.37.1`:** default 4 MiB pre-auth and\npost-auth packet caps, process buffer-pool limits, mandatory verified\nTLS, explicit `lookup_host` -> `OptsBuilder::resolved_ips` DNS handling\n(so transient DNS errors report `Unavailable`), connect-scoped\ncredential checks, `pub(super)` worker/session visibility, clean\nstartup-failure teardown, and non-blocking Unix FIFO protection in\nshared `otap::tls_utils`.\n- **Deferred until `mysql_async > 0.37.1` publishes:** custom pre-auth\npacket overrides and result-set/prepare metadata-block count/byte\nlimits.\n\nExisting database behavior is unchanged. This layer remains\nregistry-only with no runtime factory.\n\nValidation: 94 `mysql_receiver` unit tests, `cargo check --lib`\n(`contrib-nodes --features mysql` and `otap`), strict `--no-deps` Clippy\n(`--lib` and `--tests`), `cargo doc --no-deps`, `cargo fmt --check`,\n`cargo xtask structure-check` (including MySQL semconv wire events),\n`cargo xtask crates-publish check`, and ASCII-only checks passed.\nMulti-round review hardening by GPT-6.3 Astra + Gemini 4 Carbon\n(adjudicated by Gemini 4 Neon) converged clean with 0\nCritical/High/Medium findings. CI for the latest revision is pending.\n\n## Related issue\n\nRelates to #4452.\n\n---------\n\nCo-authored-by: Ben Du <5668844+bendu@users.noreply.github.com>\nCo-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>\nCopilot-Session: 0e046838-8ad6-432a-8205-b5cbdbcc4e12\nCopilot-Session: 50e87a5e-5b68-4836-a0e1-3cc7fb56a561",
          "timestamp": "2026-12-20T16:32:43Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/b28ac084d866d361e5fa2d8aa90499811ff3af63"
        },
        "date": 1797817405732,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.82,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.82,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9955,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.05,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.6 MiB, error=4.2%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.13,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.5 MiB, error=2.2%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.9,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.1 MiB, error=1.1%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.52,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.4 MiB, error=5.4%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.23,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=26.9 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.56,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.0 MiB, error=1.0%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "otelbot-arrow[bot]",
            "username": "otelbot-arrow[bot]",
            "email": "289780372+otelbot-arrow[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "f8eede2e99a67e22c77e7d45f938b79e80ae946f",
          "message": "chore(release): Prepare Go v0.60.7 and Rust v0.71.0 (#5227)\n\n## Go v0.60.7 and Rust v0.71.0\n\nThis PR contains the automatically calculated release plan.\n\n```json\n{\n  \"schema_version\": 1,\n  \"base_sha\": \"b28ac084d866d361e5fa2d8aa90499811ff3af63\",\n  \"branch\": \"otelbot/release-go-v0.60.7-rust-v0.71.0\",\n  \"summary\": \"Go v0.60.7 and Rust v0.71.0\",\n  \"go\": {\n    \"target\": \"go\",\n    \"has_changes\": true,\n    \"impact\": \"patch\",\n    \"entry_count\": 3,\n    \"last_tag\": \"go/v0.60.6\",\n    \"last_version\": \"0.60.6\",\n    \"next_version\": \"0.60.7\"\n  },\n  \"rust\": {\n    \"target\": \"rust\",\n    \"has_changes\": true,\n    \"impact\": \"minor\",\n    \"entry_count\": 28,\n    \"last_tag\": \"rust/otap-dataflow/v0.70.0\",\n    \"last_version\": \"0.70.0\",\n    \"next_version\": \"0.71.0\"\n  }\n}\n```\n\n## What's Changed (Go :hamster:)\n\n### :bulb: Enhancements :bulb:\n\n- `dependencies`: Upgrade various Go dependencies.\n([#5097](https://github.com/open-telemetry/otel-arrow/issues/5097),\n[#5098](https://github.com/open-telemetry/otel-arrow/issues/5098),\n[#5102](https://github.com/open-telemetry/otel-arrow/issues/5102),\n[#5187](https://github.com/open-telemetry/otel-arrow/issues/5187))\n\n### :toolbox: Bug fixes :toolbox:\n\n- `pkg/otel/arrow`: Stop writing negative (wrapped) parent_id deltas for\ndouble attributes that include NaN and for exemplars without a value.\n([#5136](https://github.com/open-telemetry/otel-arrow/issues/5136))\n\n- `pkg/otel/arrow`: Stop merging different resources or scopes into one\nwhen their attributes differ only in value type or in values containing\nseparator characters.\n([#5081](https://github.com/open-telemetry/otel-arrow/issues/5081))\n\n## What's Changed (Rust :crab:)\n\n### :stop_sign: Breaking changes :stop_sign:\n\n- `observability`: Migrate background auth extensions to dimensional\noutcome attributes\n([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))\n\n### :bulb: Enhancements :bulb:\n\n- `dependencies`: Upgrade various Rust dependencies.\n([#5091](https://github.com/open-telemetry/otel-arrow/issues/5091),\n[#5188](https://github.com/open-telemetry/otel-arrow/issues/5188),\n[#5189](https://github.com/open-telemetry/otel-arrow/issues/5189),\n[#5195](https://github.com/open-telemetry/otel-arrow/issues/5195))\n- `engine`: Add shared discovery and fixed-fleet work assignment support\nfor pipeline nodes.\n([#4001](https://github.com/open-telemetry/otel-arrow/issues/4001))\n- `pdata`: Support decoding 16-bit CBOR floats and in-range bignum tags\n2 and 3, and enforce RFC 8949 framing and depth validation in OTAP\nviews.\n([#5047](https://github.com/open-telemetry/otel-arrow/issues/5047))\n- `pdata`: Reuse OTLP encoding scratch buffers up to 2 MiB and tightly\nsize high-slack async export payloads.\n([#5023](https://github.com/open-telemetry/otel-arrow/issues/5023))\n- `pipeline`: Enable nonzero framing.force_flush_period with EOF-gated\nidle partial flush in the experimental filelog receiver.\n([#2844](https://github.com/open-telemetry/otel-arrow/issues/2844),\n[#4896](https://github.com/open-telemetry/otel-arrow/issues/4896))\n- `pipeline`: Filelog can start reading newly discovered files sooner by\nregistering independent files together without changing checkpoint\ndurability.\n([#5051](https://github.com/open-telemetry/otel-arrow/issues/5051))\n- `pipeline`: Add bounded multi-in-flight batch pipelining\n(`batch.max_in_flight`) to `filelog_receiver`\n([#5025](https://github.com/open-telemetry/otel-arrow/issues/5025))\n\n- `pipeline`: The PostgreSQL receiver supports a configurable query\ntimeout from 1s to 5m, with a 30s default.\n([#5074](https://github.com/open-telemetry/otel-arrow/issues/5074))\n- `pipeline`: Reduce per-record memory allocations during log parsing.\n([#5024](https://github.com/open-telemetry/otel-arrow/issues/5024))\n- `pipeline`: Add Unix domain stream socket (`unix_stream`) transport\nsupport to `exporter:syslog_cef`.\n([#5035](https://github.com/open-telemetry/otel-arrow/issues/5035))\n\n- `pipeline`: The traffic generator can replay OTLP JSON files recorded\nby the OpenTelemetry Collector file exporter.\n([#5175](https://github.com/open-telemetry/otel-arrow/issues/5175))\n- `pipeline`: The transform processor now accepts OTTL metric_statements\nto transform metrics, alongside the existing log_statements and\ntrace_statements.\n([#2736](https://github.com/open-telemetry/otel-arrow/issues/2736))\n- `pipeline`: Reduce repeated filelog checkpoint frontier hashing within\nbatches.\n([#5050](https://github.com/open-telemetry/otel-arrow/issues/5050))\n\n### :toolbox: Bug fixes :toolbox:\n\n- `engine`: The mimalloc feature now installs mimalloc on Linux and\nmacOS too, and the reported memory allocator matches the one in use,\nincluding dhat.\n([#5112](https://github.com/open-telemetry/otel-arrow/issues/5112))\n- `engine`: Bound shutdown waits for shared discovery tasks and preserve\nownership when cleanup times out.\n([#4001](https://github.com/open-telemetry/otel-arrow/issues/4001))\n- `engine`: Retry shutdown for affected pipeline instances when shared\ndiscovery fails while their control queues are full.\n([#4001](https://github.com/open-telemetry/otel-arrow/issues/4001))\n- `engine`: Coordinated pipelines drain queued downstream work and can\nbe deleted and recreated after discovery fails and cleanup succeeds.\n([#4664](https://github.com/open-telemetry/otel-arrow/issues/4664))\n- `engine`: Correct pipeline startup and restart accounting so pending\nlaunches cannot be mistaken for stopped pipelines or inherit a previous\nruntime's exit.\n([#4490](https://github.com/open-telemetry/otel-arrow/issues/4490))\n- `observability`: Preserve instruments from shared metric scopes in\n`/api/v1/telemetry/metrics/aggregate`.\n([#3631](https://github.com/open-telemetry/otel-arrow/issues/3631))\n- `pdata`: Fix a panic when inserting resource or scope attributes into\na batch that has resources or scopes with no records.\n([#5147](https://github.com/open-telemetry/otel-arrow/issues/5147))\n- `pipeline`: Filelog now reports and retries a file held by another\nlocal receiver instead of stopping collection from unrelated files.\n([#5051](https://github.com/open-telemetry/otel-arrow/issues/5051))\n- `pipeline`: Fix the filter processor dropping every log record or span\nin a large batch when an exclude rule on attributes matched only a few\nof them.\n([#5180](https://github.com/open-telemetry/otel-arrow/issues/5180))\n\n- `pipeline`: Fix attributes processor metric signal domain to transform\nexponential histogram data points and stop modifying metric metadata or\nexemplar filtered attributes.\n([#4689](https://github.com/open-telemetry/otel-arrow/issues/4689))\n\n- `pipeline`: SQL receivers resume bounded catch-up after a brief output\nqueue stall without waiting the full polling interval.\n([#4161](https://github.com/open-telemetry/otel-arrow/issues/4161))\n- `pipeline`: When the experimental Linux filelog receiver stops during\nstartup, discovery exits without waiting for checkpoint recovery.\n([#2844](https://github.com/open-telemetry/otel-arrow/issues/2844))\n- `pipeline`: Experimental Linux Filelog drains complete records already\nbuffered for readers whose descriptors have been evicted, without\nreopening paths or reading beyond the shutdown frontier.\n([#2844](https://github.com/open-telemetry/otel-arrow/issues/2844))\n- `query-engine`: Fix scalar-scalar comparisons in the compare UDF\nreturning a 1-element array instead of a scalar value.\n([#5001](https://github.com/open-telemetry/otel-arrow/issues/5001))\n\n\nAfter this PR merges, Push Release starts automatically and waits for\napproval from the protected `release` environment.\n\nCo-authored-by: otelbot-arrow[bot] <289780372+otelbot-arrow[bot]@users.noreply.github.com>",
          "timestamp": "2026-12-21T16:33:55Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/f8eede2e99a67e22c77e7d45f938b79e80ae946f"
        },
        "date": 1797878622860,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.73,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.82,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9985,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.03,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.6 MiB, error=3.7%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.69,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.4 MiB, error=2.0%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.76,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.69,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.3 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.21,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=26.9 MiB, error=1.1%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.84,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.1 MiB, error=0.6%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Drew Relmas",
            "username": "drewrelmas",
            "email": "drewrelmas@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "951ff39099bc4ca552e304f5907c572f28776f7c",
          "message": "chore(perf): Fix broken nightly perf workflow caused by OTC breaking change (#5234)\n\n# Change summary\n\nThe nightly pipeline perf workflow has failed every run since the\ncollector-contrib v0.167.0 bump (#5103). This PR fixes the root cause\nand the resulting failure in `update-benchmarks`.\n\n| Failure | Cause | Fix |\n|---|---|---|\n| `Run filter performance test otelcol log suite` | Contrib v0.167.0\n[removed](https://github.com/open-telemetry/opentelemetry-collector-contrib/releases/tag/v0.167.0)\nthe legacy filter `logs.include` config, so the Go collector exits with\n`'logs' has invalid keys: include` | Port the 3 otelcol filter templates\nto an equivalent OTTL condition |\n| `Consolidate ClickHouse comparison benchmark data` | The upload step's\n`if` has an implicit `success()`, so the upload is skipped after an\nearlier step fails. `clickhouse_results_ready` stays `true`, and\nconsolidation fails on missing files | Add `!cancelled() &&` to the\nupload condition |\n\nFilter semantics are unchanged:\n\n```yaml\n# before: keep only matching records\nlogs:\n  include:\n    match_type: strict\n    record_attributes:\n      - key: ios.app.state\n        value: active\n\n# after: drop non-matching records (missing attribute is also dropped)\nlogs:\n  log_record:\n    - 'attributes[\"ios.app.state\"] != \"active\"'\n```\n\nOpened https://github.com/open-telemetry/otel-arrow/issues/5235 to track\ndeciding if we should make similar breaking change as well.\n\n## Related issue\n\n- Fixes #5121",
          "timestamp": "2026-12-22T00:12:43Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/951ff39099bc4ca552e304f5907c572f28776f7c"
        },
        "date": 1797903880057,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.4,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.9,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9939,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.07,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.3 MiB, error=1.6%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.33,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.2 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.5,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=2.9%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.17,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.6 MiB, error=2.0%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 29.34,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.7 MiB, error=5.5%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.41,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=42.1 MiB, error=1.6%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "albertlockett",
            "username": "albertlockett",
            "email": "a.lockett@f5.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "1cf1b1f897f7b6ce285e433bd97ca48e20a450c3",
          "message": "fix(query-engine): assign transport header value to resource attrs (#5186)\n\n# Change summary\n\nFix issue where there's an error assigning transport header value to\nnon-root attribute using query-engine.\n\nThe issue was related to planner thinking the value returned from the\nmetadata access function could have a cardinality greater than part of\nthe root signal batch, but this is not true! the value would be the same\nfor all rows, effectively it's a scalar, so we identify the scope as\nsuch as suggested in the linked issue.\n\n## Related issue\n\n<!--We highly recommend correlation of every PR to an issue-->\n\n* Closes #5185\n\n## Validation\n\nunit test\n\n<!--How did you confirm your change has the intended effect?-->\n\n## User-facing changes\nno\n\n<!--\nDescribe the impact, or write `None`.\nUser-facing changes require a `.chloggen/*.yaml` entry. If no entry is\nneeded,\ninclude `chore` in the PR title. Documentation-only changes are exempt.\n-->",
          "timestamp": "2026-12-22T04:14:10Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/1cf1b1f897f7b6ce285e433bd97ca48e20a450c3"
        },
        "date": 1797956300038,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.6,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.85,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9987,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.84,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.4 MiB, error=2.7%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.15,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=1.0%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.41,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=3.6%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.76,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.4 MiB, error=1.7%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.2,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.2 MiB, error=0.0%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.78,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.8 MiB, error=0.0%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "albertlockett",
            "username": "albertlockett",
            "email": "a.lockett@f5.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "1cf1b1f897f7b6ce285e433bd97ca48e20a450c3",
          "message": "fix(query-engine): assign transport header value to resource attrs (#5186)\n\n# Change summary\n\nFix issue where there's an error assigning transport header value to\nnon-root attribute using query-engine.\n\nThe issue was related to planner thinking the value returned from the\nmetadata access function could have a cardinality greater than part of\nthe root signal batch, but this is not true! the value would be the same\nfor all rows, effectively it's a scalar, so we identify the scope as\nsuch as suggested in the linked issue.\n\n## Related issue\n\n<!--We highly recommend correlation of every PR to an issue-->\n\n* Closes #5185\n\n## Validation\n\nunit test\n\n<!--How did you confirm your change has the intended effect?-->\n\n## User-facing changes\nno\n\n<!--\nDescribe the impact, or write `None`.\nUser-facing changes require a `.chloggen/*.yaml` entry. If no entry is\nneeded,\ninclude `chore` in the PR title. Documentation-only changes are exempt.\n-->",
          "timestamp": "2026-12-22T04:14:10Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/1cf1b1f897f7b6ce285e433bd97ca48e20a450c3"
        },
        "date": 1797962234126,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.92,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.82,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9981,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.25,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.7 MiB, error=3.4%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.05,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.6 MiB, error=3.0%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.67,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.2 MiB, error=2.7%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.11,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.78,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.0 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.28,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.1 MiB, error=0.3%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Pritish Nahar",
            "username": "pritishnahar95",
            "email": "pritishnahar@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "98b731c6eda2749b665f9078b78e4dd1a41b1cb9",
          "message": "chore(engine): add metadata_lookup capability (#5204)\n\n# Change summary\n\nAdds the `metadata_lookup` capability from the [resource enricher\ndesign](https://github.com/open-telemetry/otel-arrow/blob/main/rust/otap-dataflow/docs/resource-enricher-processor.md)\n(#5142). This is the first of three PRs. The `resource_enricher`\nprocessor and the `k8s_metadata` extension come later.\n\nThe capability lets a processor look up a metadata record by a set of\nattribute name/value pairs. It does not know about Kubernetes or any\nother provider.\n\nWhat is added, in the engine crate:\n\n- `capability::metadata`: shared data types `LookupKey`, `KeyScalar`,\n`Scalar`, `EnrichmentValue`, `EnrichmentRecord`, `MetadataSnapshot`.\nLookup key values are a borrowed `KeyScalar` (`Str`, `Int`, `Bool`,\n`Bytes`), so a key keeps its attribute type. There is no float variant.\n- `capability::metadata::metadata_lookup`: the `MetadataLookup`\ncapability (`#[capability(name = \"metadata_lookup\")]`), `KeyShape`,\n`IndexSpec`, `IndexSpecError`, `RegistrantId`, and the optional\n`ConnectionLookup` companion trait.\n- `shared::capability::metadata::metadata_lookup` and the `local`\nequivalent: the trait variants, re-exported by hand like the auth\ncapabilities.\n- `testing::capability::metadata_lookup::TestMetadataProvider` (behind\n`test-utils`): an in-memory provider for contract tests now and for\nprocessor tests in the next PR.\n\nSmall additions that are not spelled out in the design doc:\n\n- `MetadataSnapshot` keeps its field private. Providers use\n`MetadataSnapshot::new` and `downcast_ref`.\n- `RegistrantId::from_context(&PipelineContext)` builds the ID the same\nway for every consumer and leaves out the core ID.\n\nThe design doc is updated in this PR to match the typed `LookupKey`. It\nnow also says that a source value that is a double, array, map, or empty\ncounts as absent for rule selection.\n\nNo component uses the capability yet.\n\n## Related issue\n\n* Part of #3094\n* Tracking: #5106\n\n## Validation\n\nTests run the test provider through the real capability registry\n(`extension_capabilities!` + binding resolution), with one handle per\nsimulated node or core. They check that:\n\n- per-core handles of one registrant share one spec, and a later call\nreplaces it;\n- dropping one of several handles keeps the spec; dropping the last one\nremoves it;\n- different `deployment_generation` values keep separate specs;\n- `validate_index_spec` returns `UnknownKeyAttribute`,\n`UnknownRecordField`, and `ConnectionSourceUnsupported`, and accepts\nopen-namespace names such as `k8s.pod.label.app`;\n- `lookup` and `lookup_by_connection` return records borrowed from a\nsnapshot, through both shared and local (shared-as-local) handles;\n- typed keys do not match across types (`Int(42)` vs `Str(\"42\")`);\n- `RegistrantId::from_context` ignores the core ID and keeps the\ngeneration.\n\nCommands:\n\n- `cargo test -p otel-arrow-dfe-engine --lib capability::metadata`:\npassed (8 tests)\n- `cargo clippy -p otel-arrow-dfe-engine --features test-utils --lib\n--tests -- -D warnings`: passed\n- `cargo doc --locked --no-deps -p otel-arrow-dfe-engine`: passed\n- `npx markdownlint-cli2\nrust/otap-dataflow/docs/resource-enricher-processor.md`: passed\n- `cargo xtask check`: passed (before the typed-key change; not re-run)\n- `python3 tools/sanitycheck.py`: passed\n\n## User-facing changes\n\nNone. No component uses the capability yet, so there is no `.chloggen`\nentry.",
          "timestamp": "2026-12-22T19:50:05Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/98b731c6eda2749b665f9078b78e4dd1a41b1cb9"
        },
        "date": 1797990664102,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.36,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.86,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9994,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.17,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.2 MiB, error=0.3%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.22,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.1 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.39,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=16.8 MiB, error=2.4%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.52,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.2 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.1,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.0 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.67,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.7 MiB, error=0.2%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Yash Verma",
            "username": "yashdotrv",
            "email": "yashraj.dns@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "77bd95b05419e17832c1522004a6b2d3db39866a",
          "message": "fix(engine): preserve requested Shutdown deadline when upstream closes after drain (#5043)\n\n## Related issue\n\n* Fixes #4998\n\n# Change summary\n\nFixes a bug in `InboxCore::recv_with_policy`\n(`rust/otap-dataflow/crates/engine/src/message.rs`) where calling\n`recv_when(false)` after queued `pdata` drained and upstream closed\nreplaced a latched (or queued) `NodeControlMsg::Shutdown` deadline with\na synthetic 1-second `\"pdata channel closed\"` deadline:\n\n- Moved the eager `!accept_pdata` closed-`pdata_rx` check out of the top\nof the `recv_with_policy` loop into the normal-mode section after\n`control_rx.try_recv()`.\n- Latched shutdowns (`shutting_down_deadline.is_some()`) now always\ncomplete via `shutdown_drain_complete()` and return `pending_shutdown`\nwith the originally requested deadline and reason.\n- Queued `Shutdown` messages in `control_rx` are read before checking\n`pdata_rx` closure, while unscheduled upstream closures without a\n`Shutdown` continue to emit `closed_pdata_shutdown()`.\n- Tightened `exporter_inbox_waits_for_upstream_closure_before_shutdown`\nto assert the returned `deadline` and `reason`, and added tests for\n150ms shutdown deadline preservation after drain/closure and when\n`pdata_tx` closes before `recv_when(false)`.\n\n\n## Validation\n\nRan inside `rust/otap-dataflow`:\n- cargo test --locked -p otel-arrow-dfe-engine --lib, and cargo fmt\n--check\n- cargo clippy --locked -p otel-arrow-dfe-engine --all-targets\n--all-features\n\n## User-facing changes\n\nShutdown deadlines requested for nodes using `recv_when(false)` (such as\nexporters draining during shutdown) are no longer extended to 1 second\nwhen the upstream `pdata` channel closes after drain (recorded in\n`rust/otap-dataflow/.chloggen/engine-inbox-shutdown-deadline.yaml`).\n\n---------\n\nCo-authored-by: Joshua MacDonald <jmacd@users.noreply.github.com>",
          "timestamp": "2026-12-23T14:40:58Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/77bd95b05419e17832c1522004a6b2d3db39866a"
        },
        "date": 1798047366159,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.55,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.87,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9987,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.17,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.4 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 14.78,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=3.4%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.54,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=2.9%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.72,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=1.1%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.6,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.4 MiB, error=0.6%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.13,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.3 MiB, error=0.4%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Yash Verma",
            "username": "yashdotrv",
            "email": "yashraj.dns@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "77bd95b05419e17832c1522004a6b2d3db39866a",
          "message": "fix(engine): preserve requested Shutdown deadline when upstream closes after drain (#5043)\n\n## Related issue\n\n* Fixes #4998\n\n# Change summary\n\nFixes a bug in `InboxCore::recv_with_policy`\n(`rust/otap-dataflow/crates/engine/src/message.rs`) where calling\n`recv_when(false)` after queued `pdata` drained and upstream closed\nreplaced a latched (or queued) `NodeControlMsg::Shutdown` deadline with\na synthetic 1-second `\"pdata channel closed\"` deadline:\n\n- Moved the eager `!accept_pdata` closed-`pdata_rx` check out of the top\nof the `recv_with_policy` loop into the normal-mode section after\n`control_rx.try_recv()`.\n- Latched shutdowns (`shutting_down_deadline.is_some()`) now always\ncomplete via `shutdown_drain_complete()` and return `pending_shutdown`\nwith the originally requested deadline and reason.\n- Queued `Shutdown` messages in `control_rx` are read before checking\n`pdata_rx` closure, while unscheduled upstream closures without a\n`Shutdown` continue to emit `closed_pdata_shutdown()`.\n- Tightened `exporter_inbox_waits_for_upstream_closure_before_shutdown`\nto assert the returned `deadline` and `reason`, and added tests for\n150ms shutdown deadline preservation after drain/closure and when\n`pdata_tx` closes before `recv_when(false)`.\n\n\n## Validation\n\nRan inside `rust/otap-dataflow`:\n- cargo test --locked -p otel-arrow-dfe-engine --lib, and cargo fmt\n--check\n- cargo clippy --locked -p otel-arrow-dfe-engine --all-targets\n--all-features\n\n## User-facing changes\n\nShutdown deadlines requested for nodes using `recv_when(false)` (such as\nexporters draining during shutdown) are no longer extended to 1 second\nwhen the upstream `pdata` channel closes after drain (recorded in\n`rust/otap-dataflow/.chloggen/engine-inbox-shutdown-deadline.yaml`).\n\n---------\n\nCo-authored-by: Joshua MacDonald <jmacd@users.noreply.github.com>",
          "timestamp": "2026-12-23T14:40:58Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/77bd95b05419e17832c1522004a6b2d3db39866a"
        },
        "date": 1798076760948,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.81,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.85,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9966,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.65,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.7 MiB, error=0.1%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 14.88,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.5 MiB, error=4.2%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.99,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.2 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.73,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.6 MiB, error=5.1%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.35,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.4 MiB, error=0.3%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.86,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.0 MiB, error=0.4%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Yash Verma",
            "username": "yashdotrv",
            "email": "yashraj.dns@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "77bd95b05419e17832c1522004a6b2d3db39866a",
          "message": "fix(engine): preserve requested Shutdown deadline when upstream closes after drain (#5043)\n\n## Related issue\n\n* Fixes #4998\n\n# Change summary\n\nFixes a bug in `InboxCore::recv_with_policy`\n(`rust/otap-dataflow/crates/engine/src/message.rs`) where calling\n`recv_when(false)` after queued `pdata` drained and upstream closed\nreplaced a latched (or queued) `NodeControlMsg::Shutdown` deadline with\na synthetic 1-second `\"pdata channel closed\"` deadline:\n\n- Moved the eager `!accept_pdata` closed-`pdata_rx` check out of the top\nof the `recv_with_policy` loop into the normal-mode section after\n`control_rx.try_recv()`.\n- Latched shutdowns (`shutting_down_deadline.is_some()`) now always\ncomplete via `shutdown_drain_complete()` and return `pending_shutdown`\nwith the originally requested deadline and reason.\n- Queued `Shutdown` messages in `control_rx` are read before checking\n`pdata_rx` closure, while unscheduled upstream closures without a\n`Shutdown` continue to emit `closed_pdata_shutdown()`.\n- Tightened `exporter_inbox_waits_for_upstream_closure_before_shutdown`\nto assert the returned `deadline` and `reason`, and added tests for\n150ms shutdown deadline preservation after drain/closure and when\n`pdata_tx` closes before `recv_when(false)`.\n\n\n## Validation\n\nRan inside `rust/otap-dataflow`:\n- cargo test --locked -p otel-arrow-dfe-engine --lib, and cargo fmt\n--check\n- cargo clippy --locked -p otel-arrow-dfe-engine --all-targets\n--all-features\n\n## User-facing changes\n\nShutdown deadlines requested for nodes using `recv_when(false)` (such as\nexporters draining during shutdown) are no longer extended to 1 second\nwhen the upstream `pdata` channel closes after drain (recorded in\n`rust/otap-dataflow/.chloggen/engine-inbox-shutdown-deadline.yaml`).\n\n---------\n\nCo-authored-by: Joshua MacDonald <jmacd@users.noreply.github.com>",
          "timestamp": "2026-12-23T14:40:58Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/77bd95b05419e17832c1522004a6b2d3db39866a"
        },
        "date": 1798133710173,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 14.47,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.8,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9985,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.91,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.3 MiB, error=2.4%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.8,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=16.1 MiB, error=1.7%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.89,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.7 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.99,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.8 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.79,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.2 MiB, error=2.0%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 39.66,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.0 MiB, error=0.8%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Yash Verma",
            "username": "yashdotrv",
            "email": "yashraj.dns@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "77bd95b05419e17832c1522004a6b2d3db39866a",
          "message": "fix(engine): preserve requested Shutdown deadline when upstream closes after drain (#5043)\n\n## Related issue\n\n* Fixes #4998\n\n# Change summary\n\nFixes a bug in `InboxCore::recv_with_policy`\n(`rust/otap-dataflow/crates/engine/src/message.rs`) where calling\n`recv_when(false)` after queued `pdata` drained and upstream closed\nreplaced a latched (or queued) `NodeControlMsg::Shutdown` deadline with\na synthetic 1-second `\"pdata channel closed\"` deadline:\n\n- Moved the eager `!accept_pdata` closed-`pdata_rx` check out of the top\nof the `recv_with_policy` loop into the normal-mode section after\n`control_rx.try_recv()`.\n- Latched shutdowns (`shutting_down_deadline.is_some()`) now always\ncomplete via `shutdown_drain_complete()` and return `pending_shutdown`\nwith the originally requested deadline and reason.\n- Queued `Shutdown` messages in `control_rx` are read before checking\n`pdata_rx` closure, while unscheduled upstream closures without a\n`Shutdown` continue to emit `closed_pdata_shutdown()`.\n- Tightened `exporter_inbox_waits_for_upstream_closure_before_shutdown`\nto assert the returned `deadline` and `reason`, and added tests for\n150ms shutdown deadline preservation after drain/closure and when\n`pdata_tx` closes before `recv_when(false)`.\n\n\n## Validation\n\nRan inside `rust/otap-dataflow`:\n- cargo test --locked -p otel-arrow-dfe-engine --lib, and cargo fmt\n--check\n- cargo clippy --locked -p otel-arrow-dfe-engine --all-targets\n--all-features\n\n## User-facing changes\n\nShutdown deadlines requested for nodes using `recv_when(false)` (such as\nexporters draining during shutdown) are no longer extended to 1 second\nwhen the upstream `pdata` channel closes after drain (recorded in\n`rust/otap-dataflow/.chloggen/engine-inbox-shutdown-deadline.yaml`).\n\n---------\n\nCo-authored-by: Joshua MacDonald <jmacd@users.noreply.github.com>",
          "timestamp": "2026-12-23T14:40:58Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/77bd95b05419e17832c1522004a6b2d3db39866a"
        },
        "date": 1798163159338,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.66,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.85,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9979,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 15.13,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.5 MiB, error=4.1%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 14.56,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.4 MiB, error=5.5%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.21,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.1 MiB, error=0.8%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.61,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.14,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.3 MiB, error=0.5%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.94,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.9 MiB, error=0.1%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Yash Verma",
            "username": "yashdotrv",
            "email": "yashraj.dns@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "77bd95b05419e17832c1522004a6b2d3db39866a",
          "message": "fix(engine): preserve requested Shutdown deadline when upstream closes after drain (#5043)\n\n## Related issue\n\n* Fixes #4998\n\n# Change summary\n\nFixes a bug in `InboxCore::recv_with_policy`\n(`rust/otap-dataflow/crates/engine/src/message.rs`) where calling\n`recv_when(false)` after queued `pdata` drained and upstream closed\nreplaced a latched (or queued) `NodeControlMsg::Shutdown` deadline with\na synthetic 1-second `\"pdata channel closed\"` deadline:\n\n- Moved the eager `!accept_pdata` closed-`pdata_rx` check out of the top\nof the `recv_with_policy` loop into the normal-mode section after\n`control_rx.try_recv()`.\n- Latched shutdowns (`shutting_down_deadline.is_some()`) now always\ncomplete via `shutdown_drain_complete()` and return `pending_shutdown`\nwith the originally requested deadline and reason.\n- Queued `Shutdown` messages in `control_rx` are read before checking\n`pdata_rx` closure, while unscheduled upstream closures without a\n`Shutdown` continue to emit `closed_pdata_shutdown()`.\n- Tightened `exporter_inbox_waits_for_upstream_closure_before_shutdown`\nto assert the returned `deadline` and `reason`, and added tests for\n150ms shutdown deadline preservation after drain/closure and when\n`pdata_tx` closes before `recv_when(false)`.\n\n\n## Validation\n\nRan inside `rust/otap-dataflow`:\n- cargo test --locked -p otel-arrow-dfe-engine --lib, and cargo fmt\n--check\n- cargo clippy --locked -p otel-arrow-dfe-engine --all-targets\n--all-features\n\n## User-facing changes\n\nShutdown deadlines requested for nodes using `recv_when(false)` (such as\nexporters draining during shutdown) are no longer extended to 1 second\nwhen the upstream `pdata` channel closes after drain (recorded in\n`rust/otap-dataflow/.chloggen/engine-inbox-shutdown-deadline.yaml`).\n\n---------\n\nCo-authored-by: Joshua MacDonald <jmacd@users.noreply.github.com>",
          "timestamp": "2026-12-23T14:40:58Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/77bd95b05419e17832c1522004a6b2d3db39866a"
        },
        "date": 1798220150845,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 14.14,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.82,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.995,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.48,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=15.0 MiB, error=3.3%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.28,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.8 MiB, error=3.1%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.46,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.4 MiB, error=5.8%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.43,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.7 MiB, error=3.4%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.85,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.3 MiB, error=2.0%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.06,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.4 MiB, error=0.9%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "ayoubkdib",
            "username": "ayoubkdib",
            "email": "103065484+ayoubkdib@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "3f75d6bb6cf85a1079de17c21fdfd3f42303a91e",
          "message": "fix(otap): keep the active TLS server identity on a mismatched reload (#5198)\n\n# Change summary\n\n**Depends on #5197.** Only the last commit is new in this PR.\n\nFile-backed TLS servers now check that the certificate and private key\nmatch when they load.\n\n- **Reloads:** if a replacement pair is proven not to match, it is\nrejected, the current identity stays active, and the reload is retried.\nPreviously the mismatched pair was activated and every handshake on that\nlistener failed.\n- **Startup is unchanged:** a mismatched pair is still accepted, as\nbefore, and the warning `tls.server_keys_match.failed` is logged.\n- **Legacy X.509 v1/v2 certificates keep working.** WebPKI cannot parse\nthem, so the check compares the key with the certificate's independently\nparsed public key.\n- If the check is inconclusive (for example, a provider that cannot\nexpose the public key and has no usable signature scheme), the pair is\naccepted as before.\n\nThe client-side match check now shares this code and logs its skip\nevents as `tls.keys_match.skipped` with a `context` attribute.\n\n## Related issue\n\n* Related to #4165.\n\n## Validation\n\n- `cargo fmt --check`; clippy `-D warnings` (default and\n`crypto-openssl`); `cargo xtask semconv-check`;\n`entity-signal-graph.svg` matches `cargo xtask semconv-graph`.\n`otel-arrow-dfe-otap` tests pass with each crypto provider (ring,\nOpenSSL, AWS-LC, SymCrypt): 457 each.\nadmin-api/contrib-extensions/controller (OpenSSL): 532. config: 447.\n- New tests: a mismatched reload keeps the accepted pair and later\nrecovers; mismatched startup is accepted; a legacy X.509 v1 identity\nloads, rotates, rejects a mismatched reload, and completes a TLS\nhandshake; the signature probe handles legacy and WebPKI-unparseable\nleaves.\n\n## User-facing changes\n\n- A server reload with a certificate/key pair proven not to match is\nrejected, and the current identity stays active.\n- New warning event `tls.server_keys_match.failed` at startup for a pair\nthat fails the match check.\n- Changelog: `.chloggen/tls-server-key-match.yaml`.\n\nCo-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>\nCopilot-Session: 2630596a-c125-4697-ba20-b7e5805f590b",
          "timestamp": "2026-12-26T00:48:02Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/3f75d6bb6cf85a1079de17c21fdfd3f42303a91e"
        },
        "date": 1798249537592,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.54,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.86,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9975,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.16,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.4 MiB, error=1.7%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.57,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=1.9%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.49,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=2.8%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 19.57,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=4.5%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.72,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.4 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.16,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.2 MiB, error=0.1%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "ayoubkdib",
            "username": "ayoubkdib",
            "email": "103065484+ayoubkdib@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "3f75d6bb6cf85a1079de17c21fdfd3f42303a91e",
          "message": "fix(otap): keep the active TLS server identity on a mismatched reload (#5198)\n\n# Change summary\n\n**Depends on #5197.** Only the last commit is new in this PR.\n\nFile-backed TLS servers now check that the certificate and private key\nmatch when they load.\n\n- **Reloads:** if a replacement pair is proven not to match, it is\nrejected, the current identity stays active, and the reload is retried.\nPreviously the mismatched pair was activated and every handshake on that\nlistener failed.\n- **Startup is unchanged:** a mismatched pair is still accepted, as\nbefore, and the warning `tls.server_keys_match.failed` is logged.\n- **Legacy X.509 v1/v2 certificates keep working.** WebPKI cannot parse\nthem, so the check compares the key with the certificate's independently\nparsed public key.\n- If the check is inconclusive (for example, a provider that cannot\nexpose the public key and has no usable signature scheme), the pair is\naccepted as before.\n\nThe client-side match check now shares this code and logs its skip\nevents as `tls.keys_match.skipped` with a `context` attribute.\n\n## Related issue\n\n* Related to #4165.\n\n## Validation\n\n- `cargo fmt --check`; clippy `-D warnings` (default and\n`crypto-openssl`); `cargo xtask semconv-check`;\n`entity-signal-graph.svg` matches `cargo xtask semconv-graph`.\n`otel-arrow-dfe-otap` tests pass with each crypto provider (ring,\nOpenSSL, AWS-LC, SymCrypt): 457 each.\nadmin-api/contrib-extensions/controller (OpenSSL): 532. config: 447.\n- New tests: a mismatched reload keeps the accepted pair and later\nrecovers; mismatched startup is accepted; a legacy X.509 v1 identity\nloads, rotates, rejects a mismatched reload, and completes a TLS\nhandshake; the signature probe handles legacy and WebPKI-unparseable\nleaves.\n\n## User-facing changes\n\n- A server reload with a certificate/key pair proven not to match is\nrejected, and the current identity stays active.\n- New warning event `tls.server_keys_match.failed` at startup for a pair\nthat fails the match check.\n- Changelog: `.chloggen/tls-server-key-match.yaml`.\n\nCo-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>\nCopilot-Session: 2630596a-c125-4697-ba20-b7e5805f590b",
          "timestamp": "2026-12-26T00:48:02Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/3f75d6bb6cf85a1079de17c21fdfd3f42303a91e"
        },
        "date": 1798306403184,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.75,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.82,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9986,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 13.99,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.6 MiB, error=4.1%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.34,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.4 MiB, error=0.4%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.55,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.0 MiB, error=2.9%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.57,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.3 MiB, error=1.2%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.91,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=26.9 MiB, error=0.0%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.1 MiB, error=0.2%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "ayoubkdib",
            "username": "ayoubkdib",
            "email": "103065484+ayoubkdib@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "3f75d6bb6cf85a1079de17c21fdfd3f42303a91e",
          "message": "fix(otap): keep the active TLS server identity on a mismatched reload (#5198)\n\n# Change summary\n\n**Depends on #5197.** Only the last commit is new in this PR.\n\nFile-backed TLS servers now check that the certificate and private key\nmatch when they load.\n\n- **Reloads:** if a replacement pair is proven not to match, it is\nrejected, the current identity stays active, and the reload is retried.\nPreviously the mismatched pair was activated and every handshake on that\nlistener failed.\n- **Startup is unchanged:** a mismatched pair is still accepted, as\nbefore, and the warning `tls.server_keys_match.failed` is logged.\n- **Legacy X.509 v1/v2 certificates keep working.** WebPKI cannot parse\nthem, so the check compares the key with the certificate's independently\nparsed public key.\n- If the check is inconclusive (for example, a provider that cannot\nexpose the public key and has no usable signature scheme), the pair is\naccepted as before.\n\nThe client-side match check now shares this code and logs its skip\nevents as `tls.keys_match.skipped` with a `context` attribute.\n\n## Related issue\n\n* Related to #4165.\n\n## Validation\n\n- `cargo fmt --check`; clippy `-D warnings` (default and\n`crypto-openssl`); `cargo xtask semconv-check`;\n`entity-signal-graph.svg` matches `cargo xtask semconv-graph`.\n`otel-arrow-dfe-otap` tests pass with each crypto provider (ring,\nOpenSSL, AWS-LC, SymCrypt): 457 each.\nadmin-api/contrib-extensions/controller (OpenSSL): 532. config: 447.\n- New tests: a mismatched reload keeps the accepted pair and later\nrecovers; mismatched startup is accepted; a legacy X.509 v1 identity\nloads, rotates, rejects a mismatched reload, and completes a TLS\nhandshake; the signature probe handles legacy and WebPKI-unparseable\nleaves.\n\n## User-facing changes\n\n- A server reload with a certificate/key pair proven not to match is\nrejected, and the current identity stays active.\n- New warning event `tls.server_keys_match.failed` at startup for a pair\nthat fails the match check.\n- Changelog: `.chloggen/tls-server-key-match.yaml`.\n\nCo-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>\nCopilot-Session: 2630596a-c125-4697-ba20-b7e5805f590b",
          "timestamp": "2026-12-26T00:48:02Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/3f75d6bb6cf85a1079de17c21fdfd3f42303a91e"
        },
        "date": 1798336068723,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.62,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.86,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9995,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.87,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.5 MiB, error=2.6%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.08,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.3 MiB, error=1.7%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.86,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.1 MiB, error=1.2%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.64,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=0.6%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.31,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.4 MiB, error=0.4%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.24,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.2 MiB, error=0.1%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "ayoubkdib",
            "username": "ayoubkdib",
            "email": "103065484+ayoubkdib@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "3f75d6bb6cf85a1079de17c21fdfd3f42303a91e",
          "message": "fix(otap): keep the active TLS server identity on a mismatched reload (#5198)\n\n# Change summary\n\n**Depends on #5197.** Only the last commit is new in this PR.\n\nFile-backed TLS servers now check that the certificate and private key\nmatch when they load.\n\n- **Reloads:** if a replacement pair is proven not to match, it is\nrejected, the current identity stays active, and the reload is retried.\nPreviously the mismatched pair was activated and every handshake on that\nlistener failed.\n- **Startup is unchanged:** a mismatched pair is still accepted, as\nbefore, and the warning `tls.server_keys_match.failed` is logged.\n- **Legacy X.509 v1/v2 certificates keep working.** WebPKI cannot parse\nthem, so the check compares the key with the certificate's independently\nparsed public key.\n- If the check is inconclusive (for example, a provider that cannot\nexpose the public key and has no usable signature scheme), the pair is\naccepted as before.\n\nThe client-side match check now shares this code and logs its skip\nevents as `tls.keys_match.skipped` with a `context` attribute.\n\n## Related issue\n\n* Related to #4165.\n\n## Validation\n\n- `cargo fmt --check`; clippy `-D warnings` (default and\n`crypto-openssl`); `cargo xtask semconv-check`;\n`entity-signal-graph.svg` matches `cargo xtask semconv-graph`.\n`otel-arrow-dfe-otap` tests pass with each crypto provider (ring,\nOpenSSL, AWS-LC, SymCrypt): 457 each.\nadmin-api/contrib-extensions/controller (OpenSSL): 532. config: 447.\n- New tests: a mismatched reload keeps the accepted pair and later\nrecovers; mismatched startup is accepted; a legacy X.509 v1 identity\nloads, rotates, rejects a mismatched reload, and completes a TLS\nhandshake; the signature probe handles legacy and WebPKI-unparseable\nleaves.\n\n## User-facing changes\n\n- A server reload with a certificate/key pair proven not to match is\nrejected, and the current identity stays active.\n- New warning event `tls.server_keys_match.failed` at startup for a pair\nthat fails the match check.\n- Changelog: `.chloggen/tls-server-key-match.yaml`.\n\nCo-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>\nCopilot-Session: 2630596a-c125-4697-ba20-b7e5805f590b",
          "timestamp": "2026-12-26T00:48:02Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/3f75d6bb6cf85a1079de17c21fdfd3f42303a91e"
        },
        "date": 1798393122630,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.38,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.86,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.999,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.52,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.2 MiB, error=1.9%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 14.75,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.1 MiB, error=2.4%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.98,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=16.8 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 19.91,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.3 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.57,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.2 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.8,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.9 MiB, error=0.3%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "ayoubkdib",
            "username": "ayoubkdib",
            "email": "103065484+ayoubkdib@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "3f75d6bb6cf85a1079de17c21fdfd3f42303a91e",
          "message": "fix(otap): keep the active TLS server identity on a mismatched reload (#5198)\n\n# Change summary\n\n**Depends on #5197.** Only the last commit is new in this PR.\n\nFile-backed TLS servers now check that the certificate and private key\nmatch when they load.\n\n- **Reloads:** if a replacement pair is proven not to match, it is\nrejected, the current identity stays active, and the reload is retried.\nPreviously the mismatched pair was activated and every handshake on that\nlistener failed.\n- **Startup is unchanged:** a mismatched pair is still accepted, as\nbefore, and the warning `tls.server_keys_match.failed` is logged.\n- **Legacy X.509 v1/v2 certificates keep working.** WebPKI cannot parse\nthem, so the check compares the key with the certificate's independently\nparsed public key.\n- If the check is inconclusive (for example, a provider that cannot\nexpose the public key and has no usable signature scheme), the pair is\naccepted as before.\n\nThe client-side match check now shares this code and logs its skip\nevents as `tls.keys_match.skipped` with a `context` attribute.\n\n## Related issue\n\n* Related to #4165.\n\n## Validation\n\n- `cargo fmt --check`; clippy `-D warnings` (default and\n`crypto-openssl`); `cargo xtask semconv-check`;\n`entity-signal-graph.svg` matches `cargo xtask semconv-graph`.\n`otel-arrow-dfe-otap` tests pass with each crypto provider (ring,\nOpenSSL, AWS-LC, SymCrypt): 457 each.\nadmin-api/contrib-extensions/controller (OpenSSL): 532. config: 447.\n- New tests: a mismatched reload keeps the accepted pair and later\nrecovers; mismatched startup is accepted; a legacy X.509 v1 identity\nloads, rotates, rejects a mismatched reload, and completes a TLS\nhandshake; the signature probe handles legacy and WebPKI-unparseable\nleaves.\n\n## User-facing changes\n\n- A server reload with a certificate/key pair proven not to match is\nrejected, and the current identity stays active.\n- New warning event `tls.server_keys_match.failed` at startup for a pair\nthat fails the match check.\n- Changelog: `.chloggen/tls-server-key-match.yaml`.\n\nCo-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>\nCopilot-Session: 2630596a-c125-4697-ba20-b7e5805f590b",
          "timestamp": "2026-12-26T00:48:02Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/3f75d6bb6cf85a1079de17c21fdfd3f42303a91e"
        },
        "date": 1798422455462,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.5,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.86,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9967,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 13.88,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.4 MiB, error=3.4%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 14.67,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.2 MiB, error=3.7%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.45,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=16.9 MiB, error=3.0%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.5,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.4 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 28.06,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.2 MiB, error=3.0%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.49,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.0 MiB, error=1.2%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "renovate[bot]",
            "username": "renovate[bot]",
            "email": "29139614+renovate[bot]@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "5708e1119d5731aa5c1ce48c0edd5877b5f01ee1",
          "message": "chore(deps): update python:3.15-slim docker digest to 0f67aa5 (#5263)\n\n> [!IMPORTANT]\nMend-hosted Renovate will be moving to a proxy for Maven Central in\nearly 2027.\n>\n>Learn more [about why we're making the change, and the dates we're\ncurrently targeting in the announcement\nthread](https://redirect.github.com/renovatebot/renovate/discussions/48599).\n<hr>\n\nThis PR contains the following updates:\n\n| Package | Type | Update | Change |\n|---|---|---|---|\n| [python](https://hub.docker.com/_/python)\n([source](https://redirect.github.com/docker-library/python)) | final |\ndigest | `b70a7fb` → `0f67aa5` |\n\nFor interpreter upgrades, regenerate all three Python lockfiles with the\ntarget Python using the command in each header, include any required\ncompanion dependency upgrades, and verify compatibility before merging.\n\n---\n\n### Configuration\n\n📅 **Schedule**: (UTC)\n\n- Branch creation\n  - \"before 8am on Friday\"\n- Automerge\n  - At any time (no schedule defined)\n\n🚦 **Automerge**: Disabled by config. Please merge this manually once you\nare satisfied.\n\n♻ **Rebasing**: Whenever PR becomes conflicted, or you tick the\nrebase/retry checkbox.\n\n🔕 **Ignore**: Close this PR and you won't be reminded about this update\nagain.\n\n---\n\n- [ ] <!-- rebase-check -->If you want to rebase/retry this PR, check\nthis box\n\n---\n\nThis PR was generated by [Mend Renovate](https://mend.io/renovate/).\nView the [repository job\nlog](https://developer.mend.io/github/open-telemetry/otel-arrow).\n\n<!--renovate-debug:eyJjcmVhdGVkSW5WZXIiOiI0NS40Ny4xIiwibGFiZWxzIjpbImRlcGVuZGVuY2llcyJdLCJ0YXJnZXRCcmFuY2giOiJtYWluIiwidXBkYXRlZEluVmVyIjoiNDUuNDcuMSJ9-->\n\nCo-authored-by: renovate[bot] <29139614+renovate[bot]@users.noreply.github.com>",
          "timestamp": "2026-12-28T16:25:54Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/5708e1119d5731aa5c1ce48c0edd5877b5f01ee1"
        },
        "date": 1798479271548,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.95,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.85,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9996,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.66,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.8 MiB, error=1.0%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.61,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.7 MiB, error=0.3%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.34,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.4 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.18,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.8 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.51,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.6 MiB, error=0.5%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.29,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.3 MiB, error=0.1%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Pritish Nahar",
            "username": "pritishnahar95",
            "email": "pritishnahar@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "4ef156d23e7c28381769f8024f18561bdfdd899e",
          "message": "docs(otap-dataflow): add a shared TLS configuration and behavior doc (#5259)\n\n# Change summary\n\nAdd a shared guide to TLS configuration in the OTAP Dataflow Engine. It\ncovers common server and client settings, which components pick up\nchanges to TLS files, and how to mount those files from Kubernetes\nSecrets or ConfigMaps.\n\nLink component docs to the guide and remove duplicate field tables from\nthe ClickHouse exporter and OAuth2 extension READMEs. Keep\ncomponent-specific examples and caveats in place.\n\n## Related issue\n\nCloses #5250\n\n## Validation\n\n- Markdown lint passed for all 15 changed files.\n- Verified 32 relative links and their anchors to or from the new guide.\n- `git diff --check` passed.\n\n## User-facing changes\n\nDocumentation only. No runtime behavior changes.",
          "timestamp": "2026-12-28T21:25:16Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/4ef156d23e7c28381769f8024f18561bdfdd899e"
        },
        "date": 1798509037385,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.72,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.85,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9994,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.43,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.6 MiB, error=1.0%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.32,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.4 MiB, error=0.6%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.43,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.1 MiB, error=1.9%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.22,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=1.3%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.52,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.3 MiB, error=1.0%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.69,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.8 MiB, error=0.2%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Pritish Nahar",
            "username": "pritishnahar95",
            "email": "pritishnahar@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "4ef156d23e7c28381769f8024f18561bdfdd899e",
          "message": "docs(otap-dataflow): add a shared TLS configuration and behavior doc (#5259)\n\n# Change summary\n\nAdd a shared guide to TLS configuration in the OTAP Dataflow Engine. It\ncovers common server and client settings, which components pick up\nchanges to TLS files, and how to mount those files from Kubernetes\nSecrets or ConfigMaps.\n\nLink component docs to the guide and remove duplicate field tables from\nthe ClickHouse exporter and OAuth2 extension READMEs. Keep\ncomponent-specific examples and caveats in place.\n\n## Related issue\n\nCloses #5250\n\n## Validation\n\n- Markdown lint passed for all 15 changed files.\n- Verified 32 relative links and their anchors to or from the new guide.\n- `git diff --check` passed.\n\n## User-facing changes\n\nDocumentation only. No runtime behavior changes.",
          "timestamp": "2026-12-28T21:25:16Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/4ef156d23e7c28381769f8024f18561bdfdd899e"
        },
        "date": 1798565673554,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.18,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.9,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9999,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.05,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.1 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.19,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.0 MiB, error=1.4%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.61,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=16.8 MiB, error=1.1%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.41,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.4 MiB, error=0.1%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.52,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.6 MiB, error=0.2%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 42.02,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=42.0 MiB, error=0.1%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "ayoubkdib",
            "username": "ayoubkdib",
            "email": "103065484+ayoubkdib@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "2081d434aa004e677372fd0cd4445e311651c109",
          "message": "feat(otap): add opt-in strict local TLS identity validation (#5199)\n\n# Change summary\n\n**Depends on #5198.** Only the last commit is new in this PR.\n\nAdds `tls.strict_identity_validation` (default `false`) for receivers\nand exporters. When `true`, the local leaf certificate is validated on\nload and reload, and the identity is rejected if it:\n\n- is outside its validity dates (expired or not yet valid);\n- has a Key Usage extension without `digitalSignature`;\n- has an Extended Key Usage extension without the role's purpose (server\nor client authentication);\n- is X.509 v1/v2 (these cannot carry usage extensions);\n- has a private key that does not match the certificate. This now also\napplies to inline PEM identities and the tonic server path, including\nwhen the crypto provider cannot compare public keys directly.\n\nMissing usage extensions remain unrestricted. Peer certificate\nverification is unchanged, and an active identity is not shut down when\nit expires.\n\n**Default behavior is unchanged.** With the option off, these identities\nare still accepted, and `tls.identity.strict_validation_failed` is\nlogged as a warning.\n\n```yaml\ntls:\n  cert_file: /certs/server.crt\n  key_file: /certs/server.key\n  strict_identity_validation: true\n```\n\nHonored by receivers (tonic and rustls servers) and exporter client TLS,\nincluding client TLS hot reload. OpAMP, OAuth2 token clients, HTTPS\nproxy TLS, and the admin HTTP client are handled in the next PR.\nDocumentation: `docs/otlp-receiver.md` (\"Local TLS Identity\nValidation\").\n\n> **Note:** If this merges before the next PR, those remaining clients\nignore the option until it lands. Turning the option on before the next\nPR merges is not recommended; it would enforce validation for receivers\nand exporters only. Check for `tls.identity.strict_validation_failed`\nwarnings before turning it on.\n\n## Related issue\n\n* Related to #4165.\n\n## Validation\n\n- `cargo fmt --check`; clippy `-D warnings` (default and\n`crypto-openssl`); `cargo xtask semconv-check`;\n`entity-signal-graph.svg` matches `cargo xtask semconv-graph`.\n`otel-arrow-dfe-otap` tests pass with each crypto provider (ring,\nOpenSSL, AWS-LC, SymCrypt): 469 each.\nadmin-api/contrib-extensions/controller (OpenSSL): 532. config: 448.\n- New tests: strict rejection of expired, not-yet-valid, wrong-KU,\nwrong-EKU, malformed-usage, legacy, and mismatched identities on every\nserver path; recovery after a corrected rotation; default-mode\nacceptance of the same identities; real TLS handshakes for client and\nserver identities.\n\n## User-facing changes\n\n- New optional `strict_identity_validation` field in TLS configuration\n(default `false`; omitted from serialized output when `false`).\n- New warning event `tls.identity.strict_validation_failed` in default\nmode.\n- Changelog: `.chloggen/tls-strict-identity-validation.yaml`.\n\n---------\n\nCo-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>\nCo-authored-by: Pritish Nahar <pritishnahar@gmail.com>\nCopilot-Session: 2630596a-c125-4697-ba20-b7e5805f590b",
          "timestamp": "2026-12-30T00:18:09Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/2081d434aa004e677372fd0cd4445e311651c109"
        },
        "date": 1798596158455,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.83,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.86,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9984,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.1,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.7 MiB, error=4.2%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 16.01,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.5 MiB, error=2.9%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.1,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.3 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.78,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.7 MiB, error=0.4%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.97,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.6 MiB, error=1.5%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 41.05,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=41.3 MiB, error=0.5%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Utkarsh Umesan Pillai",
            "username": "utpilla",
            "email": "66651184+utpilla@users.noreply.github.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "c83ab52f6e09a4418df869d8cac8eb5a42600952",
          "message": "chore(deps): update geneva-uploader to 0.10.1 (#5299)\n\n# Change summary\n\n> Chore PR? Open **Preview**, then [use the chore\ntemplate](?template=chore.md).\n\n<!--\nReplace with a 1 to 2 paragraph summary of the change.\nPut long tables, logs, or benchmarks in <details> blocks.\n-->\n\nUpdate `geneva-uploader` from 0.10.0 to\n[0.10.1](https://github.com/open-telemetry/opentelemetry-rust-contrib/blob/5c876bd7a55d9d138d22e8fac4efa1c6b7ceca97/opentelemetry-exporter-geneva/geneva-uploader/CHANGELOG.md#0101---2026-12-30).\nThe uploader now splits log and span uploads at 31 distinct schemas to\nkeep the `schemaIds` query value within 1 KiB.\n\n## Related issue\n\n<!--We highly recommend correlation of every PR to an issue-->\n\nNo separate tracking issue.\n\n## Validation\n\n<!--How did you confirm your change has the intended effect?-->\n\n<details><summary>334 Geneva tests passed; workspace checks\npending.</summary>\n\n- `cargo tree --locked --no-default-features --features\ngeneva,crypto-openssl -i geneva-uploader --edges normal` - passed,\nresolved 0.10.1.\n- `cargo tree --locked --target x86_64-pc-windows-msvc\n--no-default-features --features geneva,crypto-symcrypt -i\ngeneva-uploader --edges normal` - passed, resolved 0.10.1.\n- `cargo test --locked -p otel-arrow-dfe-contrib-nodes\n--no-default-features --features geneva-certificate-auth --lib geneva` -\n334 passed, 0 failed.\n- `python3 tools/sanitycheck.py` - passed.\n- `make chlog-validate` - passed.\n- `cargo xtask check` - in progress.\n- `git diff --check` - passed.\n\n</details>\n\n## User-facing changes\n\n<!--\nDescribe the impact, or write `None`.\nUser-facing changes require a `.chloggen/*.yaml` entry. If no entry is\nneeded,\ninclude `chore` in the PR title. Documentation-only changes are exempt.\n-->\n\nGeneva can send events with many distinct schemas across multiple\nrequests without a configuration change.\n\n---------\n\nSigned-off-by: Utkarsh Umesan Pillai <utpilla@users.noreply.github.com>\nCo-authored-by: Utkarsh Umesan Pillai <utpilla@users.noreply.github.com>\nCo-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>",
          "timestamp": "2026-12-30T03:42:35Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/c83ab52f6e09a4418df869d8cac8eb5a42600952"
        },
        "date": 1798652031121,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.86,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.83,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9997,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.79,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.7 MiB, error=0.7%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.68,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.5 MiB, error=1.1%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 17.03,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.2 MiB, error=0.8%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 20.46,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=0.1%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 26.89,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.1 MiB, error=0.9%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.52,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.4 MiB, error=0.3%"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Drew Relmas",
            "username": "drewrelmas",
            "email": "drewrelmas@gmail.com"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e117b4d94b86b80f602b725ef8270b9805e7ec2d",
          "message": "feat(telemetry): shared error.type attribute on boundary metrics (#5292)\n\n# Change summary\n\nShared receiver and exporter metrics can now carry one bounded\n`error.type` next to `outcome`, so failures can be broken down the same\nway across nodes. Each of the 14 categories has a fixed outcome (refused\n= another party said no; failure = everything else), and `error.type` is\nabsent on success and on failures a node has not classified yet.\n`receiver.received.*` also gains an optional `signal`, so requests\nrefused or failed before their signal is known (admission, auth,\nundecodable) are counted there instead of in per-receiver rejection\nmetrics.\n\nExisting `failed()` / `refused()` calls are unchanged, so no production\nnode changes behavior here; `exporter:error` (dev node) adopts it as the\nproof point.\n\n```text\nexporter.attempted.messages{signal, outcome, error.type?}\n\noutcome=success                         (no error.type)\noutcome=refused  [error.type=resource_exhausted] (refused categories only)\noutcome=failure  [error.type=timeout]   (failure categories only)\n```\n\nTelemetry macros gain `#[derive(AttributeGroupEnum)]` (each variant\nlists the attributes it renders via `#[attributes(...)]`, included in a\nset with `#[flatten]`) and native `Option<Enum>` fields, so invalid\n`outcome`/`error.type` pairs cannot be constructed. On the wire,\n`outcome` and `error.type` stay two separate semconv attributes;\ninternally they share one bucket axis for performance, because\nmeasurement sets preallocate a dense bucket per attribute combination\nand per node.\n\n### Taxonomy\n\n| Outcome | `error.type` |\n| --- | --- |\n| refused | `authentication`, `authorization`, `resource_exhausted`,\n`rejected` |\n| failure | `encoding`, `decoding`, `timeout`, `unavailable`,\n`transport`, `server_error`, `configuration`, `io`, `internal`, `_OTHER`\n|\n\n<details><summary>Attribute group declaration</summary>\n\nEach variant is one valid `outcome`/`error.type` pair, so invalid pairs\ncannot be constructed. Compile-time checks reject values outside a key's\nenum, duplicate rows, and keys rendered by more than one field.\n\n```rust\n#[derive(Debug, Clone, Copy, PartialEq, Eq, AttributeGroupEnum)]\n#[attribute_group(outcome = Outcome, error_type = ErrorType)]\npub enum OutcomeStatus {\n    #[attributes(outcome = \"success\")]\n    Success,\n    #[attributes(outcome = \"refused\")]\n    UnclassifiedRefusal,\n    #[attributes(outcome = \"failure\")]\n    UnclassifiedFailure,\n    #[attributes(outcome = \"refused\", error_type = \"authentication\")]\n    Authentication,\n    // ... one variant per error type\n    #[attributes(outcome = \"failure\", error_type = \"_OTHER\")]\n    Other,\n}\n\n#[attribute_set(item, measurement)]\npub struct SignalStatusAttributes {\n    pub signal: SignalType,       // 3 buckets\n    #[flatten]\n    pub status: OutcomeStatus,    // 17 buckets -> outcome + optional error.type\n}\n\n#[attribute_set(item, measurement)]\npub struct ErrorTypeAttributes {\n    pub error_type: Option<ErrorType>, // None renders no attribute\n}\n```\n\n</details>\n\n<details><summary>Why combine the buckets</summary>\n\nMeasurement sets store one preallocated bucket per attribute\ncombination, indexed by a dense number. Normally each attribute field is\nits own axis and buckets are the cross product. Here `outcome` and\n`error.type` are instead modeled as one field (`OutcomeStatus`) whose\nvariants each render one valid pair:\n\n```text\nIndependent axes (cross product)          Combined axis (one field)\noutcome x error.type                      OutcomeStatus\n---------------------------------         ---------------------------------\nsuccess  x {none, 14 types}  = 15         0  success          -> outcome=success\nrefused  x {none, 14 types}  = 15         1  UnclassifiedRefusal -> outcome=refused\nfailure  x {none, 14 types}  = 15         2  UnclassifiedFailure -> outcome=failure\n                               --         3  Authentication\n                               45         5  ResourceExhausted\n                                             -> outcome=refused, error.type=resource_exhausted\n                                          .. one per remaining error type\n                                          16 Other\n                                                              = 17\n```\n\nEach error type has a fixed outcome, so only its valid pair gets a\nbucket. The wire output is still two attributes; only the internal\nbucket index is shared.\n\n| Modeling | Status buckets | With `signal` (x3) |\n| --- | --- | --- |\n| Independent `outcome` (3) x optional `error.type` (15) | 45, of which\n28 can never be recorded (e.g. `success` + `timeout`, `refused` +\n`encoding`) | 135 |\n| Combined group (`success`, unclassified `refused`/`failure`, 14 typed)\n| 17, all reachable | 51 |\n\nEach bucket holds counters and, for `*.duration`, a histogram,\npreallocated in both the node and the telemetry registry, so the\ncombined axis avoids ~2.6x memory per node. Reporting is unaffected\nbecause only touched buckets are reported.\n\nCompared with today's 9 buckets (3 signals x 3 outcomes), each node\nstill preallocates 51 per shared set (68 for `receiver.received`, which\nadds an absent-signal row) whether or not it classifies errors yet; this\nbounded cost (tens of KB per node with detailed histograms) is the price\nof the attribute.\n\n</details>\n\n## Related issue\n\n* Part of #5289\n* Part of #5294\n\n## Validation\n\n- Unit and semconv tests\n\n</details>\n\n## User-facing changes\n\n- New optional `error.type` attribute on shared receiver/exporter\nmetrics; buckets appear only once nodes adopt it.\n- `exporter:error` emits `exporter.attempted.*` and accepts\n`error_type`.",
          "timestamp": "2026-12-31T00:08:35Z",
          "url": "https://github.com/open-telemetry/otel-arrow/commit/e117b4d94b86b80f602b725ef8270b9805e7ec2d"
        },
        "date": 1798681585457,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "idle_memory_constant_overhead_mib",
            "value": 13.9,
            "unit": "MiB",
            "extra": "Constant memory overhead (C in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_per_core_overhead_mib",
            "value": 0.83,
            "unit": "MiB",
            "extra": "Per-core memory overhead (R in Memory = C + N*R)"
          },
          {
            "name": "idle_memory_r_squared",
            "value": 0.9976,
            "unit": "",
            "extra": "Linear fit quality (R²); 1.0 = perfect linear scaling"
          },
          {
            "name": "idle_memory_1core_mib",
            "value": 14.24,
            "unit": "MiB",
            "extra": "Idle memory at 1 core(s); predicted=14.7 MiB, error=3.4%"
          },
          {
            "name": "idle_memory_2core_mib",
            "value": 15.57,
            "unit": "MiB",
            "extra": "Idle memory at 2 core(s); predicted=15.6 MiB, error=0.1%"
          },
          {
            "name": "idle_memory_4core_mib",
            "value": 16.91,
            "unit": "MiB",
            "extra": "Idle memory at 4 core(s); predicted=17.2 MiB, error=1.8%"
          },
          {
            "name": "idle_memory_8core_mib",
            "value": 21.4,
            "unit": "MiB",
            "extra": "Idle memory at 8 core(s); predicted=20.5 MiB, error=4.1%"
          },
          {
            "name": "idle_memory_16core_mib",
            "value": 27.3,
            "unit": "MiB",
            "extra": "Idle memory at 16 core(s); predicted=27.2 MiB, error=0.5%"
          },
          {
            "name": "idle_memory_32core_mib",
            "value": 40.19,
            "unit": "MiB",
            "extra": "Idle memory at 32 core(s); predicted=40.4 MiB, error=0.6%"
          }
        ]
      }
    ]
  }
}