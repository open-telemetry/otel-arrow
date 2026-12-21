#!/usr/bin/env bash
# Copyright The OpenTelemetry Authors
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail
umask 077
tls=/run/fixture
mkdir -p "$tls"
chmod 0700 "$tls"

openssl req -x509 -newkey rsa:2048 -nodes -sha256 -days 2 \
  -subj '/CN=OTel MySQL fixture CA' \
  -addext 'basicConstraints=critical,CA:TRUE' \
  -addext 'keyUsage=critical,keyCertSign,cRLSign' \
  -keyout "$tls/ca.key" -out "$tls/ca.pem" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -sha256 \
  -subj '/CN=mysql.fixture' \
  -keyout "$tls/server.key" -out "$tls/server.csr" 2>/dev/null
openssl x509 -req -sha256 -days 2 -in "$tls/server.csr" \
  -CA "$tls/ca.pem" -CAkey "$tls/ca.key" -CAcreateserial \
  -extfile <(printf '%s\n' \
    'basicConstraints=critical,CA:FALSE' \
    'keyUsage=critical,digitalSignature,keyEncipherment' \
    'extendedKeyUsage=serverAuth' \
    'subjectAltName=DNS:mysql.fixture,DNS:localhost,IP:127.0.0.1,IP:::1') \
  -out "$tls/server.crt" 2>/dev/null
rm -- "$tls/ca.key" "$tls/ca.srl" "$tls/server.csr"

printf 'reader_%s' "$(openssl rand -hex 8)" > "$tls/username"
printf '%s' "$(openssl rand -hex 32)" > "$tls/password"
printf '%s' "$(openssl rand -hex 32)" > "$tls/admin-password"
{
  printf '[client]\nuser=root\npassword=%s\n' "$(< "$tls/admin-password")"
  printf 'protocol=SOCKET\nsocket=/var/run/mysqld/mysqld.sock\n'
} > "$tls/admin.cnf"
{
  printf '[client]\nuser=%s\npassword=%s\n' \
    "$(< "$tls/username")" "$(< "$tls/password")"
  printf '%s\n' 'protocol=TCP' 'host=localhost' 'port=3306' \
    'database=receiver_fixture' 'default-character-set=utf8mb4' \
    'ssl-mode=VERIFY_IDENTITY' 'ssl-ca=/run/fixture/ca.pem'
} > "$tls/reader.cnf"
chown -R mysql:mysql "$tls"

export MYSQL_ROOT_PASSWORD_FILE="$tls/admin-password"
export MYSQL_ROOT_HOST=localhost MYSQL_INITDB_SKIP_TZINFO=1
# The parallel conformance scope has 17 local owners and 38 scripted TCP
# generations; keep finite headroom for probes and delayed remote closure.
exec /usr/local/bin/docker-entrypoint.sh mysqld \
  --require-secure-transport=ON --tls-version=TLSv1.2,TLSv1.3 \
  --ssl-ca="$tls/ca.pem" --ssl-cert="$tls/server.crt" \
  --ssl-key="$tls/server.key" --bind-address=0.0.0.0 --mysqlx=OFF \
  --skip-log-bin --general-log=OFF --slow-query-log=OFF --local-infile=OFF \
  --default-time-zone=+00:00 --innodb-buffer-pool-size=64M \
  --innodb-redo-log-capacity=32M --max-connections=64
