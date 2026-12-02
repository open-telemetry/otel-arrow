#!/usr/bin/env python3
"""
Aggregate repeated idle-state measurements into summary statistics.

Hosted CI runners are noisy, so a single datapoint is not trustworthy. This
script consumes the benchmark JSON produced by N repeated runs of the same
idle-state config and reports central-tendency and spread statistics
(median, p95, mean, stddev, coefficient of variation) for idle memory, along
with the spread of idle CPU and the measured observation window.

The memory coefficient of variation (CV = stddev / mean) is compared against
a threshold to give a *non-gating* memory-stability signal: it reports whether
the memory measurements were stable enough to be meaningful, without failing
the build. Idle CPU CV is reported for context only and does not affect the
verdict: an idle engine accrues only a few CPU-accounting ticks per window, so
its CV mostly reflects counting noise.

run_idle_state_variance.py calls `analyze` after collecting the repeated
runs. The script can also be run on its own against an existing directory.

Usage:
    python analyze_idle_state_variance.py <variance_dir> [output_json] [max_cv_percent] [expected_sample_count]

Where:
    <variance_dir>   Directory containing per-iteration subdirectories
                     (iter_01, iter_02, ...), each with a benchmark JSON file
                     that includes an "idle_ram_mib_avg" entry. Optional
                     "idle_cpu_percentage_avg" and "idle_test_duration"
                     entries are summarized when present.
    [output_json]    Optional path to write the aggregated summary JSON.
    [max_cv_percent] Optional memory CV threshold (percent) for the stability
                     signal. Defaults to 15.0. This is informational only.
    [expected_sample_count]
                     Optional exact number of valid iteration samples required.

At least two valid memory samples are always required, because a single
measurement cannot show variability. Idle CPU spread is reported only when at
least two iterations report CPU.

Exit code is always 0 (non-gating) unless the inputs are structurally invalid
(e.g. fewer than two valid memory samples, or fewer samples than expected),
which returns a non-zero code so the workflow surfaces a genuine
misconfiguration rather than silently passing.
"""

import json
import math
import statistics
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Optional

METRIC_NAME = "idle_ram_mib_avg"
CPU_METRIC_NAME = "idle_cpu_percentage_avg"
WINDOW_METRIC_NAME = "idle_test_duration"
DEFAULT_MAX_CV_PERCENT = 15.0
MIN_SAMPLE_COUNT = 2

Stats = dict[str, Optional[float]]


class VarianceAnalysisError(Exception):
    """Raised when the inputs cannot produce a trustworthy variance result."""


@dataclass(frozen=True)
class VarianceResult:
    """Summary statistics and the memory-stability verdict for one analysis.

    `cpu_stats` and `window_stats` are None when no iteration reported the
    metric. CPU statistics are informational and never affect `stable`.
    """

    stats: Stats
    max_cv_percent: float
    stable: bool
    cpu_samples: tuple[float, ...] = ()
    cpu_stats: Optional[Stats] = None
    window_stats: Optional[Stats] = None

    @property
    def report(self) -> str:
        return _format_report(self)


def _extract_metric(json_file: Path, metric: str = METRIC_NAME) -> Optional[float]:
    """Extract a named metric value from a benchmark JSON file."""
    try:
        with open(json_file, "r", encoding="utf-8") as f:
            data = json.load(f)
    except (json.JSONDecodeError, IOError) as exc:
        print(f"Warning: could not read {json_file}: {exc}", file=sys.stderr)
        return None

    for entry in data:
        if entry.get("name") == metric:
            return entry.get("value")
    return None


def _collect_samples(
    variance_dir: Path,
    metric: str = METRIC_NAME,
    unit: str = "MiB",
    allow_zero: bool = False,
) -> list[float]:
    """Collect one `metric` sample per iteration subdirectory, in order.

    Rejects non-finite and negative values as invalid measurements, and zero
    unless `allow_zero` is set (an idle engine can accrue no CPU time in a
    window).
    """
    samples: list[float] = []
    iter_dirs = sorted(variance_dir.glob("iter_*"))
    for iter_dir in iter_dirs:
        json_files = sorted(iter_dir.glob("*.json"))
        if not json_files:
            print(f"Warning: no JSON found in {iter_dir}", file=sys.stderr)
            continue
        # Most recent file (filenames include timestamps).
        value = _extract_metric(json_files[-1], metric)
        if value is None:
            print(f"Warning: no {metric} in {json_files[-1]}", file=sys.stderr)
            continue
        float_value = float(value)
        if not math.isfinite(float_value):
            print(f"Warning: non-finite {metric} in {iter_dir.name}: {float_value}", file=sys.stderr)
            continue
        if float_value < 0.0 or (float_value == 0.0 and not allow_zero):
            kind = "negative" if allow_zero else "non-positive"
            print(f"Warning: {kind} {metric} in {iter_dir.name}: {float_value} {unit}", file=sys.stderr)
            continue
        samples.append(float_value)
        print(f"Found: {iter_dir.name} {metric} -> {float_value:.3f} {unit}", file=sys.stderr)
    return samples


def _percentile(sorted_values: list[float], pct: float) -> float:
    """Linear-interpolation percentile (pct in [0, 100])."""
    if not sorted_values:
        return 0.0
    if len(sorted_values) == 1:
        return sorted_values[0]
    rank = (pct / 100.0) * (len(sorted_values) - 1)
    lower = int(rank)
    upper = min(lower + 1, len(sorted_values) - 1)
    frac = rank - lower
    return sorted_values[lower] + (sorted_values[upper] - sorted_values[lower]) * frac


def _summarize(samples: list[float]) -> Stats:
    """Compute summary statistics for a non-empty list of samples.

    `cv_percent` is None when the mean is zero, because CV is undefined there.
    """
    ordered = sorted(samples)
    mean = statistics.fmean(ordered)
    stddev = statistics.stdev(ordered) if len(ordered) > 1 else 0.0
    cv_percent = (stddev / mean * 100.0) if mean > 0 else None
    return {
        "count": len(ordered),
        "min": ordered[0],
        "max": ordered[-1],
        "mean": mean,
        "median": statistics.median(ordered),
        "p95": _percentile(ordered, 95.0),
        "stddev": stddev,
        "cv_percent": cv_percent,
    }


def _format_report(result: VarianceResult) -> str:
    """Format a concise, CI-summary-friendly report."""
    stats, max_cv_percent = result.stats, result.max_cv_percent
    lines = [
        "=" * 72,
        "IDLE STATE VARIANCE ANALYSIS (repeated measurements)",
        "=" * 72,
        "",
    ]
    window = result.window_stats
    if window is not None:
        lines += [
            f"  Observation window: {window['mean']:.1f} s mean "
            f"({window['min']:.1f} - {window['max']:.1f} s)",
            "",
        ]
    lines += [
        f"  Memory ({METRIC_NAME}):",
        f"    Samples (N):       {int(stats['count'])}",
        f"    Median:            {stats['median']:.2f} MiB",
        f"    p95:               {stats['p95']:.2f} MiB",
        f"    Mean:              {stats['mean']:.2f} MiB",
        f"    Min / Max:         {stats['min']:.2f} / {stats['max']:.2f} MiB",
        f"    Std dev:           {stats['stddev']:.2f} MiB",
        f"    CV (stddev/mean):  {stats['cv_percent']:.2f}%  (threshold {max_cv_percent:.1f}%)",
        "",
    ]
    cpu = result.cpu_stats
    if cpu is None:
        lines += [
            f"  CPU ({CPU_METRIC_NAME}): {len(result.cpu_samples)} valid sample(s);"
            f" at least {MIN_SAMPLE_COUNT} needed to report variance",
            "",
        ]
    else:
        cv = cpu["cv_percent"]
        cv_text = "n/a (mean is 0)" if cv is None else f"{cv:.2f}%"
        lines += [
            f"  CPU ({CPU_METRIC_NAME}), informational only:",
            f"    Samples (N):       {int(cpu['count'])}",
            f"    Mean:              {cpu['mean']:.3f}%",
            f"    Min / Max:         {cpu['min']:.3f} / {cpu['max']:.3f}%",
            f"    Std dev:           {cpu['stddev']:.3f}%",
            f"    CV (stddev/mean):  {cv_text}  (not used for the verdict)",
            "    Per run:           " + ", ".join(f"{v:.3f}" for v in result.cpu_samples),
            "",
        ]
    if result.stable:
        lines += [
            f"[MEMORY STABLE] CV {stats['cv_percent']:.2f}% <= {max_cv_percent:.1f}% : memory",
            "                measurements are consistent enough to be meaningful.",
        ]
    else:
        lines += [
            f"[MEMORY NOISY]  CV {stats['cv_percent']:.2f}% > {max_cv_percent:.1f}% : memory",
            "                measurements are noisy; treat results as directional only (non-gating).",
        ]
    lines.append("=" * 72)
    return "\n".join(lines)


def _build_output(result: VarianceResult) -> list[dict]:
    """Build a benchmark-style JSON payload for artifact upload."""
    stats, max_cv_percent, stable = result.stats, result.max_cv_percent, result.stable
    entries = [
        {"name": "idle_ram_mib_median", "value": round(stats["median"], 2), "unit": "MiB",
         "extra": f"Median idle memory over {int(stats['count'])} runs"},
        {"name": "idle_ram_mib_p95", "value": round(stats["p95"], 2), "unit": "MiB",
         "extra": "95th percentile idle memory"},
        {"name": "idle_ram_mib_mean", "value": round(stats["mean"], 2), "unit": "MiB",
         "extra": "Mean idle memory"},
        {"name": "idle_ram_mib_stddev", "value": round(stats["stddev"], 2), "unit": "MiB",
         "extra": "Standard deviation of idle memory"},
        {"name": "idle_ram_mib_cv_percent", "value": round(stats["cv_percent"], 2), "unit": "%",
         "extra": f"Coefficient of variation; threshold={max_cv_percent}% stable={stable}"},
    ]
    cpu = result.cpu_stats
    if cpu is not None:
        entries += [
            {"name": "idle_cpu_percentage_mean", "value": round(cpu["mean"], 3), "unit": "%",
             "extra": f"Mean idle CPU over {int(cpu['count'])} runs"},
            {"name": "idle_cpu_percentage_stddev", "value": round(cpu["stddev"], 3), "unit": "%",
             "extra": "Standard deviation of idle CPU"},
        ]
        # CV is undefined when every run reports 0% CPU.
        if cpu["cv_percent"] is not None:
            entries.append(
                {"name": "idle_cpu_percentage_cv_percent", "value": round(cpu["cv_percent"], 2),
                 "unit": "%", "extra": "Coefficient of variation; informational, not used for the verdict"}
            )
    window = result.window_stats
    if window is not None:
        entries.append(
            {"name": "idle_test_duration_mean", "value": round(window["mean"], 2), "unit": "seconds",
             "extra": "Mean measured observation window"}
        )
    return entries


def analyze(
    variance_dir: Path,
    max_cv_percent: float = DEFAULT_MAX_CV_PERCENT,
    expected_sample_count: Optional[int] = None,
) -> VarianceResult:
    """Analyze the iteration samples under `variance_dir`.

    Raises VarianceAnalysisError when the directory is missing, holds fewer
    than MIN_SAMPLE_COUNT valid memory samples, or holds a different number
    of valid memory samples than `expected_sample_count`. A noisy result is
    not an error. CPU spread is summarized only when at least
    MIN_SAMPLE_COUNT iterations report CPU, and window samples when present;
    neither is required.
    """
    if not variance_dir.exists():
        raise VarianceAnalysisError(f"variance directory not found: {variance_dir}")

    samples = _collect_samples(variance_dir)
    if not samples:
        raise VarianceAnalysisError("no idle-state samples collected")
    if len(samples) < MIN_SAMPLE_COUNT:
        raise VarianceAnalysisError(
            f"at least {MIN_SAMPLE_COUNT} valid idle-state samples are needed to"
            f" estimate variance, collected {len(samples)}"
        )
    if expected_sample_count is not None and len(samples) != expected_sample_count:
        raise VarianceAnalysisError(
            f"expected {expected_sample_count} idle-state samples, collected {len(samples)}"
        )

    stats = _summarize(samples)
    cpu_samples = _collect_samples(variance_dir, CPU_METRIC_NAME, "%", allow_zero=True)
    window_samples = _collect_samples(variance_dir, WINDOW_METRIC_NAME, "s")
    return VarianceResult(
        stats=stats,
        max_cv_percent=max_cv_percent,
        stable=stats["cv_percent"] <= max_cv_percent,
        cpu_samples=tuple(cpu_samples),
        cpu_stats=_summarize(cpu_samples) if len(cpu_samples) >= MIN_SAMPLE_COUNT else None,
        window_stats=_summarize(window_samples) if window_samples else None,
    )


def write_output(result: VarianceResult, output_json: Path) -> None:
    """Write the benchmark-style summary JSON for `result`."""
    output_json.parent.mkdir(parents=True, exist_ok=True)
    with open(output_json, "w", encoding="utf-8") as f:
        json.dump(_build_output(result), f, indent=2)


def main(argv: Optional[list[str]] = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    if not args:
        print(__doc__, file=sys.stderr)
        return 1

    variance_dir = Path(args[0])
    output_json = Path(args[1]) if len(args) > 1 and args[1] else None
    max_cv_percent = float(args[2]) if len(args) > 2 and args[2] else DEFAULT_MAX_CV_PERCENT
    expected_sample_count = int(args[3]) if len(args) > 3 and args[3] else None

    try:
        result = analyze(variance_dir, max_cv_percent, expected_sample_count)
    except VarianceAnalysisError as exc:
        print(f"Error: {exc}", file=sys.stderr)
        return 1

    print(result.report)

    if output_json is not None:
        write_output(result, output_json)
        print(f"Wrote summary JSON: {output_json}", file=sys.stderr)

    # Non-gating: a noisy result is reported but does not fail the job.
    return 0


if __name__ == "__main__":
    sys.exit(main())
