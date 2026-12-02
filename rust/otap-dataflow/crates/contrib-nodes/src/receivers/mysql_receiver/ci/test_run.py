# Copyright The OpenTelemetry Authors
# SPDX-License-Identifier: Apache-2.0

import contextlib
import importlib.util
import io
import json
from pathlib import Path
import ssl
import struct
import subprocess
import sys
import tarfile
import textwrap
import threading
import unittest
from unittest.mock import Mock, patch

SPEC = importlib.util.spec_from_file_location("mysql_fixture", Path(__file__).with_name("run.py"))
fixture = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(fixture)


def result(code=0, stdout=b"", stderr=b""):
    return subprocess.CompletedProcess([], code, stdout, stderr)


def metadata(name, owner, *, state="running", address="127.0.0.1", port="49152"):
    return {
        "Name": "/" + name, "Config": {"Labels": {fixture.OWNER_LABEL: owner}},
        "State": {"Status": state, "ExitCode": 0},
        "NetworkSettings": {"Ports": {"3306/tcp": [{"HostIp": address, "HostPort": port}]}},
    }


def run_probe(source, *arguments):
    return subprocess.run(
        [sys.executable, "-B", "-c", textwrap.dedent(source),
         str(Path(__file__).with_name("run.py")), *arguments],
        capture_output=True, text=True, timeout=15, check=False,
    )


class FixtureTests(unittest.TestCase):
    # Scenario: An imported fixture receives SIGTERM during startup or its consumer body.
    # Guarantees: Both default and custom prior policies unwind owned cleanup before restoration.
    def test_imported_sigterm_cleans_up_startup_and_body(self):
        for phase in ("startup", "body"):
            for policy in ("default", "custom"):
                with self.subTest(phase=phase, policy=policy):
                    probe = run_probe("""
                        import importlib.util
                        import signal
                        import sys
                        spec = importlib.util.spec_from_file_location("fixture", sys.argv[1])
                        fixture = importlib.util.module_from_spec(spec)
                        spec.loader.exec_module(fixture)
                        def previous_handler(*_args):
                            raise AssertionError("prior handler ran before cleanup")
                        previous = (previous_handler if sys.argv[3] == "custom"
                                    else signal.SIG_DFL)
                        signal.signal(signal.SIGTERM, previous)
                        class FakeFixture:
                            def start(self):
                                print("start", flush=True)
                                if sys.argv[2] == "startup":
                                    signal.raise_signal(signal.SIGTERM)
                            def close(self):
                                assert signal.getsignal(signal.SIGTERM) is fixture.interrupt
                                print("close", flush=True)
                        fixture.Fixture = FakeFixture
                        try:
                            with fixture.running_fixture():
                                signal.raise_signal(signal.SIGTERM)
                        except KeyboardInterrupt:
                            assert signal.getsignal(signal.SIGTERM) == previous
                            print("restored", flush=True)
                        else:
                            raise AssertionError("SIGTERM did not interrupt the scope")
                    """, phase, policy)
                    self.assertEqual(probe.returncode, 0, probe.stderr)
                    self.assertEqual(probe.stdout.splitlines(), ["start", "close", "restored"])

    # Scenario: Nested imported scopes exit normally or fail during construction, start, body, or close.
    # Guarantees: Inner scopes preserve outer handling, and all exits restore the original custom policy.
    def test_nested_scopes_restore_handlers_on_all_exits(self):
        probe = run_probe("""
            import importlib.util
            import signal
            import sys
            spec = importlib.util.spec_from_file_location("fixture", sys.argv[1])
            fixture = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(fixture)
            original = signal.getsignal(signal.SIGTERM)
            def previous_handler(*_args):
                raise AssertionError("unexpected prior handler call")
            signal.signal(signal.SIGTERM, previous_handler)
            mode = "normal"
            events = []
            class FakeFixture:
                def __init__(self):
                    if mode == "construct":
                        raise RuntimeError(mode)
                def start(self):
                    if mode == "start":
                        raise RuntimeError(mode)
                def close(self):
                    assert signal.getsignal(signal.SIGTERM) is fixture.interrupt
                    events.append("close")
                    if mode == "close":
                        raise RuntimeError(mode)
            fixture.Fixture = FakeFixture
            try:
                for mode in ("normal", "construct", "start", "body", "close"):
                    events.clear()
                    try:
                        with fixture.running_fixture():
                            with fixture.running_fixture():
                                if mode == "body":
                                    raise RuntimeError(mode)
                            assert signal.getsignal(signal.SIGTERM) is fixture.interrupt
                    except RuntimeError as error:
                        assert str(error) == mode
                        assert mode != "normal"
                    else:
                        assert mode == "normal"
                    assert signal.getsignal(signal.SIGTERM) is previous_handler
                    assert len(events) == (0 if mode == "construct" else
                                           1 if mode == "start" else 2)
            finally:
                signal.signal(signal.SIGTERM, original)
        """)
        self.assertEqual(probe.returncode, 0, probe.stderr)

    # Scenario: A worker thread tries to acquire an imported fixture.
    # Guarantees: The main-thread constraint fails explicitly before any fixture resources are created.
    def test_threaded_scope_rejected_before_resource_creation(self):
        errors = []

        def acquire():
            try:
                with fixture.running_fixture():
                    self.fail("worker thread acquired a fixture")
            except Exception as error:
                errors.append(error)

        with patch.object(fixture, "Fixture") as create:
            worker = threading.Thread(target=acquire)
            worker.start()
            worker.join(timeout=15)
        self.assertFalse(worker.is_alive())
        create.assert_not_called()
        self.assertEqual(len(errors), 1)
        self.assertIsInstance(errors[0], fixture.FixtureError)
        self.assertIn("main thread", str(errors[0]))

    # Scenario: The CLI main routine receives SIGTERM while preflight owns a fixture.
    # Guarantees: It retains interrupt status 130, redacted reporting, and cleanup before handler restoration.
    def test_main_sigterm_retains_interrupt_status(self):
        probe = run_probe("""
            import importlib.util
            import signal
            import sys
            spec = importlib.util.spec_from_file_location("fixture", sys.argv[1])
            fixture = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(fixture)
            previous = signal.getsignal(signal.SIGTERM)
            class FakeFixture:
                def start(self):
                    pass
                def preflight(self):
                    signal.raise_signal(signal.SIGTERM)
                def close(self):
                    print("close")
            fixture.Fixture = FakeFixture
            assert fixture.main() == 130
            assert signal.getsignal(signal.SIGTERM) == previous
        """)
        self.assertEqual(probe.returncode, 0, probe.stderr)
        self.assertEqual(probe.stdout, "close\n")
        self.assertEqual(probe.stderr, "MySQL fixture interrupted; owned cleanup attempted\n")

    # Scenario: Docker rejects a command whose stdin and output contain sensitive text.
    # Guarantees: Secrets are never argv content or exception diagnostics.
    def test_docker_redacts_failures(self):
        secret = b"password-and-private-row"
        with patch.object(fixture.subprocess, "run", return_value=result(1, secret, secret)) as run:
            with self.assertRaises(fixture.FixtureError) as caught:
                fixture.docker("exec", "-i", "owned", input=secret)
        self.assertNotIn(secret.decode(), str(caught.exception))
        self.assertEqual(run.call_args.args[0], ["docker", "exec", "-i", "owned"])
        self.assertEqual(run.call_args.kwargs["input"], secret)
        self.assertTrue(run.call_args.kwargs["capture_output"])

    # Scenario: Docker is absent or a subprocess times out with sensitive output.
    # Guarantees: Both conditions fail explicitly without exposing raw exception details.
    def test_docker_unavailable_and_timeout(self):
        for error, message in (
            (FileNotFoundError("private"), "docker.unavailable"),
            (subprocess.TimeoutExpired(["private"], 1, b"private"), "deadline exceeded"),
        ):
            with self.subTest(message=message), patch.object(fixture.subprocess, "run",
                                                            side_effect=error):
                with self.assertRaises(fixture.FixtureError) as caught:
                    fixture.docker("info")
                self.assertIn(message, str(caught.exception))
                self.assertNotIn("private", str(caught.exception))

    # Scenario: Initialization, TCP startup, authentication, and TLS failures are observed.
    # Guarantees: Only known startup states retry; misconfiguration and malformed success fail.
    def test_readiness_classification(self):
        self.assertEqual(fixture.readiness(result(75)), "initializing")
        self.assertEqual(fixture.readiness(result(stdout=b"1\n")), "ready")
        for code in (2002, 2003):
            self.assertEqual(fixture.readiness(result(1, stderr=f"ERROR {code} (HY000)".encode())),
                             "connecting")
        for response in (result(stdout=b"private"), result(1, stderr=b"private"),
                         result(1, stderr=b"ERROR 1045 (28000): private"),
                         result(1, stderr=b"ERROR 2026 (HY000): private")):
            with self.subTest(response=response.returncode):
                with self.assertRaises(fixture.FixtureError) as caught:
                    fixture.readiness(response)
                self.assertNotIn("private", str(caught.exception))

    # Scenario: Docker reports unexpected ownership, wildcard exposure, or malformed ports.
    # Guarantees: Only the exact labeled container and a single assigned loopback port qualify.
    def test_metadata_validation(self):
        good = metadata("owned", "token")
        self.assertEqual(fixture.parse_port(fixture.parse_inspect(
            json.dumps(good), "owned", "token")), 49152)
        for raw in ("null", "{}", "[]", "invalid", json.dumps(metadata("foreign", "token"))):
            with self.subTest(raw=raw), self.assertRaises(fixture.FixtureError):
                fixture.parse_inspect(raw, "owned", "token")
        for address, port in (("0.0.0.0", "1234"), ("::", "1234"),
                              ("127.0.0.1", "0"), ("127.0.0.1", "65536"),
                              ("127.0.0.1", "private"), ("127.0.0.1", True)):
            with self.subTest(address=address, port=port), self.assertRaises(fixture.FixtureError):
                fixture.parse_port(metadata("owned", "token", address=address, port=port))

    # Scenario: Server metadata varies in product, version, cipher, or required transport.
    # Guarantees: Compatibility products and non-TLS sessions cannot pass the fixture preflight.
    def test_server_product_and_tls(self):
        good = (f"{fixture.VERSION}\tMySQL Community Server - GPL\t1\n"
                "Ssl_cipher\tTLS_AES_256_GCM_SHA384\nSsl_version\tTLSv1.3\n").encode()
        fixture.check_server(good)
        for bad in (good.replace(b"MySQL Community Server - GPL", b"MariaDB"),
                    good.replace(fixture.VERSION.encode(), b"8.0.42"),
                    good.replace(b"\t1\n", b"\t0\n"),
                    good.replace(b"TLS_AES_256_GCM_SHA384", b""),
                    good.replace(b"TLSv1.3", b"TLSv1"), b"private", b"\xff"):
            with self.subTest(raw=bad), self.assertRaises(fixture.FixtureError):
                fixture.check_server(bad)

    # Scenario: Fixture scripts are packaged across platforms for parallel native conformance.
    # Guarantees: Only fixed, executable LF paths are copied, with the finite 64-connection budget.
    def test_fixture_archive_and_pin(self):
        self.assertRegex(fixture.IMAGE, r"^mysql:8\.4\.\d+@sha256:[0-9a-f]{64}$")
        with tarfile.open(fileobj=io.BytesIO(fixture.fixture_archive())) as archive:
            self.assertEqual(set(archive.getnames()), {
                "fixture/start-mysql.sh", "docker-entrypoint-initdb.d/10-fixture.sql",
                "docker-entrypoint-initdb.d/20-reader.sh",
            })
            for entry in archive:
                content = archive.extractfile(entry).read()
                self.assertNotIn(b"\r", content)
                self.assertTrue(content.isascii())
                if entry.name.endswith(".sh"):
                    self.assertEqual(entry.mode, 0o755)
                if entry.name == "fixture/start-mysql.sh":
                    self.assertEqual(content.count(b"--max-connections="), 1)
                    self.assertIn(b"--max-connections=64\n", content)

    # Scenario: The published endpoint fragments its MySQL greeting across reads.
    # Guarantees: A bounded SSLRequest precedes CA- and hostname-verified TLS, without credentials.
    def test_tls_upgrade_command(self):
        greeting = b"\x0a8.4.13\0" + b"\x00" * 4 + b"12345678\0" + b"\x00\x08" + b"\0" * 16
        stream = Mock()
        stream.recv.side_effect = [
            bytes([len(greeting), 0]), b"\0\0", greeting[:10], greeting[10:],
        ]
        connected = Mock()
        connected.__enter__ = Mock(return_value=stream)
        connected.__exit__ = Mock(return_value=False)
        secured = Mock()
        secured.version.return_value = "TLSv1.3"
        wrapped = Mock()
        wrapped.__enter__ = Mock(return_value=secured)
        wrapped.__exit__ = Mock(return_value=False)
        context = Mock()
        context.wrap_socket.return_value = wrapped
        with patch.object(fixture.socket, "create_connection", return_value=connected), \
                patch.object(fixture.ssl, "SSLContext", return_value=context) as make_context:
            fixture.verify_endpoint(49152, "ca.pem", "localhost")
        make_context.assert_called_once_with(ssl.PROTOCOL_TLS_CLIENT)
        context.load_verify_locations.assert_called_once_with(cafile="ca.pem")
        context.wrap_socket.assert_called_once_with(stream, server_hostname="localhost")
        self.assertEqual(context.minimum_version, ssl.TLSVersion.TLSv1_2)
        request = stream.sendall.call_args.args[0]
        self.assertEqual(request[:4], b"\x20\0\0\x01")
        self.assertEqual(len(request), 36)
        self.assertEqual(struct.unpack("<I", request[4:8])[0], 0x8A00)

    # Scenario: A greeting is truncated before a TLS handshake can begin.
    # Guarantees: EOF is a classified failure, not an infinite read or empty success.
    def test_truncated_greeting(self):
        with patch.object(fixture.time, "monotonic", return_value=0):
            with self.assertRaisesRegex(fixture.FixtureError, "truncated greeting"):
                fixture.receive_exact(Mock(recv=Mock(side_effect=[b"a", b""])), 4, 5)

    # Scenario: A peer drips bytes until the absolute handshake deadline expires.
    # Guarantees: Progress cannot reset the deadline or keep the fixture alive indefinitely.
    def test_greeting_absolute_deadline(self):
        stream = Mock(recv=Mock(return_value=b"a"))
        with patch.object(fixture.time, "monotonic", side_effect=[0, 6]):
            with self.assertRaisesRegex(fixture.FixtureError, "deadline exceeded"):
                fixture.receive_exact(stream, 4, 5)
        stream.recv.assert_called_once_with(4)

    # Scenario: A mocked Docker daemon creates the fixture and exports its credential files.
    # Guarantees: Ports are OS-assigned, resources are bounded, and metadata exposes only file paths.
    def test_start_command_and_interface(self):
        owned = fixture.Fixture()
        self.addCleanup(owned.temporary.cleanup)

        def invoke(*args, **_kwargs):
            if args[0] == "info":
                return result(stdout=b"linux\n")
            if args[0] == "cp":
                self.assertEqual(args[1], "-", "Docker archives cannot export tmpfs")
            if args[0] == "exec":
                return result(stdout=b"ephemeral-test-value")
            return result()

        with patch.object(fixture, "docker", side_effect=invoke) as docker, \
                patch.object(owned, "wait_ready", return_value=49152):
            owned.start()
        create = next(call.args for call in docker.call_args_list if call.args[0] == "create")
        for argument in ("127.0.0.1::3306", f"{fixture.OWNER_LABEL}={owned.owner}",
                         fixture.IMAGE, "--memory", "--pids-limit", "--log-driver",
                         "/run/fixture:rw,nosuid,noexec,size=1m"):
            self.assertIn(argument, create)
        self.assertNotIn("--env", create)
        self.assertEqual(owned.connection["port"], 49152)
        self.assertNotIn("ephemeral-test-value", owned.metadata_path.read_text())
        self.assertEqual(json.loads(owned.metadata_path.read_text()), owned.connection)
        self.assertEqual(Path(owned.connection["password_file"]).read_text(), "ephemeral-test-value")

    # Scenario: Each tmpfs export reaches its size limit, exceeds it, is empty, fails, or times out.
    # Guarantees: Only bounded exec reads succeed; bytes stay private and failed files are not written.
    def test_tmpfs_exports_are_bounded_checked_and_private(self):
        files = (("ca.pem", 16384), ("username", 64), ("password", 64))
        for index, (filename, limit) in enumerate(files):
            secret = (b"private\x00\xff\r\n" * limit)[:limit]
            for case, response in (
                ("limit", result(stdout=secret)), ("oversize", result(stdout=secret + b"x")),
                ("empty", result()), ("failure", result(1, secret, b"private")),
                ("timeout", subprocess.TimeoutExpired(["docker"], 10, b"private")),
            ):
                with self.subTest(filename=filename, case=case):
                    owned = fixture.Fixture()
                    self.addCleanup(owned.close)
                    responses = [result(stdout=b"opaque") for _ in files]
                    responses[index] = response
                    output = io.StringIO()
                    with patch.object(fixture.subprocess, "run", side_effect=responses) as run, \
                            patch.object(fixture.os, "open", wraps=fixture.os.open) as create, \
                            contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
                        if case == "limit":
                            owned.export_connection_files()
                        else:
                            with self.assertRaises(fixture.FixtureError) as caught:
                                owned.export_connection_files()
                            self.assertNotIn("private", str(caught.exception))
                    self.assertEqual(output.getvalue(), "")
                    self.assertEqual(run.call_count, 3 if case == "limit" else index + 1)
                    for call, (name, maximum) in zip(run.call_args_list, files):
                        self.assertEqual(call.args[0], ["docker", "exec", owned.name, "head", "-c",
                                                       str(maximum + 1), "--", f"/run/fixture/{name}"])
                        self.assertEqual(call.kwargs["timeout"], 10)
                        self.assertTrue(call.kwargs["capture_output"])
                    self.assertEqual(create.call_count, 3 if case == "limit" else index)
                    for call in create.call_args_list:
                        self.assertEqual(call.args[2], 0o600)
                        self.assertTrue(call.args[1] & fixture.os.O_EXCL)
                    if case == "limit":
                        self.assertEqual((owned.directory / filename).read_bytes(), secret)
                    else:
                        self.assertFalse((owned.directory / filename).exists())

    # Scenario: Admin SQL contains a password while the client runs inside the fixture.
    # Guarantees: Both authentication options and secret-bearing SQL stay out of process argv.
    def test_query_keeps_sql_off_argv(self):
        owned = fixture.Fixture()
        self.addCleanup(owned.close)
        sql = "CREATE USER 'test' IDENTIFIED BY 'ephemeral-test-value';"
        with patch.object(fixture, "docker", return_value=result()) as docker:
            owned.query(sql, admin=True)
        self.assertNotIn("ephemeral-test-value", str(docker.call_args.args))
        self.assertEqual(docker.call_args.kwargs["input"], sql.encode())
        self.assertIn("--defaults-extra-file=/run/fixture/admin.cnf", docker.call_args.args[5])

    # Scenario: The preflight sees valid metadata but write or plaintext access might be allowed.
    # Guarantees: Success requires denied writes, denied plaintext, and the negative hostname check.
    def test_preflight_denial_contract(self):
        for allowed in ("neither", "global-tls", "write", "plaintext", "hostname", "wrong-certificate"):
            with self.subTest(allowed=allowed):
                owned = fixture.Fixture()
                self.addCleanup(owned.close)
                owned.connection = {"port": 49152, "ca_file": "ca.pem"}
                server = (f"{fixture.VERSION}\tMySQL Community Server - GPL\t1\n"
                          "Ssl_cipher\tTLS_AES_256_GCM_SHA384\nSsl_version\tTLSv1.3\n").encode()
                grants = ["GRANT USAGE ON *.* TO `reader_0123456789abcdef`@`%`"] + [
                    f"GRANT SELECT ON `receiver_fixture`.`{table}` "
                    "TO `reader_0123456789abcdef`@`%`" for table in fixture.TABLES]
                selections = [server, b"caching_sha2_password\tANY\n",
                              b"5\t5\t3\t1\t1\t1\n", "\n".join(grants).encode()]
                writes = result() if allowed == "write" else result(1, stderr=b"ERROR 1142 (42000)")
                tls_code = 3159 if allowed == "global-tls" else 1045
                plaintext = result() if allowed == "plaintext" else result(
                    1, stderr=f"ERROR {tls_code} (HY000)".encode())
                mismatch = ssl.SSLCertVerificationError("hostname mismatch")
                mismatch.verify_code = 20 if allowed == "wrong-certificate" else 62
                endpoints = [None, None, None if allowed == "hostname" else mismatch]
                with patch.object(owned, "select", side_effect=selections), \
                        patch.object(owned, "query", side_effect=[writes] * 4 + [plaintext]), \
                        patch.object(fixture, "verify_endpoint", side_effect=endpoints) as endpoint:
                    if allowed in ("neither", "global-tls"):
                        owned.preflight()
                        self.assertEqual([call.args[2] for call in endpoint.call_args_list],
                                         ["localhost", "127.0.0.1", "not-mysql.invalid"])
                    else:
                        with self.assertRaises(fixture.FixtureError):
                            owned.preflight()
                        if allowed in ("write", "plaintext"):
                            endpoint.assert_not_called()
                        else:
                            self.assertEqual(endpoint.call_count, 3)

    # Scenario: MySQL remains in initialization until the controlled deadline.
    # Guarantees: Readiness fails with the last observed state without relying on real sleeps.
    def test_readiness_deadline(self):
        owned = fixture.Fixture()
        self.addCleanup(owned.close)
        with patch.object(owned, "inspect", return_value=metadata(owned.name, owned.owner)), \
                patch.object(owned, "query", return_value=result(75)), \
                patch.object(fixture.time, "monotonic", side_effect=[0, 0, 181]), \
                patch.object(fixture.time, "sleep") as sleep:
            with self.assertRaisesRegex(fixture.FixtureError, "last state initializing"):
                owned.wait_ready()
        sleep.assert_called_once_with(0.5)

    # Scenario: The container exits before it can answer a readiness probe.
    # Guarantees: Failure is immediate and no SQL or raw container logs are requested.
    def test_stopped_server(self):
        owned = fixture.Fixture()
        self.addCleanup(owned.close)
        with patch.object(owned, "inspect", return_value=metadata(
                owned.name, owned.owner, state="exited")), patch.object(owned, "query") as query:
            with self.assertRaisesRegex(fixture.FixtureError, "readiness.stopped"):
                owned.wait_ready()
        query.assert_not_called()

    # Scenario: Docker finds the uniquely named, labeled container after a partial startup.
    # Guarantees: Cleanup removes only its immutable ID, verifies removal, and deletes local files.
    def test_owned_cleanup(self):
        owned = fixture.Fixture()
        owned.create_attempted = True
        identity = "a" * 64
        responses = [result(stdout=identity.encode()),
                     result(stdout=json.dumps(metadata(owned.name, owned.owner)).encode()),
                     result(), result()]
        with patch.object(fixture, "docker", side_effect=responses) as docker:
            owned.close()
        self.assertEqual(docker.call_args_list[2].args, ("rm", "--force", "--volumes", identity))
        self.assertIn(f"name=^/{owned.name}$", docker.call_args_list[0].args)
        self.assertIn(f"id={identity}", docker.call_args_list[3].args)
        self.assertFalse(owned.directory.exists())

    # Scenario: A same-name container belongs to someone else, or the daemon fails during cleanup.
    # Guarantees: Foreign resources are never removed; cleanup failure is visible and files are deleted.
    def test_cleanup_refuses_foreign_or_unreachable(self):
        for unreachable in (False, True):
            with self.subTest(unreachable=unreachable):
                owned = fixture.Fixture()
                owned.create_attempted = True
                responses = [result(stdout=b"a" * 64), result(stdout=json.dumps(
                    metadata(owned.name, "foreign")).encode())]
                with patch.object(fixture, "docker", side_effect=(
                        fixture.FixtureError("docker.ps: unavailable") if unreachable else responses
                )) as docker:
                    with self.assertRaises(fixture.FixtureError):
                        owned.close()
                self.assertFalse(any(call.args[0] == "rm" for call in docker.call_args_list))
                self.assertFalse(owned.directory.exists())

    # Scenario: Creation failed before allocating a container, or it was already removed.
    # Guarantees: An empty exact-name lookup needs no deletion and still removes local files.
    def test_cleanup_absent_container(self):
        owned = fixture.Fixture()
        owned.create_attempted = True
        with patch.object(fixture, "docker", return_value=result()) as docker:
            owned.close()
        self.assertEqual(docker.call_count, 1)
        self.assertFalse(owned.directory.exists())

    # Scenario: Preflight succeeds but Docker refuses owned cleanup.
    # Guarantees: The runner cannot print success or return zero before cleanup succeeds.
    def test_cleanup_failure_prevents_success(self):
        owned = Mock()
        owned.close.side_effect = fixture.FixtureError("cleanup.failed")
        output, error = io.StringIO(), io.StringIO()
        with patch.object(fixture, "Fixture", return_value=owned), \
                contextlib.redirect_stdout(output), contextlib.redirect_stderr(error):
            self.assertEqual(fixture.main(), 1)
        self.assertEqual(output.getvalue(), "")
        self.assertIn("cleanup.failed", error.getvalue())

    # Scenario: Startup or a consumer fails while using the reusable fixture scope.
    # Guarantees: Cleanup runs even if startup never reaches the yield boundary.
    def test_scope_cleans_up_both_failure_phases(self):
        for startup_failure in (False, True):
            with self.subTest(startup_failure=startup_failure):
                owned = Mock()
                if startup_failure:
                    owned.start.side_effect = fixture.FixtureError("startup")
                with patch.object(fixture, "Fixture", return_value=owned):
                    with self.assertRaises(fixture.FixtureError):
                        with fixture.running_fixture():
                            raise fixture.FixtureError("consumer")
                owned.close.assert_called_once_with()

    # Scenario: A local run has no Docker executable.
    # Guarantees: The public runner returns failure, prints no secret output, and removes temporary files.
    def test_main_missing_docker_is_not_a_skip(self):
        owned = fixture.Fixture()
        error = io.StringIO()
        with patch.object(fixture, "Fixture", return_value=owned), \
                patch.object(fixture.subprocess, "run", side_effect=FileNotFoundError("private")), \
                contextlib.redirect_stderr(error):
            self.assertEqual(fixture.main(), 1)
        self.assertIn("docker.unavailable", error.getvalue())
        self.assertNotIn("private", error.getvalue())
        self.assertFalse(owned.directory.exists())


if __name__ == "__main__":
    unittest.main()
