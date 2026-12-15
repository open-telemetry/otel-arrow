#!/usr/bin/env bash
# Copyright The OpenTelemetry Authors
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail
reader="$(< /run/fixture/username)"
password="$(< /run/fixture/password)"
# Generated hex values need no SQL escaping; credentials travel only over stdin.
{
  printf "CREATE USER '%s'@'%%' IDENTIFIED WITH caching_sha2_password BY '%s' REQUIRE SSL;\n" \
    "$reader" "$password"
  for table in scalar_events composite_events snapshot_rows exact_types \
    oversize_rows invalid_values; do
    printf "GRANT SELECT ON receiver_fixture.%s TO '%s'@'%%';\n" "$table" "$reader"
  done
} | mysql --defaults-extra-file=/run/fixture/admin.cnf --batch
touch /run/fixture/initialized
