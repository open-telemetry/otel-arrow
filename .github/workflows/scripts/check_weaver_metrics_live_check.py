#!/usr/bin/env python3
# Copyright The OpenTelemetry Authors
# SPDX-License-Identifier: Apache-2.0
"""Validate emitted internal metrics in a Weaver v2 live-check JSON report."""

import argparse
from collections import defaultdict
import json
from pathlib import Path
import sys
from typing import TextIO

LEVEL_RANK = {"violation": 3, "improvement": 2, "information": 1}
RANK_LABEL = {3: "violation", 2: "improvement", 1: "information", 0: "ok"}


def escape_workflow_command(msg: str) -> str:
    """Escape characters that can break GitHub Actions workflow commands."""
    return (
        " ".join(str(msg).split())
        .replace("%", "%25")
        .replace("\r", "%0D")
        .replace("\n", "%0A")
    )


def load_lines(path: Path) -> list[str]:
    """Read non-empty stripped lines from a newline-delimited file."""
    return [
        line.strip()
        for line in path.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


def validate_report(
    report_path: Path,
    declared_metrics: list[str],
    required_prefixes: list[str],
    summary_stream: TextIO | None = None,
    error_stream: TextIO | None = None,
) -> int:
    """Validate metric samples in a Weaver live-check report.

    Returns 0 when all observed metrics are declared in the registry, have zero
    violation findings across metric/datapoint/attribute/exemplar nodes, and
    cover every required prefix with at least one datapoint. Returns 1 otherwise.
    """
    err_out = error_stream if error_stream is not None else sys.stdout
    fail = 0

    def emit_error(msg: str) -> None:
        nonlocal fail
        fail = 1
        print(f"::error::{escape_workflow_command(msg)}", file=err_out)

    if not declared_metrics:
        emit_error("No declared metrics provided from semconv/registry/metrics/")
        return 1
    if not required_prefixes:
        emit_error("No required metric prefixes provided from semconv-live-check/internal-metrics.yaml")
        return 1

    try:
        with report_path.open(encoding="utf-8") as handle:
            data = json.load(handle)
    except (OSError, json.JSONDecodeError) as exc:
        emit_error(f"Failed to parse live-check report `{report_path}`: {exc}")
        return 1

    if not isinstance(data, dict) or not isinstance(data.get("samples"), list):
        emit_error("Live-check report is missing a valid 'samples' list")
        return 1

    expected_metrics = sorted(set(declared_metrics))
    expected_set = set(expected_metrics)
    counts: dict[str, int] = defaultdict(int)
    datapoint_counts: dict[str, int] = defaultdict(int)
    worst_rank: dict[str, int] = defaultdict(int)
    violations: dict[str, list[tuple[str, str]]] = defaultdict(list)
    seen_violations: dict[str, set[tuple[str, str]]] = defaultdict(set)

    def record_level(metric_name: str, level: object) -> None:
        if level is None:
            return
        if not isinstance(level, str) or level not in LEVEL_RANK:
            emit_error(
                f"metric `{metric_name}` has unexpected live-check advice level `{level}`"
            )
            return
        rank = LEVEL_RANK[level]
        if rank > worst_rank[metric_name]:
            worst_rank[metric_name] = rank

    def expect_list(metric_name: str, container: dict, field: str) -> list:
        value = container.get(field)
        if value is None:
            return []
        if not isinstance(value, list):
            emit_error(
                f"metric `{metric_name}` has non-list `{field}` in live-check report"
            )
            return []
        return value

    def record_result(
        metric_name: str, result: object, require_dict: bool = False
    ) -> None:
        if result is None:
            if require_dict:
                emit_error(
                    f"metric `{metric_name}` is missing `live_check_result` in live-check report"
                )
            return
        if not isinstance(result, dict):
            emit_error(
                f"metric `{metric_name}` has non-object `live_check_result` in live-check report"
            )
            return
        record_level(metric_name, result.get("highest_advice_level"))
        for adv in expect_list(metric_name, result, "all_advice"):
            if not isinstance(adv, dict):
                emit_error(
                    f"metric `{metric_name}` has non-object entry in `all_advice`"
                )
                continue
            level = adv.get("level")
            record_level(metric_name, level)
            if level == "violation":
                key = (
                    str(adv.get("id") or "unknown"),
                    " ".join(str(adv.get("message") or "").split()),
                )
                if key not in seen_violations[metric_name]:
                    seen_violations[metric_name].add(key)
                    violations[metric_name].append(key)

    for sample in data["samples"]:
        if not isinstance(sample, dict):
            emit_error("Live-check report contains non-object entry in `samples`")
            continue
        if "metric" not in sample or sample["metric"] is None:
            continue
        metric = sample["metric"]
        if not isinstance(metric, dict):
            emit_error("Live-check report contains non-object `metric` sample")
            continue
        name = metric.get("name")
        if not isinstance(name, str) or not name:
            emit_error("Live-check report contains metric sample with missing `name`")
            continue

        counts[name] += 1
        record_result(name, metric.get("live_check_result"), require_dict=True)
        for dp in expect_list(name, metric, "data_points"):
            if not isinstance(dp, dict):
                emit_error(f"metric `{name}` has non-object entry in `data_points`")
                continue
            datapoint_counts[name] += 1
            record_result(name, dp.get("live_check_result"))
            for attr in expect_list(name, dp, "attributes"):
                if not isinstance(attr, dict):
                    emit_error(f"metric `{name}` has non-object entry in `attributes`")
                    continue
                record_result(name, attr.get("live_check_result"))
            for exemplar in expect_list(name, dp, "exemplars"):
                if not isinstance(exemplar, dict):
                    emit_error(f"metric `{name}` has non-object entry in `exemplars`")
                    continue
                record_result(name, exemplar.get("live_check_result"))
                for f_attr in expect_list(name, exemplar, "filtered_attributes"):
                    if not isinstance(f_attr, dict):
                        emit_error(
                            f"metric `{name}` has non-object entry in `filtered_attributes`"
                        )
                        continue
                    record_result(name, f_attr.get("live_check_result"))

    observed_declared: list[str] = []
    observed_with_datapoints: list[str] = []
    summary_lines: list[str] = []

    for name in expected_metrics:
        count = counts.get(name, 0)
        if count == 0:
            continue
        dp_count = datapoint_counts.get(name, 0)
        observed_declared.append(name)
        if dp_count > 0:
            observed_with_datapoints.append(name)
        worst = RANK_LABEL[worst_rank.get(name, 0)]
        if worst == "violation":
            details = "; ".join(
                f"[{vid}] {msg}" for vid, msg in violations.get(name, [])[:5]
            )
            suffix = f": {details}" if details else ""
            emit_error(f"metric `{name}` has live-check violations{suffix}")
        summary_lines.append(f"| `{name}` | {count} | {dp_count} | {worst} |\n")

    for name in sorted(counts):
        if name not in expected_set:
            emit_error(
                f"Emitted metric `{name}` ({counts[name]} samples) is not declared in semconv/registry/metrics/"
            )
            summary_lines.append(
                f"| `{name}` | {counts[name]} | {datapoint_counts.get(name, 0)} | undeclared |\n"
            )

    if summary_stream is not None:
        summary_stream.write("\n## df_engine metrics live-check\n\n")
        summary_stream.write(
            "| Metric | Samples | Datapoints | Worst metric/datapoint advice |\n"
        )
        summary_stream.write("| --- | ---: | ---: | --- |\n")
        summary_stream.writelines(summary_lines)

    if not observed_declared:
        emit_error("Zero declared metrics were observed in the live-check report")
    else:
        for prefix in required_prefixes:
            if not any(name.startswith(prefix) for name in observed_with_datapoints):
                emit_error(
                    f"No declared metrics with prefix `{prefix}` and at least one datapoint were observed in the live-check report"
                )

    return fail


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--report", required=True, type=Path)
    parser.add_argument("--declared-metrics-file", required=True, type=Path)
    parser.add_argument("--required-prefixes-file", required=True, type=Path)
    parser.add_argument("--summary-file", type=Path)
    args = parser.parse_args(argv)

    declared_metrics = load_lines(args.declared_metrics_file)
    required_prefixes = load_lines(args.required_prefixes_file)

    if args.summary_file is not None:
        with args.summary_file.open("a", encoding="utf-8") as summary_handle:
            return validate_report(
                args.report, declared_metrics, required_prefixes, summary_handle
            )
    return validate_report(args.report, declared_metrics, required_prefixes)


if __name__ == "__main__":
    raise SystemExit(main())
