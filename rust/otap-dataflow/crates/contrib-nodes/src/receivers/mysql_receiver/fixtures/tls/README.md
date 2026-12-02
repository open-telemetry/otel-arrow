# MySQL TLS fixture

This is a real-server fixture preflight, **not receiver qualification**.
It needs Python 3.10+ (standard library only) and a local Docker daemon using
Linux containers. No Rust feature, host database driver, OpenSSL installation,
host trust-store change, or fixed host port is needed. Missing Docker is a
failure, never a skipped or empty passing test.

From the `mysql_receiver` directory:

```sh
python ci/run.py
python -m unittest discover -s ci -p 'test_*.py' -v
```

Standalone `ci/run.py` is a fixture-only preflight, not receiver qualification.
This stage has no receiver consumer or integration workflow manifest.
The helper tests are offline and do not establish live-server compatibility.

## Image and isolation

`image.txt` pins the official Docker Library `mysql:8.4.13` multi-platform index
by SHA-256, supporting Linux amd64 and arm64. The digest was resolved from
`registry-1.docker.io/v2/library/mysql/manifests/8.4.13` and checked against the
manifest response's SHA-256. Updating it requires checking both the registry
digest and the reported Oracle MySQL 8.4 version, then rerunning live preflight.

Each invocation uses a UUID container name and ownership label, an OS-assigned
`127.0.0.1` host port, bounded memory/CPU/PIDs, and size-limited temporary
filesystems for data and secrets. Scripts are copied as LF-normalized tar
members; no host bind mount or fixture image build is needed. The shared pinned
image cache is intentionally not removed.

The server has a finite `max_connections=64` budget with headroom for
administrative probes and later fixture consumers. Re-evaluate this bound if
the test scope expands; do not serialize tests or retry failed cases to hide
capacity errors. This is not a claim of immediate remote query termination.

The container generates a fresh CA and server key, two-day certificates with
DNS SANs `mysql.fixture` and `localhost`, and IP SANs `127.0.0.1` and `::1`.
Reader and provisioning passwords are independently random. Root is confined
to `localhost`; the separate reader uses `caching_sha2_password`, `REQUIRE SSL`,
and only per-table SELECT grants. Admin credentials never leave the container.
Neither passwords nor credential-bearing SQL are command-line arguments.
Only `ca.pem`, `username`, and `password` are exported using checked
`docker exec head` reads: Docker's archive-based `cp` cannot read tmpfs.
Each read has a ten-second deadline and rejects empty/oversized output
(CA: 16 KiB; username/password: 64 bytes each), with mode 0600 set at creation.

General, slow-query, binary, and Docker container logging are disabled. The
runner captures subprocess output and reports only safe phases, numeric error
codes, and states; it never dumps queries, rows, credentials, or raw logs.
Do not enable shell tracing or publish the temporary directory as an artifact.

## Preflight guarantees

Readiness polls the initialized marker and an authenticated reader `SELECT 1`.
Only initialization and connection-not-yet-available errors retry; authentication,
TLS, and unexpected failures stop immediately. Pulling is bounded to five minutes,
readiness to three minutes plus at most forty seconds for the last inspect/probe,
and each Docker call to at most thirty seconds (SQL calls: ten seconds).
Published-endpoint handshakes have an absolute five-second deadline each.

The preflight checks the exact pinned server product/version, required TLS,
reader authentication plugin and SSL requirement, table counts, SELECT-only
grants, denied INSERT/UPDATE/DELETE/temporary-table creation, and denied
plaintext authentication. A small unauthenticated MySQL SSLRequest from Python
checks the actual published loopback endpoint using only the exported CA:
DNS and IP verification succeed; an incorrect DNS hostname must fail.
The in-container authenticated client independently uses `VERIFY_IDENTITY`.

Success is reported only after owned-container removal is verified and host
temporary files are deleted. Startup failures, test failures, Ctrl-C, and SIGTERM
also run cleanup. Cleanup refuses mismatched names/labels and removes by immutable
container ID, never by a global prune. SIGKILL, host failure, or a lost daemon
cannot guarantee cleanup; a cleanup error is a failure, not a pass. For manual
recovery, inspect the exact `otel-mysql-<UUID>` container and matching
`org.opentelemetry.mysql-fixture=<UUID>` label before removing only that container.

## Fixture interface for later live tests

`ci/run.py` exports `running_fixture()`, a context manager. Inside its scope,
call `fixture.preflight()` before starting a consumer. `fixture.connection`
is a dictionary; `fixture.metadata_path` is its JSON file. Both are valid only
until scope exit:

```json
{
  "host": "127.0.0.1",
  "port": 49152,
  "server_name": "localhost",
  "database": "receiver_fixture",
  "ca_file": "<private temporary directory>/ca.pem",
  "username_file": "<private temporary directory>/username",
  "password_file": "<private temporary directory>/password"
}
```

Enter `running_fixture()` on Python's main thread; other threads fail before
resources are created. Importing the module changes no signal handlers.
Each scope temporarily replaces the SIGTERM handler with a `KeyboardInterrupt`
handler, including during startup, so termination unwinds owned cleanup.
The prior handler (including custom handlers) is restored after cleanup, even
on failure; nested scopes restore the outer scope's handler. Custom SIGTERM
policy is suspended while a fixture scope is active. The standalone CLI uses
the same scope and retains interrupt exit status 130.

The port above is illustrative, not reserved. Credentials are UTF-8/ASCII files
without trailing newlines; the JSON contains paths, never credential values.
Use `host`/`port` with CA and hostname verification. The certificate covers
either `host` or `server_name`. Future runners can pass the metadata path to a
child process, await that process within the scope, then let cleanup run.
Never put credential contents in child argv, logs, or retained artifacts.
Host files use a private temporary directory and mode 0600; on Windows,
protection also depends on the user's temporary-directory ACL.

The read-only `receiver_fixture` schema contains:

- `scalar_events`: signed BIGINT minimum, negative, zero, positive, and maximum.
- `composite_events`: three tied timestamps with signed IDs and microsecond
  progression, ordered by `(event_ts, event_id)`.
- `snapshot_rows`: duplicate projected rows and NULLs.
- `exact_types`: wide integers, DECIMAL(65,30), BIT, BOOLEAN, non-ASCII UTF-8,
  binary bytes, temporal precision, JSON, and NULL.
- `oversize_rows`: a 1 MiB + 1 byte blob for bounded-reader tests.
- `invalid_values`: zero dates, raw invalid UTF-8 bytes in VARBINARY, and GEOMETRY.

These are initial conversion/query fixtures, not assertions about the eventual
receiver's mappings. Raw invalid bytes are binary values, not a promise that
MySQL will return malformed UTF-8 from a text column. Provisioning relaxes
zero-date checks only in its session; consumer sessions retain server defaults.
