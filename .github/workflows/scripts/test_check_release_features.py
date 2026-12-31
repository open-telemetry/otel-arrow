# Copyright The OpenTelemetry Authors
# SPDX-License-Identifier: Apache-2.0

"""Tests for release-only Cargo builds. Run with unittest discovery."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from check_release_features import builds


class ReleaseFeaturesTest(unittest.TestCase):
    # Scenario: A workspace member has public, aggregate and implicit Cargo features.
    # Guarantees: Each gets a separate build, with no cross-package unification.
    def test_matrix(self):
        packages = [
            {"name": "private", "publish": [], "features": {"internal": []}},
            {"name": "other", "publish": ["private"], "features": {}},
            {"name": "plain", "publish": None, "features": {}},
            {
                "name": "exporter",
                "publish": ["crates-io"],
                "features": {
                    "default": ["both"],
                    "both": ["http", "grpc"],
                    "http": [],
                    "grpc": [],
                    "extra": ["dep:extra"],
                },
            },
        ]
        commands = list(builds({"packages": packages}, "linux"))
        base = ["cargo", "build", "--locked", "--release", "-p"]
        for name in ("exporter", "plain"):
            self.assertIn(base + [name], commands)
            self.assertIn(base + [name, "--no-default-features"], commands)
            self.assertIn(base + [name, "--all-features"], commands)
        for feature in ("both", "extra", "http", "grpc"):
            isolated = base + [
                "exporter",
                "--no-default-features",
                "--features",
                feature,
            ]
            self.assertIn(isolated, commands)
        self.assertEqual(len(commands), 10)

    # Scenario: A platform-specific receiver needs a provider and an external SDK.
    # Guarantees: Its isolated build runs once on the matching runner or fails loudly.
    def test_requirements(self):
        rule = {"os": "windows", "requires": ["provider"], "env": "EXAMPLE_SDK"}
        metadata = {
            "packages": [
                {
                    "name": "nodes",
                    "publish": None,
                    "features": {"etw": [], "provider": []},
                },
            ],
            "metadata": {"release-features": {"nodes": {"etw": rule}}},
        }
        linux = list(builds(metadata, "linux"))
        self.assertEqual(len(linux), 4)
        self.assertEqual(linux[-1][-2:], ["--features", "provider"])
        with self.assertRaisesRegex(ValueError, "nodes.*etw.*EXAMPLE_SDK"):
            list(builds(metadata, "windows", {}))
        sdk = {"EXAMPLE_SDK": "/sdk"}
        commands = list(builds(metadata, "windows", sdk, platform_only=True))
        self.assertEqual(len(commands), 1)
        self.assertEqual(
            commands[0][-3:], ["--no-default-features", "--features", "etw,provider"]
        )

    # Scenario: Release metadata drifts from the manifest or names a missing runner.
    # Guarantees: A typo cannot silently drop a build from both jobs.
    def test_invalid_requirements(self):
        nodes = {"name": "nodes", "publish": None, "features": {"a": [], "default": []}}
        for rules in (
            [],
            {"nodes": []},
            {"missing": {"a": {}}},
            {"nodes": {"missing": {}}},
            {"nodes": {"a": {"os": "unknown"}}},
            {"nodes": {"a": {"requires": ["missing"]}}},
            {"nodes": {"a": {"requires": ["default"]}}},
            {"nodes": {"a": {"require": ["b"]}}},
        ):
            metadata = {"packages": [nodes], "metadata": {"release-features": rules}}
            with self.subTest(rules=rules), self.assertRaises((ValueError, TypeError)):
                list(builds(metadata, "linux"))

    # Scenario: The HTTP exporter imports a helper gated by the gRPC feature.
    # Guarantees: Empty, default and all pass, but the HTTP-only release build blocks.
    def test_accidental_dependency(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "Cargo.toml").write_text(
                '[package]\nname = "exporter"\nversion = "0.1.0"\nedition = "2021"\n'
                '[features]\ndefault = ["http", "grpc"]\nhttp = []\ngrpc = []\n'
            )
            (root / "src").mkdir()
            lib = root / "src/lib.rs"
            lib.write_text(
                '#[cfg(feature = "grpc")]\npub mod grpc { pub fn encode() {} }\n'
                '#[cfg(feature = "http")]\npub fn send() { crate::grpc::encode(); }\n'
            )
            subprocess.run(
                ["cargo", "generate-lockfile", "--offline"],
                cwd=root,
                check=True,
                timeout=60,
            )
            script = Path(__file__).with_name("check_release_features.py").resolve()
            command = [sys.executable, script]
            result = subprocess.run(
                command,
                cwd=root,
                text=True,
                capture_output=True,
                timeout=120,
                check=False,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(
                "exporter --no-default-features --features http", result.stderr
            )
            self.assertIn("grpc", result.stderr)
            self.assertIn("Failed: cargo build", result.stderr)
            lib.write_text(lib.read_text().replace('#[cfg(feature = "grpc")]\n', ""))
            subprocess.run(command, cwd=root, check=True, timeout=120)


if __name__ == "__main__":
    unittest.main()
