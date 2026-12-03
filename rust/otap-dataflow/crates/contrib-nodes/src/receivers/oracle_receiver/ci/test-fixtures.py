#!/usr/bin/env python3
# Copyright The OpenTelemetry Authors
# SPDX-License-Identifier: Apache-2.0

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


CI = Path(__file__).resolve().parent
CONTAINER_ID = "a" * 64


class FixtureOwnershipTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="oracle-ci-fixture-")
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.fixture = self.root / "oracle-receiver-fixture"
        self.environment = {
            key: value for key, value in os.environ.items()
            if key != "OTAP_ORACLE_CI_FIXTURE_DIR"
        }
        self.environment.update(
            OTEL_ARROW_INTEGRATION_ARTIFACT_DIR=(self.root / "artifacts").as_posix(),
            RUNNER_TEMP=self.root.as_posix(),
            DOCKER_CALLS=(self.root / "docker-calls").as_posix(),
        )

    def seed_owner(self):
        self.fixture.mkdir()
        (self.root / "oracle-container-id").write_text(CONTAINER_ID)
        (self.root / "oracle-password").write_text("fixture-canary")

    def run_script(self, name, owned=False, fail_command=""):
        environment = self.environment.copy()
        if owned:
            environment["OTAP_ORACLE_CI_FIXTURE_DIR"] = self.fixture.as_posix()
        environment["FAIL_COMMAND"] = fail_command
        return subprocess.run(
            [
                shutil.which("bash"), "-c",
                'docker() { printf "%s\\n" "$*" >> "$DOCKER_CALLS"; '
                '[[ "$1" != "$FAIL_COMMAND" ]]; }; export -f docker; bash "$1"',
                "fixture-test", str(CI / name),
            ],
            env=environment, capture_output=True, text=True, timeout=30,
            check=False,
        )

    # Scenario: A second invocation refuses an existing fixture and its runner then calls cleanup.
    # Guarantees: Neither step can remove the first invocation's container or password.
    def test_refused_invocation_and_runner_cleanup_preserve_owner(self):
        self.seed_owner()
        self.assertNotEqual(self.run_script("run.sh").returncode, 0)
        self.assertEqual(self.run_script("cleanup.sh").returncode, 0)
        self.assertEqual((self.root / "oracle-container-id").read_text(), CONTAINER_ID)
        self.assertEqual((self.root / "oracle-password").read_text(), "fixture-canary")
        self.assertFalse((self.root / "docker-calls").exists())

    # Scenario: The creating shell passes its exclusively claimed state to cleanup.
    # Guarantees: Cleanup removes only that recorded container and releases the fixture claim.
    def test_owner_cleanup_uses_exact_container(self):
        self.seed_owner()
        self.assertEqual(self.run_script("cleanup.sh", owned=True).returncode, 0)
        self.assertEqual(
            (self.root / "docker-calls").read_text().splitlines(),
            [f"logs {CONTAINER_ID}", f"rm --force {CONTAINER_ID}"],
        )
        self.assertFalse(self.fixture.exists())

    # Scenario: Docker fails before producing a container ID after exclusive fixture acquisition.
    # Guarantees: The creating shell's EXIT trap releases its own claim while retaining the failure.
    def test_start_failure_runs_owning_cleanup_trap(self):
        self.assertNotEqual(self.run_script("run.sh", fail_command="run").returncode, 0)
        self.assertFalse(self.fixture.exists())
        self.assertEqual(len((self.root / "docker-calls").read_text().splitlines()), 1)

    # Scenario: A claimed state file contains an invalid container identifier.
    # Guarantees: Cleanup fails explicitly and never asks Docker to remove a guessed resource.
    def test_invalid_identifier_never_reaches_docker(self):
        self.seed_owner()
        (self.root / "oracle-container-id").write_text("unowned-container")
        self.assertNotEqual(self.run_script("cleanup.sh", owned=True).returncode, 0)
        self.assertFalse((self.root / "docker-calls").exists())

    # Scenario: Removing the owned container fails.
    # Guarantees: The claim and ID survive for explicit recovery, but its password file is removed.
    def test_remove_failure_retains_claim(self):
        self.seed_owner()
        self.assertNotEqual(
            self.run_script("cleanup.sh", owned=True, fail_command="rm").returncode, 0
        )
        self.assertTrue((self.root / "oracle-container-id").exists())
        self.assertFalse((self.root / "oracle-password").exists())

    # Scenario: The Linux fixture starts an OOB-enabled database behind Docker networking.
    # Guarantees: Both credential consumers use the direct bridge endpoint, never a published proxy.
    def test_connection_bypasses_published_port_proxy(self):
        environment = self.environment.copy()
        environment["FIXTURE_CONTAINER_ID"] = CONTAINER_ID
        environment["EXPECTED_ENDPOINT"] = "//172.17.0.23:1521/FREEPDB1"
        result = subprocess.run(
            [
                shutil.which("bash"), "-c",
                r'''
docker() {
  case "$1" in
    run)
      shift
      bridge=false
      while [[ $# -gt 0 ]]; do
        case "$1" in
          --publish|--publish=*|-p) return 91 ;;
          --network) [[ "$2" == bridge ]] || return 92; bridge=true; shift ;;
          --cidfile) printf '%s' "$FIXTURE_CONTAINER_ID" > "$2"; shift ;;
        esac
        shift
      done
      "$bridge"
      ;;
    inspect) printf '172.17.0.23\n' ;;
    logs|rm) return 0 ;;
    *) return 93 ;;
  esac
}
sudo() {
  [[ "$ORACLE_CONNECT_STRING" == "$EXPECTED_ENDPOINT" ]] || return 94
  printf 'DIRECT_ENDPOINT_CONFIRMED\n'
  return 73
}
export -f docker sudo
bash "$1"
''',
                "fixture-network-test", str(CI / "run.sh"),
            ],
            env=environment, capture_output=True, text=True, timeout=30,
            check=False,
        )
        self.assertEqual(result.returncode, 73, result.stderr)
        self.assertIn("DIRECT_ENDPOINT_CONFIRMED", result.stdout)
        self.assertFalse(self.fixture.exists())
        self.assertFalse((self.root / "oracle-container-id").exists())


if __name__ == "__main__":
    unittest.main()
