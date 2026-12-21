#!/usr/bin/env python3
"""Offline tests: python3 tools/pipeline_perf_test/scripts/test_idle_state_variance.py."""

import contextlib
import io
import json
import math
import os
import tempfile
import unittest
from pathlib import Path
from typing import Optional
from unittest.mock import patch

import analyze_idle_state_variance as variance
import run_idle_state_variance as runner

try:
    import jinja2
    import yaml
except ImportError:
    jinja2 = yaml = None

CONFIG = "test_suites/integration/continuous/idle-state-windows-docker.yaml"
LINUX_CONFIG = "test_suites/integration/continuous/idle-state-docker.yaml"


def write_sample(
    variance_dir: Path,
    index: int,
    value: float,
    cpu: Optional[float] = None,
    window: Optional[float] = None,
) -> None:
    iter_dir = variance_dir / f"iter_{index:02d}"
    iter_dir.mkdir(parents=True)
    payload = [{"name": variance.METRIC_NAME, "value": value, "unit": "MiB"}]
    if cpu is not None:
        payload.append({"name": variance.CPU_METRIC_NAME, "value": cpu, "unit": "%"})
    if window is not None:
        payload.append({"name": variance.WINDOW_METRIC_NAME, "value": window, "unit": "seconds"})
    (iter_dir / "benchmark.json").write_text(json.dumps(payload), encoding="utf-8")


def benchmark_payload(value: float) -> str:
    return json.dumps([{"name": variance.METRIC_NAME, "value": value, "unit": "MiB"}])


def saved_samples(output_dir: Path) -> dict[str, list[tuple[str, float]]]:
    """Map each iter_NN directory to its (file name, idle memory) pairs."""
    return {
        iter_dir.name: [
            (f.name, json.loads(f.read_text(encoding="utf-8"))[0]["value"])
            for f in sorted(iter_dir.glob("*.json"))
        ]
        for iter_dir in sorted(output_dir.glob("iter_*"))
    }


class FakeOrchestrator:
    """Stands in for run_orchestrator.py by writing one benchmark JSON per run.

    `values` holds the idle memory reported by each call, in order. A value of
    None simulates a run that exits cleanly but writes no benchmark JSON.

    By default each run writes a uniquely named file, like the orchestrator's
    timestamped report names. With `fixed_name`, every run rewrites that one
    file and stamps it with a distinct modification time, like a suite whose
    report destination sets an explicit file name.
    """

    def __init__(self, results_dir: Path, values, exit_codes=None, fixed_name=None):
        self.results_dir = results_dir
        self.values = list(values)
        self.exit_codes = list(exit_codes or [])
        self.fixed_name = fixed_name
        self.calls = []

    def __call__(self, command, cwd):
        index = len(self.calls)
        self.calls.append((command, cwd))
        if index < len(self.exit_codes) and self.exit_codes[index] != 0:
            return self.exit_codes[index]
        value = self.values[index]
        if value is not None:
            self.results_dir.mkdir(parents=True, exist_ok=True)
            path = self.results_dir / (self.fixed_name or f"run_{index:02d}.json")
            path.write_text(benchmark_payload(value), encoding="utf-8")
            if self.fixed_name:
                stamp_ns = (index + 1) * 1_000_000_000
                os.utime(path, ns=(stamp_ns, stamp_ns))
        return 0


class VarianceAnalysisTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        # Analysis logs each sample to stderr; keep test output clean.
        stderr = contextlib.redirect_stderr(io.StringIO())
        stderr.__enter__()
        self.addCleanup(stderr.__exit__, None, None, None)

    def tearDown(self):
        self._tmp.cleanup()

    # Scenario: five consistent idle memory samples are analyzed.
    # Guarantees: the summary reports the exact count, mean, median, min, and max,
    # and a CV under the threshold is labeled stable in the report.
    def test_consistent_samples_are_summarized_and_marked_stable(self):
        for i, value in enumerate([100.0, 101.0, 99.0, 100.0, 100.0], start=1):
            write_sample(self.tmp, i, value)

        result = variance.analyze(self.tmp, max_cv_percent=15.0, expected_sample_count=5)

        self.assertEqual(result.stats["count"], 5)
        self.assertAlmostEqual(result.stats["mean"], 100.0)
        self.assertAlmostEqual(result.stats["median"], 100.0)
        self.assertEqual(result.stats["min"], 99.0)
        self.assertEqual(result.stats["max"], 101.0)
        self.assertTrue(result.stable)
        self.assertIn("[MEMORY STABLE]", result.report)

    # Scenario: samples spread widely enough to exceed the CV threshold.
    # Guarantees: the result is labeled noisy, and the CLI still exits 0 because
    # noise is informational rather than gating.
    def test_noisy_samples_are_reported_without_failing(self):
        for i, value in enumerate([50.0, 150.0, 100.0], start=1):
            write_sample(self.tmp, i, value)

        result = variance.analyze(self.tmp, max_cv_percent=15.0)
        with contextlib.redirect_stdout(io.StringIO()) as out:
            exit_code = variance.main([str(self.tmp), "", "15", "3"])

        self.assertFalse(result.stable)
        self.assertGreater(result.stats["cv_percent"], 15.0)
        self.assertEqual(exit_code, 0)
        self.assertIn("[MEMORY NOISY]", out.getvalue())

    # Scenario: memory is stable while idle CPU swings between 0% and ~0.9%
    # (the per-run values seen on Windows with a 15 s window).
    # Guarantees: CPU stats are reported with zero-CPU runs counted and per-run
    # values in iteration order, and a CPU CV far above the threshold does not
    # change the memory-only stability verdict.
    def test_cpu_variation_is_reported_without_affecting_the_verdict(self):
        cpu_values = [0.445, 0.891, 0.446, 0.0, 0.0]
        for i, cpu in enumerate(cpu_values, start=1):
            write_sample(self.tmp, i, 100.0 + i * 0.1, cpu=cpu, window=60.0)

        result = variance.analyze(self.tmp, max_cv_percent=15.0, expected_sample_count=5)

        self.assertTrue(result.stable)
        self.assertEqual(result.cpu_samples, tuple(cpu_values))
        self.assertEqual(result.cpu_stats["count"], 5)
        self.assertGreater(result.cpu_stats["cv_percent"], 15.0)
        self.assertIn("[MEMORY STABLE]", result.report)
        self.assertIn("CPU (idle_cpu_percentage_avg), informational only:", result.report)
        self.assertIn("(not used for the verdict)", result.report)
        self.assertIn("Per run:           0.445, 0.891, 0.446, 0.000, 0.000", result.report)

    # Scenario: every run reports exactly 0% idle CPU.
    # Guarantees: the CPU CV is reported as undefined rather than 0%, and the
    # summary JSON keeps the CPU mean and stddev but omits the CV entry.
    def test_all_zero_cpu_reports_undefined_cv(self):
        for i in range(1, 4):
            write_sample(self.tmp, i, 100.0, cpu=0.0)
        output_json = self.tmp / "out" / "variance.json"

        result = variance.analyze(self.tmp)
        variance.write_output(result, output_json)

        self.assertIsNone(result.cpu_stats["cv_percent"])
        self.assertIn("CV (stddev/mean):  n/a (mean is 0)", result.report)
        names = {e["name"] for e in json.loads(output_json.read_text(encoding="utf-8"))}
        self.assertIn("idle_cpu_percentage_mean", names)
        self.assertIn("idle_cpu_percentage_stddev", names)
        self.assertNotIn("idle_cpu_percentage_cv_percent", names)

    # Scenario: two memory samples are valid but zero or one iteration
    # reports idle CPU, and none reports the observation window.
    # Guarantees: the memory analysis still succeeds, and the report gives the
    # CPU sample count instead of a CPU spread, so a single CPU value is never
    # shown as a 0% CV.
    def test_too_few_cpu_samples_do_not_fail_analysis(self):
        cases = {"no_cpu": (None, None), "one_cpu": (0.5, None)}
        for name, cpu_values in cases.items():
            with self.subTest(case=name):
                case_dir = self.tmp / name
                for i, (value, cpu) in enumerate(zip([100.0, 101.0], cpu_values), start=1):
                    write_sample(case_dir, i, value, cpu=cpu)
                count = sum(cpu is not None for cpu in cpu_values)

                result = variance.analyze(case_dir, expected_sample_count=2)

                self.assertIsNone(result.cpu_stats)
                self.assertIsNone(result.window_stats)
                self.assertIn(
                    f"CPU (idle_cpu_percentage_avg): {count} valid sample(s);"
                    " at least 2 needed to report variance",
                    result.report,
                )
                self.assertNotIn("Observation window", result.report)
                self.assertIn("[MEMORY STABLE]", result.report)

    # Scenario: some iterations report negative, NaN, or infinite idle CPU.
    # Guarantees: invalid CPU values are dropped while 0% CPU is kept, because
    # an idle engine can accrue no CPU time in a window.
    def test_invalid_cpu_samples_are_excluded_but_zero_is_kept(self):
        for i, cpu in enumerate([0.0, -0.1, math.nan, math.inf, 0.5], start=1):
            write_sample(self.tmp, i, 100.0, cpu=cpu)

        result = variance.analyze(self.tmp)

        self.assertEqual(result.cpu_samples, (0.0, 0.5))

    # Scenario: fewer valid samples are found than the run expected.
    # Guarantees: analysis raises and the CLI exits non-zero, so a partially
    # failed run cannot be reported as a meaningful result.
    def test_sample_count_mismatch_is_rejected(self):
        for i, value in enumerate([100.0, 101.0, 99.0], start=1):
            write_sample(self.tmp, i, value)

        with self.assertRaisesRegex(variance.VarianceAnalysisError, "expected 5"):
            variance.analyze(self.tmp, expected_sample_count=5)
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(variance.main([str(self.tmp), "", "15", "5"]), 1)

    # Scenario: some iterations report zero, negative, NaN, or infinite memory.
    # Guarantees: only finite positive samples are counted, so invalid reports
    # cannot shrink the CV or satisfy the expected sample count.
    def test_invalid_samples_are_excluded(self):
        values = [100.0, 0.0, -5.0, math.nan, math.inf, 102.0]
        for i, value in enumerate(values, start=1):
            write_sample(self.tmp, i, value)

        result = variance.analyze(self.tmp)
        with self.assertRaises(variance.VarianceAnalysisError):
            variance.analyze(self.tmp, expected_sample_count=len(values))

        self.assertEqual(
            (result.stats["count"], result.stats["min"], result.stats["max"]),
            (2, 100.0, 102.0),
        )

    # Scenario: the variance directory is missing, or exists with no samples.
    # Guarantees: both cases raise instead of producing an empty summary.
    def test_missing_or_empty_directory_is_rejected(self):
        with self.assertRaisesRegex(variance.VarianceAnalysisError, "not found"):
            variance.analyze(self.tmp / "missing")
        with self.assertRaisesRegex(variance.VarianceAnalysisError, "no idle-state samples"):
            variance.analyze(self.tmp)

    # Scenario: p95 is computed for an unordered five-sample run and for the
    # smallest accepted run of two samples.
    # Guarantees: values between ranks are linearly interpolated after sorting.
    def test_p95_interpolates_between_ranks(self):
        five, two = self.tmp / "five", self.tmp / "two"
        for i, value in enumerate([3.0, 1.0, 5.0, 2.0, 4.0], start=1):
            write_sample(five, i, value)
        for i, value in enumerate([20.0, 10.0], start=1):
            write_sample(two, i, value)

        self.assertAlmostEqual(variance.analyze(five).stats["p95"], 4.8)
        self.assertAlmostEqual(variance.analyze(two).stats["p95"], 19.5)

    # Scenario: the analyzer runs standalone (no expected count) on a
    # directory with a single iteration, or with two iterations of which only
    # one holds a valid memory value.
    # Guarantees: analyze() raises and the CLI exits non-zero without printing
    # a stability verdict, because one measurement cannot show variability.
    def test_single_valid_sample_is_rejected_without_expected_count(self):
        cases = {"one_iteration": [100.0], "one_valid_of_two": [100.0, 0.0]}
        for name, values in cases.items():
            with self.subTest(case=name):
                case_dir = self.tmp / name
                for i, value in enumerate(values, start=1):
                    write_sample(case_dir, i, value)

                with self.assertRaisesRegex(
                    variance.VarianceAnalysisError, "at least 2 valid idle-state samples"
                ):
                    variance.analyze(case_dir)
                with contextlib.redirect_stdout(io.StringIO()) as out:
                    exit_code = variance.main([str(case_dir)])

                self.assertEqual(exit_code, 1)
                self.assertNotIn("[MEMORY", out.getvalue())

    # Scenario: the CLI is given an output path for the summary JSON, and each
    # run reports idle memory, idle CPU, and a jittered observation window.
    # Guarantees: the file contains the memory median, p95, mean, stddev, and
    # CV, the CPU mean, stddev, and CV, and the mean window, with rounded
    # values matching the uploaded artifact format; the report shows the
    # measured window range.
    def test_cli_writes_benchmark_style_summary(self):
        write_sample(self.tmp, 1, 100.0, cpu=0.2, window=55.2)
        write_sample(self.tmp, 2, 102.0, cpu=0.4, window=64.8)
        output_json = self.tmp / "out" / "variance.json"

        with contextlib.redirect_stdout(io.StringIO()) as out, contextlib.redirect_stderr(io.StringIO()):
            exit_code = variance.main([str(self.tmp), str(output_json), "15", "2"])

        self.assertEqual(exit_code, 0)
        entries = {e["name"]: e for e in json.loads(output_json.read_text(encoding="utf-8"))}
        self.assertEqual(
            sorted(entries),
            [
                "idle_cpu_percentage_cv_percent",
                "idle_cpu_percentage_mean",
                "idle_cpu_percentage_stddev",
                "idle_ram_mib_cv_percent",
                "idle_ram_mib_mean",
                "idle_ram_mib_median",
                "idle_ram_mib_p95",
                "idle_ram_mib_stddev",
                "idle_test_duration_mean",
            ],
        )
        self.assertEqual(entries["idle_ram_mib_median"]["value"], 101.0)
        self.assertEqual(entries["idle_ram_mib_stddev"]["value"], 1.41)
        self.assertEqual(entries["idle_cpu_percentage_mean"]["value"], 0.3)
        self.assertEqual(entries["idle_cpu_percentage_cv_percent"]["value"], 47.14)
        self.assertEqual(entries["idle_test_duration_mean"]["value"], 60.0)
        self.assertIn("Observation window: 60.0 s mean (55.2 - 64.8 s)", out.getvalue())


class RunIterationsTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.results_dir = self.tmp / "results" / "bench"
        self.output_dir = self.tmp / "variance"
        self.output_dir.mkdir()

    def tearDown(self):
        self._tmp.cleanup()

    # Scenario: one warm-up and three measured runs each report a distinct value.
    # Guarantees: only measured runs are saved, each into its own iter_NN
    # directory in order, and every run invokes the orchestrator with the config
    # from the perf test directory.
    def test_measured_runs_are_saved_and_warmups_discarded(self):
        orchestrator = FakeOrchestrator(self.results_dir, [999.0, 10.0, 20.0, 30.0])

        with contextlib.redirect_stdout(io.StringIO()):
            runner._run_iterations(
                CONFIG, self.results_dir, self.output_dir, 1, 3, orchestrator, self.tmp
            )

        self.assertEqual(
            saved_samples(self.output_dir),
            {
                "iter_01": [("run_01.json", 10.0)],
                "iter_02": [("run_02.json", 20.0)],
                "iter_03": [("run_03.json", 30.0)],
            },
        )
        self.assertEqual(len(orchestrator.calls), 4)
        for command, cwd in orchestrator.calls:
            self.assertEqual(command[1:], [runner.ORCHESTRATOR_SCRIPT, "--config", CONFIG])
            self.assertEqual(cwd, self.tmp)

    # Scenario: a stale benchmark JSON exists and the next measured run writes none.
    # Guarantees: the run fails instead of silently reusing the stale sample,
    # and the stale file is left untouched.
    def test_stale_results_are_not_reused(self):
        self.results_dir.mkdir(parents=True)
        stale = self.results_dir / "stale.json"
        stale.write_text(benchmark_payload(500.0), encoding="utf-8")
        orchestrator = FakeOrchestrator(self.results_dir, [None])

        with contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaisesRegex(
                runner.RunnerError, "Measured iteration 1 wrote no new benchmark JSON"
            ):
                runner._run_iterations(
                    CONFIG, self.results_dir, self.output_dir, 0, 2, orchestrator, self.tmp
                )
        self.assertEqual(stale.read_text(encoding="utf-8"), benchmark_payload(500.0))

    # Scenario: the results directory already holds unrelated JSON and other
    # files when two measured runs execute.
    # Guarantees: the runner deletes nothing from the results directory, and
    # each iter_NN holds only the file its own run wrote.
    def test_existing_results_files_are_preserved_and_ignored(self):
        self.results_dir.mkdir(parents=True)
        (self.results_dir / "unrelated.json").write_text(benchmark_payload(500.0), encoding="utf-8")
        (self.results_dir / "notes.txt").write_text("keep me", encoding="utf-8")
        orchestrator = FakeOrchestrator(self.results_dir, [10.0, 20.0])

        with contextlib.redirect_stdout(io.StringIO()):
            runner._run_iterations(
                CONFIG, self.results_dir, self.output_dir, 0, 2, orchestrator, self.tmp
            )

        self.assertEqual(
            sorted(p.name for p in self.results_dir.iterdir()),
            ["notes.txt", "run_00.json", "run_01.json", "unrelated.json"],
        )
        self.assertEqual(
            saved_samples(self.output_dir),
            {"iter_01": [("run_00.json", 10.0)], "iter_02": [("run_01.json", 20.0)]},
        )

    # Scenario: the suite writes its report to one fixed file name, which
    # already exists from an earlier run, and each measured run rewrites it.
    # Guarantees: a rewritten file counts as that run's output, so each
    # iter_NN holds the value from its own run rather than the earlier file.
    def test_rewritten_fixed_name_report_is_collected_each_run(self):
        self.results_dir.mkdir(parents=True)
        (self.results_dir / "report.json").write_text(benchmark_payload(500.0), encoding="utf-8")
        orchestrator = FakeOrchestrator(self.results_dir, [10.0, 20.0], fixed_name="report.json")

        with contextlib.redirect_stdout(io.StringIO()):
            runner._run_iterations(
                CONFIG, self.results_dir, self.output_dir, 0, 2, orchestrator, self.tmp
            )

        self.assertEqual(
            saved_samples(self.output_dir),
            {"iter_01": [("report.json", 10.0)], "iter_02": [("report.json", 20.0)]},
        )

    # Scenario: the orchestrator exits non-zero during warm-up.
    # Guarantees: the run stops immediately with the failing iteration and exit
    # code, and no measured runs are attempted.
    def test_orchestrator_failure_stops_the_run(self):
        orchestrator = FakeOrchestrator(self.results_dir, [100.0, 100.0], exit_codes=[2])

        with contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaisesRegex(
                runner.RunnerError, "Warmup iteration 1 failed with exit code 2"
            ):
                runner._run_iterations(
                    CONFIG, self.results_dir, self.output_dir, 1, 2, orchestrator, self.tmp
                )
        self.assertEqual(len(orchestrator.calls), 1)


class RunnerMainTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.summary = self.tmp / "summary.md"
        self.results_dir = self.tmp / "results" / "bench"
        self.output_dir = self.tmp / "results" / "variance"
        self.args = [
            "--config", CONFIG,
            "--results-dir", "results/bench",
            "--output-dir", "results/variance",
            "--warmup-iterations", "1",
            "--measured-iterations", "3",
            "--max-cv-percent", "10",
            "--summary-title", "Windows idle state variance (1 core)",
        ]
        self.env = {
            "GITHUB_STEP_SUMMARY": str(self.summary),
            "GITHUB_SHA": "abc123",
        }
        self.config_path = self.tmp / CONFIG
        self.config_path.parent.mkdir(parents=True)
        self.config_path.write_text("name: fake suite\n", encoding="utf-8")
        patcher = patch.object(runner, "_command_output", return_value="rustc 1.0.0")
        patcher.start()
        self.addCleanup(patcher.stop)

    def tearDown(self):
        self._tmp.cleanup()

    def run_main(self, orchestrator, output_dir: str = "results/variance"):
        args = list(self.args)
        args[args.index("--output-dir") + 1] = output_dir
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            return runner.main(args, self.env, orchestrator, self.tmp)

    # Scenario: a full run with iteration settings passed as flags succeeds.
    # Guarantees: relative paths resolve against the perf test directory, the
    # flag values are recorded in the metadata, the output directory holds
    # metadata, samples, and the variance summary, and the job summary gets
    # both the metadata table and the variance report.
    def test_successful_run_writes_metadata_variance_and_summary(self):
        orchestrator = FakeOrchestrator(self.results_dir, [999.0, 100.0, 101.0, 99.0])

        self.assertEqual(self.run_main(orchestrator), 0)

        metadata = json.loads(
            (self.output_dir / runner.METADATA_FILE).read_text(encoding="utf-8")
        )
        self.assertEqual(metadata["commit_sha"], "abc123")
        self.assertEqual(metadata["rust_version"], "rustc 1.0.0")
        self.assertEqual(metadata["warmup_iterations"], 1)
        self.assertEqual(metadata["measured_iterations"], 3)
        self.assertEqual(metadata["max_cv_percent"], 10.0)
        self.assertTrue((self.output_dir / runner.VARIANCE_FILE).is_file())
        self.assertEqual(len(orchestrator.calls), 4)
        summary = self.summary.read_text(encoding="utf-8")
        self.assertIn("### Runner metadata", summary)
        self.assertIn("| commit_sha | abc123 |", summary)
        self.assertIn("### Windows idle state variance (1 core) (N=3)", summary)
        self.assertIn("[MEMORY STABLE]", summary)

    # Scenario: a measured run fails after metadata has been recorded.
    # Guarantees: main exits non-zero and writes no variance summary, while the
    # runner metadata remains available for diagnosing the failure.
    def test_failed_run_exits_non_zero_without_variance(self):
        orchestrator = FakeOrchestrator(self.results_dir, [100.0, 100.0], exit_codes=[0, 3])

        self.assertEqual(self.run_main(orchestrator), 1)

        self.assertTrue((self.output_dir / runner.METADATA_FILE).is_file())
        self.assertFalse((self.output_dir / runner.VARIANCE_FILE).exists())

    # Scenario: the output directory is the perf test directory itself
    # (`--output-dir .`), or a directory left over from an earlier run.
    # Guarantees: main exits non-zero before running the orchestrator or
    # writing anything, and every existing file in that directory survives.
    def test_non_empty_output_dir_is_rejected_without_deleting(self):
        leftover = self.output_dir / "iter_09" / "benchmark.json"
        write_sample(self.output_dir, 9, 500.0)
        for output_dir in [".", "results/variance"]:
            with self.subTest(output_dir=output_dir):
                orchestrator = FakeOrchestrator(self.results_dir, [100.0] * 4)

                self.assertEqual(self.run_main(orchestrator, output_dir), 1)

                self.assertEqual(orchestrator.calls, [])
                self.assertTrue(self.config_path.is_file())
                self.assertTrue(leftover.is_file())
                self.assertFalse((self.tmp / output_dir / runner.METADATA_FILE).exists())

    # Scenario: the output directory exists but is empty.
    # Guarantees: an empty directory is accepted as a fresh output directory.
    def test_empty_output_dir_is_accepted(self):
        self.output_dir.mkdir(parents=True)
        orchestrator = FakeOrchestrator(self.results_dir, [999.0, 100.0, 101.0, 99.0])

        self.assertEqual(self.run_main(orchestrator), 0)

        self.assertTrue((self.output_dir / runner.VARIANCE_FILE).is_file())

    # Scenario: the config path does not exist.
    # Guarantees: main exits non-zero before creating the output directory or
    # running the orchestrator.
    def test_missing_config_is_rejected_before_any_changes(self):
        self.config_path.unlink()
        orchestrator = FakeOrchestrator(self.results_dir, [100.0] * 4)

        self.assertEqual(self.run_main(orchestrator), 1)

        self.assertEqual(orchestrator.calls, [])
        self.assertFalse(self.output_dir.exists())


class ParseArgsTests(unittest.TestCase):
    REQUIRED = ["--config", CONFIG, "--results-dir", "r", "--output-dir", "o"]

    # Scenario: every iteration setting is passed as a flag.
    # Guarantees: the flags set the warm-up count, measured count, and CV
    # threshold, parsed to their numeric types.
    def test_flags_set_iteration_settings(self):
        args = runner._parse_args(
            self.REQUIRED
            + ["--warmup-iterations", "2", "--measured-iterations", "7", "--max-cv-percent", "12.5"]
        )

        self.assertEqual(
            (args.warmup_iterations, args.measured_iterations, args.max_cv_percent),
            (2, 7, 12.5),
        )

    # Scenario: no iteration settings are passed.
    # Guarantees: the defaults are one warm-up, five measured runs, and a 15% CV
    # threshold, with the same numeric types as parsed flag values.
    def test_defaults_without_flags(self):
        args = runner._parse_args(self.REQUIRED)

        self.assertEqual(
            (args.warmup_iterations, args.measured_iterations, args.max_cv_percent),
            (1, 5, 15.0),
        )
        self.assertIsInstance(args.warmup_iterations, int)
        self.assertIsInstance(args.measured_iterations, int)
        self.assertIsInstance(args.max_cv_percent, float)

    # Scenario: settings that cannot produce a meaningful variance are supplied.
    # Guarantees: fewer than two measured runs, negative warm-ups, a
    # non-positive CV threshold, and non-numeric values are rejected before any
    # run starts.
    def test_invalid_settings_are_rejected(self):
        invalid = [
            ["--measured-iterations", "1"],
            ["--warmup-iterations", "-1"],
            ["--max-cv-percent", "0"],
            ["--measured-iterations", "five"],
        ]
        for extra in invalid:
            with self.subTest(args=extra):
                with contextlib.redirect_stderr(io.StringIO()):
                    with self.assertRaises(SystemExit):
                        runner._parse_args(self.REQUIRED + extra)


@unittest.skipUnless(jinja2 and yaml, "jinja2 and PyYAML are required to render suite templates")
class ObservationWindowTemplateTests(unittest.TestCase):
    def observe_delay(self, config: str) -> float:
        """Render `config`'s template and return the idle observation delay."""
        perf_test_dir = runner.PERF_TEST_DIR
        reference = yaml.safe_load((perf_test_dir / config).read_text(encoding="utf-8"))
        template = reference["from_template"]
        source = (perf_test_dir / template["path"]).read_text(encoding="utf-8")
        suite = yaml.safe_load(jinja2.Template(source).render(**template["variables"]))
        steps = {step["name"]: step for step in suite["tests"][0]["steps"]}
        return steps["Observe Idle State"]["action"]["wait"]["delay_seconds"]

    # Scenario: the Windows idle suite is rendered with the jitter draw forced
    # to its lowest and highest values.
    # Guarantees: each Windows run observes for 55-65 s, so CPU is measured
    # over a ~60 s window that does not always align with periodic work.
    def test_windows_window_is_jittered_between_55_and_65_seconds(self):
        with patch("random.choice", side_effect=lambda seq: seq[0]):
            lowest = self.observe_delay(CONFIG)
        with patch("random.choice", side_effect=lambda seq: seq[-1]):
            highest = self.observe_delay(CONFIG)

        self.assertEqual((lowest, highest), (55.0, 65.0))

    # Scenario: the Linux idle suite, which sets no window variables, is
    # rendered with the jitter draw forced to its highest value.
    # Guarantees: Linux idle suites keep their fixed 15 s window.
    def test_linux_window_stays_fixed_at_15_seconds(self):
        with patch("random.choice", side_effect=lambda seq: seq[-1]):
            self.assertEqual(self.observe_delay(LINUX_CONFIG), 15.0)


if __name__ == "__main__":
    unittest.main()
