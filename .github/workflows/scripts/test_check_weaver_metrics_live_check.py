#!/usr/bin/env python3
# Copyright The OpenTelemetry Authors
# SPDX-License-Identifier: Apache-2.0
"""Unit tests for check_weaver_metrics_live_check.py."""

import io
import json
from pathlib import Path
import tempfile
import unittest

import check_weaver_metrics_live_check as checker


def metric_sample(
    name: str,
    highest: str | None = "improvement",
    advice: list[dict] | None = None,
    data_points: list[dict] | None = None,
) -> dict:
    default_dp = [
        {
            "live_check_result": {
                "highest_advice_level": None,
                "all_advice": [],
            }
        }
    ]
    return {
        "metric": {
            "name": name,
            "data_points": data_points if data_points is not None else default_dp,
            "live_check_result": {
                "highest_advice_level": highest,
                "all_advice": advice if advice is not None else [],
            },
        }
    }


class CheckWeaverMetricsLiveCheckTest(unittest.TestCase):
    def write_report(self, payload: object) -> Path:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        path = Path(tmp.name) / "live_check.json"
        path.write_text(json.dumps(payload), encoding="utf-8")
        return path

    def test_passes_when_metrics_are_declared_clean_and_cover_prefixes(self):
        report = self.write_report(
            {
                "samples": [
                    {"log": {"event_name": "tls.handshake.failed"}},
                    metric_sample("engine.cpu.utilization"),
                    metric_sample(
                        "channel.sender.messages",
                        data_points=[
                            {
                                "attributes": [
                                    {
                                        "name": "signal",
                                        "live_check_result": {
                                            "highest_advice_level": "information",
                                            "all_advice": [],
                                        },
                                    }
                                ],
                                "exemplars": [
                                    {
                                        "filtered_attributes": [
                                            {
                                                "name": "outcome",
                                                "live_check_result": {
                                                    "highest_advice_level": None,
                                                    "all_advice": [],
                                                },
                                            }
                                        ],
                                        "live_check_result": {
                                            "highest_advice_level": None,
                                            "all_advice": [],
                                        },
                                    }
                                ],
                                "live_check_result": {
                                    "highest_advice_level": None,
                                    "all_advice": [],
                                },
                            }
                        ],
                    ),
                ]
            }
        )
        summary = io.StringIO()
        errors = io.StringIO()
        code = checker.validate_report(
            report,
            ["engine.cpu.utilization", "channel.sender.messages", "unused.metric"],
            ["engine.cpu.", "channel.sender."],
            summary_stream=summary,
            error_stream=errors,
        )
        self.assertEqual(code, 0, errors.getvalue())
        self.assertEqual(errors.getvalue(), "")
        self.assertIn("| `engine.cpu.utilization` | 1 | 1 | improvement |", summary.getvalue())
        self.assertIn("| `channel.sender.messages` | 1 | 1 | improvement |", summary.getvalue())
        self.assertNotIn("unused.metric", summary.getvalue())

    def test_fails_on_undeclared_emitted_metric(self):
        report = self.write_report(
            {
                "samples": [
                    metric_sample("engine.cpu.utilization"),
                    metric_sample("surprise.metric"),
                ]
            }
        )
        summary = io.StringIO()
        errors = io.StringIO()
        code = checker.validate_report(
            report,
            ["engine.cpu.utilization"],
            ["engine.cpu."],
            summary_stream=summary,
            error_stream=errors,
        )
        self.assertEqual(code, 1)
        self.assertIn("Emitted metric `surprise.metric`", errors.getvalue())
        self.assertIn("| `surprise.metric` | 1 | 1 | undeclared |", summary.getvalue())

    def test_fails_on_missing_required_prefix(self):
        report = self.write_report(
            {"samples": [metric_sample("engine.cpu.utilization")]}
        )
        errors = io.StringIO()
        code = checker.validate_report(
            report,
            ["engine.cpu.utilization", "pipeline.uptime"],
            ["engine.cpu.", "pipeline.uptime"],
            error_stream=errors,
        )
        self.assertEqual(code, 1)
        self.assertIn("prefix `pipeline.uptime`", errors.getvalue())

    def test_fails_on_nested_datapoint_and_exemplar_violations_and_escapes_messages(self):
        report = self.write_report(
            {
                "samples": [
                    metric_sample(
                        "channel.sender.messages",
                        highest="improvement",
                        data_points=[
                            {
                                "attributes": [
                                    {
                                        "name": "bad.attr",
                                        "live_check_result": {
                                            "highest_advice_level": "violation",
                                            "all_advice": [
                                                {
                                                    "id": "missing_attribute",
                                                    "level": "violation",
                                                    "message": "100% bad\nattr",
                                                }
                                            ],
                                        },
                                    }
                                ],
                                "exemplars": [
                                    {
                                        "filtered_attributes": [
                                            {
                                                "name": "bad.exemplar",
                                                "live_check_result": {
                                                    "highest_advice_level": "violation",
                                                    "all_advice": [
                                                        {
                                                            "id": "type_mismatch",
                                                            "level": "violation",
                                                            "message": "wrong type",
                                                        }
                                                    ],
                                                },
                                            }
                                        ]
                                    }
                                ],
                            }
                        ],
                    )
                ]
            }
        )
        errors = io.StringIO()
        code = checker.validate_report(
            report,
            ["channel.sender.messages"],
            ["channel.sender."],
            error_stream=errors,
        )
        self.assertEqual(code, 1)
        out = errors.getvalue()
        self.assertIn("[missing_attribute] 100%25 bad attr", out)
        self.assertIn("[type_mismatch] wrong type", out)

    def test_fails_when_required_prefix_only_has_empty_data_points(self):
        report = self.write_report(
            {
                "samples": [
                    metric_sample(
                        "engine.cpu.utilization",
                        highest="violation",
                        advice=[
                            {
                                "id": "bad_unit",
                                "level": "violation",
                                "message": "wrong unit",
                            }
                        ],
                        data_points=[],
                    ),
                    metric_sample("surprise.empty", data_points=[]),
                ]
            }
        )
        summary = io.StringIO()
        errors = io.StringIO()
        code = checker.validate_report(
            report,
            ["engine.cpu.utilization"],
            ["engine.cpu."],
            summary_stream=summary,
            error_stream=errors,
        )
        self.assertEqual(code, 1)
        out = errors.getvalue()
        self.assertIn("prefix `engine.cpu.` and at least one datapoint", out)
        self.assertIn("[bad_unit] wrong unit", out)
        self.assertIn("Emitted metric `surprise.empty`", out)
        self.assertIn("| `engine.cpu.utilization` | 1 | 0 | violation |", summary.getvalue())
        self.assertIn("| `surprise.empty` | 1 | 0 | undeclared |", summary.getvalue())

    def test_fails_on_malformed_report_or_missing_live_check_result(self):
        report = self.write_report(
            {
                "samples": [
                    {"metric": {"name": "engine.cpu.utilization"}},
                ]
            }
        )
        errors = io.StringIO()
        code = checker.validate_report(
            report,
            ["engine.cpu.utilization"],
            ["engine.cpu."],
            error_stream=errors,
        )
        self.assertEqual(code, 1)
        self.assertIn("missing `live_check_result`", errors.getvalue())


if __name__ == "__main__":
    unittest.main()
