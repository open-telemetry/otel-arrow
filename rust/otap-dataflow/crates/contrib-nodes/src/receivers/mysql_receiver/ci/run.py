#!/usr/bin/env python3
# Copyright The OpenTelemetry Authors
# SPDX-License-Identifier: Apache-2.0

"""Real MySQL fixture preflight; no Python packages or receiver feature required."""

import contextlib
import io
import json
import os
from pathlib import Path
import re
import signal
import socket
import ssl
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import uuid

FIXTURES = Path(__file__).resolve().parents[1] / "fixtures" / "tls"
IMAGE = (FIXTURES / "image.txt").read_text(encoding="ascii").strip()
VERSION = IMAGE.split("@")[0].split(":")[1]
OWNER_LABEL = "org.opentelemetry.mysql-fixture"
TABLES = ("scalar_events", "composite_events", "snapshot_rows", "exact_types",
          "oversize_rows", "invalid_values")


class FixtureError(RuntimeError):
    """Contains only fixture-owned, non-sensitive diagnostics."""


def require(condition, message):
    if not condition:
        raise FixtureError(message)


def docker(*args, input=None, timeout=30, check=True):
    try:
        result = subprocess.run(
            ["docker", *args], input=input, capture_output=True, timeout=timeout,
            check=False,
        )
    except FileNotFoundError:
        raise FixtureError("docker.unavailable: install/start local Linux Docker") from None
    except subprocess.TimeoutExpired:
        raise FixtureError(f"docker.{args[0]}: deadline exceeded; output suppressed") from None
    except OSError:
        raise FixtureError(f"docker.{args[0]}: could not execute; output suppressed") from None
    require(not check or result.returncode == 0,
            f"docker.{args[0]}: exit {result.returncode}; output suppressed")
    return result


def mysql_error(result):
    match = re.search(rb"(?m)^ERROR (\d{4}) \(", result.stderr)
    return int(match[1]) if match else None


def readiness(result):
    if result.returncode == 75:
        return "initializing"
    if result.returncode == 0:
        require(result.stdout.strip() == b"1", "readiness.invalid-response")
        return "ready"
    code = mysql_error(result)
    if code in (2002, 2003):
        return "connecting"
    reason = {1045: "authentication", 2026: "tls", 3159: "tls-required"}.get(
        code, "client-failure")
    raise FixtureError(f"readiness.{reason}: MySQL error {code}; output suppressed")


def parse_inspect(raw, name, owner):
    try:
        item = json.loads(raw)
        owned = (item["Name"] == "/" + name
                 and item["Config"]["Labels"][OWNER_LABEL] == owner)
        state = item["State"]["Status"]
        exit_code = item["State"]["ExitCode"]
    except (ValueError, KeyError, TypeError):
        raise FixtureError("docker.inspect: invalid metadata") from None
    require(owned, "cleanup.ownership: refusing a container without our name and label")
    require(state in ("created", "running", "paused", "restarting", "removing", "exited", "dead")
            and type(exit_code) is int, "docker.inspect: invalid state")
    return item


def parse_port(item):
    try:
        bindings = item["NetworkSettings"]["Ports"]["3306/tcp"]
        require(isinstance(bindings, list) and len(bindings) == 1,
                "docker.port: expected one loopback binding")
        binding = bindings[0]
        require(isinstance(binding["HostPort"], str) and
                re.fullmatch(r"[0-9]{1,5}", binding["HostPort"]), "docker.port: invalid port")
        port = int(binding["HostPort"])
        require(binding["HostIp"] == "127.0.0.1" and 0 < port <= 65535,
                "docker.port: expected an assigned loopback port")
        return port
    except (ValueError, KeyError, TypeError):
        raise FixtureError("docker.port: invalid metadata") from None


def check_server(raw):
    try:
        product, cipher, protocol = raw.decode("ascii").strip().splitlines()
        version, comment, secure = product.split("\t")
        require(version == VERSION and comment == "MySQL Community Server - GPL",
                "preflight.product: expected the pinned Oracle MySQL 8.4 server")
        require(secure == "1" and cipher.startswith("Ssl_cipher\t") and
                len(cipher.split("\t")) == 2 and bool(cipher.split("\t")[1]) and
                protocol in ("Ssl_version\tTLSv1.2", "Ssl_version\tTLSv1.3"),
                "preflight.tls: verified reader session must use TLS")
    except (UnicodeError, ValueError):
        raise FixtureError("preflight.product: invalid server metadata") from None


def fixture_archive():
    files = {
        "start-mysql.sh": "fixture/start-mysql.sh",
        "init.sql": "docker-entrypoint-initdb.d/10-fixture.sql",
        "create-reader.sh": "docker-entrypoint-initdb.d/20-reader.sh",
    }
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w") as archive:
        for source, destination in files.items():
            content = (FIXTURES / source).read_text(encoding="ascii").encode("ascii")
            entry = tarfile.TarInfo(destination)
            entry.size = len(content)
            entry.mode = 0o755 if source.endswith(".sh") else 0o644
            archive.addfile(entry, io.BytesIO(content))
    return buffer.getvalue()


def receive_exact(stream, size, deadline):
    data = bytearray()
    while len(data) < size:
        remaining = deadline - time.monotonic()
        require(remaining > 0, "preflight.handshake: deadline exceeded")
        stream.settimeout(remaining)
        chunk = stream.recv(size - len(data))
        require(bool(chunk), "preflight.handshake: truncated greeting")
        data.extend(chunk)
    return bytes(data)


def verify_endpoint(port, ca_file, server_name):
    """Upgrade the published MySQL socket to TLS without sending credentials."""
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.minimum_version = ssl.TLSVersion.TLSv1_2
    context.load_verify_locations(cafile=ca_file)
    deadline = time.monotonic() + 5
    with socket.create_connection(("127.0.0.1", port), timeout=5) as stream:
        header = receive_exact(stream, 4, deadline)
        size = int.from_bytes(header[:3], "little")
        require(header[3] == 0 and 16 <= size <= 4096,
                "preflight.handshake: invalid greeting header")
        greeting = receive_exact(stream, size, deadline)
        version_end = greeting.find(b"\0", 1)
        flags_offset = version_end + 14
        require(greeting[0] == 10 and version_end > 1 and flags_offset + 2 <= size,
                "preflight.handshake: unsupported greeting")
        flags = int.from_bytes(greeting[flags_offset:flags_offset + 2], "little")
        require(flags & 0x0800, "preflight.handshake: server does not advertise TLS")
        # CLIENT_PROTOCOL_41 | CLIENT_SSL | CLIENT_SECURE_CONNECTION.
        request = struct.pack("<IIB23x", 0x8A00, 16 * 1024 * 1024, 45)
        remaining = deadline - time.monotonic()
        require(remaining > 0, "preflight.handshake: deadline exceeded")
        stream.settimeout(remaining)
        stream.sendall(b"\x20\x00\x00\x01" + request)
        remaining = deadline - time.monotonic()
        require(remaining > 0, "preflight.handshake: deadline exceeded")
        stream.settimeout(remaining)
        with context.wrap_socket(stream, server_hostname=server_name) as secured:
            require(secured.version() in ("TLSv1.2", "TLSv1.3"), "preflight.tls: bad version")


class Fixture:
    def __init__(self):
        self.owner = uuid.uuid4().hex
        self.name = "otel-mysql-" + self.owner
        self.temporary = tempfile.TemporaryDirectory(prefix="otel-mysql-")
        self.directory = Path(self.temporary.name)
        self.create_attempted = False
        self.connection = {}

    def inspect(self, container=None):
        result = docker("inspect", "--type=container", "--format", "{{json .}}",
                        container or self.name)
        return parse_inspect(result.stdout, self.name, self.owner)

    def query(self, sql, *, admin=False, probe=False, extra=()):
        account = "admin" if admin else "reader"
        command = (f"exec mysql --defaults-extra-file=/run/fixture/{account}.cnf "
                   '--batch --raw --skip-column-names "$@"')
        if probe:
            command = "test -f /run/fixture/initialized || exit 75; " + command
        return docker("exec", "-i", self.name, "bash", "-c", command, "mysql", *extra,
                      input=sql.encode("ascii"), check=False, timeout=10)

    def select(self, sql, *, admin=False):
        result = self.query(sql, admin=admin)
        require(result.returncode == 0,
                f"preflight.query: MySQL error {mysql_error(result)}; output suppressed")
        return result.stdout

    def wait_ready(self, timeout=180):
        deadline = time.monotonic() + timeout
        last = "initializing"
        while time.monotonic() < deadline:
            item = self.inspect()
            require(item["State"]["Status"] == "running",
                    f"readiness.stopped: exit {item['State']['ExitCode']}")
            last = readiness(self.query("SELECT 1;", probe=True))
            if last == "ready":
                return parse_port(item)
            time.sleep(0.5)
        raise FixtureError(f"readiness.timeout: last state {last}")

    def export_connection_files(self):
        for filename, limit in (("ca.pem", 16384), ("username", 64), ("password", 64)):
            content = docker("exec", self.name, "head", "-c", str(limit + 1), "--",
                             f"/run/fixture/{filename}", timeout=10).stdout
            require(0 < len(content) <= limit, f"fixture.export: invalid {filename} size")
            with open(self.directory / filename, "xb",
                      opener=lambda path, flags: os.open(path, flags, 0o600)) as exported:
                exported.write(content)

    def start(self):
        require(docker("info", "--format", "{{.OSType}}").stdout.strip() == b"linux",
                "docker.platform: a local Linux-container daemon is required")
        require(re.fullmatch(r"mysql:8\.4\.\d+@sha256:[0-9a-f]{64}", IMAGE),
                "fixture.image: expected an official, digest-pinned MySQL 8.4 image")
        docker("pull", IMAGE, timeout=300)
        self.create_attempted = True
        docker("create", "--name", self.name, "--label", f"{OWNER_LABEL}={self.owner}",
               "--publish", "127.0.0.1::3306", "--log-driver", "none",
               "--memory", "1g", "--cpus", "1", "--pids-limit", "256",
               "--tmpfs", "/var/lib/mysql:rw,nosuid,size=512m",
               "--tmpfs", "/run/fixture:rw,nosuid,noexec,size=1m",
               "--entrypoint", "bash", IMAGE, "/fixture/start-mysql.sh")
        docker("cp", "-", self.name + ":/", input=fixture_archive())
        docker("start", self.name)
        port = self.wait_ready()
        self.export_connection_files()
        self.connection = {
            "host": "127.0.0.1", "port": port, "server_name": "localhost",
            "database": "receiver_fixture", "ca_file": str(self.directory / "ca.pem"),
            "username_file": str(self.directory / "username"),
            "password_file": str(self.directory / "password"),
        }
        self.metadata_path = self.directory / "connection.json"
        self.metadata_path.write_text(json.dumps(self.connection) + "\n", encoding="ascii")
        os.chmod(self.metadata_path, 0o600)

    def preflight(self):
        check_server(self.select(
            "SELECT VERSION(), @@version_comment, @@require_secure_transport;"
            "SHOW SESSION STATUS LIKE 'Ssl_cipher';"
            "SHOW SESSION STATUS LIKE 'Ssl_version';"))
        require(self.select("SELECT plugin, ssl_type FROM mysql.user "
                            "WHERE User REGEXP '^reader_[0-9a-f]{16}$';", admin=True)
                == b"caching_sha2_password\tANY\n", "preflight.account: incorrect authentication")
        counts = self.select("SELECT " + ", ".join(
            f"(SELECT COUNT(*) FROM {table})" for table in TABLES) + ";")
        require(counts == b"5\t5\t3\t1\t1\t1\n", "preflight.data: fixture tables incomplete")
        grants = self.select("SHOW GRANTS;").decode("ascii").splitlines()
        expected = {"USAGE ON *.*"} | {f"SELECT ON `receiver_fixture`.`{t}`" for t in TABLES}
        actual = set()
        for grant in grants:
            match = re.fullmatch(r"GRANT (.+) TO `reader_[0-9a-f]{16}`@`%`", grant)
            require(match is not None, "preflight.grants: unexpected grant")
            actual.add(match[1])
        require(actual == expected, "preflight.grants: reader must have only table SELECT")
        for sql in ("INSERT INTO scalar_events VALUES (2, 'denied');",
                    "UPDATE scalar_events SET payload = payload WHERE FALSE;",
                    "DELETE FROM scalar_events WHERE FALSE;",
                    "CREATE TEMPORARY TABLE denied_write (id INT);"):
            result = self.query(sql)
            require(result.returncode != 0 and mysql_error(result) in (1044, 1142),
                    "preflight.write: expected a privilege denial")
        insecure = self.query("SELECT 1;", extra=("--ssl-mode=DISABLED",))
        # MySQL 8.4 checks account REQUIRE SSL before require_secure_transport.
        require(insecure.returncode != 0 and mysql_error(insecure) in (1045, 3159),
                "preflight.tls: plaintext connection was not rejected")
        for hostname in ("localhost", "127.0.0.1"):
            verify_endpoint(self.connection["port"], self.connection["ca_file"], hostname)
        try:
            verify_endpoint(self.connection["port"], self.connection["ca_file"],
                            "not-mysql.invalid")
        except ssl.SSLCertVerificationError as error:
            require(error.verify_code == 62, "preflight.hostname: unexpected certificate failure")
        else:
            raise FixtureError("preflight.hostname: a mismatched hostname was accepted")

    def close(self):
        try:
            if self.create_attempted:
                result = docker("ps", "--all", "--no-trunc", "--filter",
                                f"name=^/{self.name}$", "--format", "{{.ID}}")
                identity = result.stdout.decode("ascii").strip()
                if identity:
                    require(re.fullmatch(r"[0-9a-f]{64}", identity),
                            "cleanup.identity: invalid container ID")
                    self.inspect(identity)
                    docker("rm", "--force", "--volumes", identity)
                    remaining = docker("ps", "--all", "--quiet", "--filter", f"id={identity}")
                    require(not remaining.stdout.strip(), "cleanup.failed: container remains")
        finally:
            self.temporary.cleanup()


@contextlib.contextmanager
def running_fixture():
    """Own fixture resources and scoped SIGTERM handling on the main thread."""
    require(threading.current_thread() is threading.main_thread(),
            "fixture.signal: running_fixture requires the main thread")
    previous_handler = signal.signal(signal.SIGTERM, interrupt)
    try:
        fixture = Fixture()
        try:
            fixture.start()
            yield fixture
        finally:
            fixture.close()
    finally:
        signal.signal(signal.SIGTERM, previous_handler)


def main():
    try:
        with running_fixture() as fixture:
            fixture.preflight()
    except FixtureError as error:
        print(f"MySQL fixture failed: {error}", file=sys.stderr)
        return 1
    except (OSError, ValueError):
        print("MySQL fixture failed: I/O, TLS, or metadata error; details suppressed", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        print("MySQL fixture interrupted; owned cleanup attempted", file=sys.stderr)
        return 130
    print("MySQL TLS fixture preflight passed; owned container and temporary files removed")
    return 0


def interrupt(_signal, _frame):
    raise KeyboardInterrupt


if __name__ == "__main__":
    sys.exit(main())
