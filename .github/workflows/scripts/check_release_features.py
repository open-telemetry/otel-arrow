# Copyright The OpenTelemetry Authors
# SPDX-License-Identifier: Apache-2.0

"""Build publishable crates one configuration at a time in the Cargo workspace."""

import argparse
import json
import os
import platform
import subprocess
import sys


def builds(metadata, runner, env=os.environ, *, platform_only=False):
    """Yield separate Cargo invocations so feature unification cannot hide errors."""
    packages = {
        pkg["name"]: pkg["features"].keys() - {"default"}
        for pkg in metadata["packages"]
        if pkg["publish"] is None or "crates-io" in pkg["publish"]
    }
    rules = (metadata.get("metadata") or {}).get("release-features", {})
    if not packages:
        raise ValueError("No crates.io packages found in the workspace")
    if not isinstance(rules, dict):
        raise TypeError("workspace.metadata.release-features must be a table")
    unknown = rules.keys() - packages.keys()
    if unknown:
        raise ValueError(f"Unknown release packages: {sorted(unknown)}")

    for name, features in sorted(packages.items()):
        overrides = rules.get(name, {})
        if not isinstance(overrides, dict):
            raise TypeError(f"{name}: release features must be a table")
        unknown = overrides.keys() - features
        if unknown:
            raise ValueError(f"{name}: unknown release features {sorted(unknown)}")

        base = ["cargo", "build", "--locked", "--release", "-p", name]
        if not platform_only:
            yield base + ["--no-default-features"]
            yield base
            yield base + ["--all-features"]

        for feature in sorted(features):
            rule = overrides.get(feature, {})
            context = f"{name} feature {feature}"
            if not isinstance(rule, dict) or rule.keys() - {"os", "requires", "env"}:
                raise ValueError(f"{context}: unknown release requirement {rule}")
            target = rule.get("os")
            if target is not None and target not in ("linux", "windows"):
                raise ValueError(f"{context}: unsupported release OS {target}")
            required = rule.get("requires", [])
            if not isinstance(required, list) or any(
                not isinstance(dep, str) or dep == feature or dep not in features
                for dep in required
            ):
                raise ValueError(f"{context}: invalid companion features {required}")

            if target is None and platform_only:
                continue
            if target is not None and target != runner:
                continue
            variable = rule.get("env")
            if variable is not None and (
                not isinstance(variable, str) or not env.get(variable)
            ):
                raise ValueError(f"{context}: missing environment variable {variable}")
            selected = ",".join([feature, *required])
            yield base + ["--no-default-features", "--features", selected]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--platform-only",
        action="store_true",
        help="Only build features explicitly assigned to this OS",
    )
    args = parser.parse_args()
    query = ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
    metadata = json.loads(subprocess.check_output(query))
    runner = platform.system().lower()
    commands = list(builds(metadata, runner, platform_only=args.platform_only))
    if not commands:
        raise ValueError(f"No release feature builds selected on {runner}")
    for index, command in enumerate(commands, 1):
        print(f"[{index}/{len(commands)}] {' '.join(command)}", flush=True)
        subprocess.run(command, check=True)


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as error:
        sys.exit(f"Failed: {' '.join(error.cmd)}")
    except (TypeError, ValueError) as error:
        sys.exit(str(error))
