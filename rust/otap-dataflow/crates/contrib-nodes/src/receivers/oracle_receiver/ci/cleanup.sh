#!/usr/bin/env bash

set -euo pipefail

artifact_dir="${OTEL_ARROW_INTEGRATION_ARTIFACT_DIR:?artifact directory is required}"
runner_temp="${RUNNER_TEMP:-$artifact_dir/tmp}"
mkdir -p "$artifact_dir"

# Only the creating shell receives this pointer after its exclusive mkdir.
# The integration runner's separate cleanup invocation owns no fixture.
fixture_dir="${OTAP_ORACLE_CI_FIXTURE_DIR:-}"
if [[ -z "$fixture_dir" ]]; then
  exit 0
fi
if [[ "$fixture_dir" != "$runner_temp/oracle-receiver-fixture" ]]; then
  echo "Invalid Oracle fixture ownership directory; refusing cleanup." >&2
  exit 1
fi
cleanup_status=0
container_file="$runner_temp/oracle-container-id"
if [[ -f "$container_file" ]]; then
  container_id="$(cat "$container_file")"
  if [[ ! "$container_id" =~ ^[0-9a-f]{64}$ ]]; then
    echo "Invalid Oracle fixture container ID; refusing cleanup." >&2
    exit 1
  fi
  if ! docker logs "$container_id" > "$artifact_dir/oracle-container.log" 2>&1; then
    echo "Warning: failed to capture Oracle container logs." >&2
  fi
  if ! docker rm --force "$container_id" > /dev/null 2>&1; then
    echo "Failed to remove Oracle container." >&2
    cleanup_status=1
  else
    rm -f "$container_file"
  fi
fi
rm -f "$runner_temp/oracle-password"
if [[ "$cleanup_status" == 0 ]]; then
  rmdir "$fixture_dir"
fi
exit "$cleanup_status"
