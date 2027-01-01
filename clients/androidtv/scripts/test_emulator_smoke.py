"""Protocol-fixture tests for emulator_smoke.py (#830). No SDK, emulator, device or network service is started.

The attach path talks to a fake smart-socket server on loopback (real TCP) and a recording fake adb binary.
Run: python3 -m unittest -q clients/androidtv/scripts/test_emulator_smoke.py
"""
from __future__ import annotations

import hashlib
import importlib.util
import os
import pathlib
import shutil
import socket
import stat
import tempfile
import threading
import time
import unittest
from unittest import mock

HERE = pathlib.Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("emulator_smoke", HERE / "emulator_smoke.py")
es = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(es)

OK_RUN = (
    "INSTRUMENTATION_STATUS: numtests=2\n"
    "INSTRUMENTATION_STATUS_CODE: 1\n"
    "INSTRUMENTATION_STATUS: numtests=2\n"
    "INSTRUMENTATION_STATUS_CODE: 0\n"
    "INSTRUMENTATION_STATUS: numtests=2\n"
    "INSTRUMENTATION_STATUS_CODE: 0\n"
    "\nOK (2 tests)\n\n"
    "INSTRUMENTATION_CODE: -1\n"
)

SRT_NAMES = tuple(sorted(es.SRT_METHODS))
STALL = "aTenSecondReaderStallRecoversAtAWholeKeyframe"
METRIC = "INSTRUMENTATION_STATUS: srt_stall=4800,3210,1048576\nINSTRUMENTATION_STATUS_CODE: 2\n"
HEAD = "a" * 40


SRT_SUMMARY = f"OK ({es.SRT_EXPECTED_TESTS} tests)"


def srt_run(names=SRT_NAMES, *, cls=None, code="0", total=es.SRT_EXPECTED_TESTS, tail=None):
    """`am instrument -r` output: a start and an end record per test, each ended by its status code."""
    def record(name, status):
        return (f"INSTRUMENTATION_STATUS: class={cls or es.SRT_TEST_CLASS}\nINSTRUMENTATION_STATUS: numtests={total}\n"
                f"INSTRUMENTATION_STATUS: stream=\n.\nINSTRUMENTATION_STATUS: test={name}\n"
                f"INSTRUMENTATION_STATUS_CODE: {status}\n")
    if tail is None:
        tail = f"\n{SRT_SUMMARY}\n\nINSTRUMENTATION_CODE: -1\n"
    return "".join(record(name, "1") + (METRIC if name == STALL else "")
                   + record(name, code if name == names[-1] else "0") for name in names) + tail


def make_transfer(root: pathlib.Path, *, app=b"app-apk", test=b"test-apk") -> pathlib.Path:
    dest = root / "transfer"
    dest.mkdir(parents=True)
    (dest / es.APP_APK).write_bytes(app)
    (dest / es.TEST_APK).write_bytes(test)
    lines = "".join(f"{hashlib.sha256(d).hexdigest()}  {n}\n"
                    for n, d in ((es.APP_APK, app), (es.TEST_APK, test)))
    (dest / es.CHECKSUMS).write_text(lines)
    return dest


class SmartSocketFixture:
    """A loopback adb smart-socket stub. It answers host requests from a table and records every request it sees.
    It never answers host:kill with success: a kill request is recorded and refused, so a test can assert none was sent."""

    def __init__(self, answers: dict[str, bytes]):
        self.answers = answers
        self.requests: list[str] = []
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(8)
        self.port = self.sock.getsockname()[1]
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()

    def _serve(self):
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            with conn:
                try:
                    length = int(conn.recv(4), 16)
                    request = conn.recv(length).decode("ascii")
                except (OSError, ValueError):
                    continue
                self.requests.append(request)
                if request == "host:kill":
                    conn.sendall(b"FAIL" + b"0014" + b"refused by fixture")
                    continue
                payload = self.answers.get(request)
                if payload is None:
                    conn.sendall(b"FAIL0008unknown!")
                else:
                    conn.sendall(b"OKAY" + b"%04x" % len(payload) + payload)

    def close(self):
        self.sock.close()


class SmartSocketTests(unittest.TestCase):
    def test_matching_version_is_accepted(self):
        fixture = SmartSocketFixture({"host:version": b"0029"})
        self.addCleanup(fixture.close)
        self.assertEqual(es.require_server("127.0.0.1", fixture.port, "0029"), "0029")
        self.assertEqual(fixture.requests, ["host:version"])

    def test_mismatched_protocol_is_refused(self):
        fixture = SmartSocketFixture({"host:version": b"0028"})
        self.addCleanup(fixture.close)
        with self.assertRaises(es.Fail) as ctx:
            es.require_server("127.0.0.1", fixture.port, "0029")
        self.assertEqual(ctx.exception.code, "protocol")

    def test_no_server_is_refused_not_started(self):
        probe = socket.socket()
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
        probe.close()
        with self.assertRaises(es.Fail) as ctx:
            es.require_server("127.0.0.1", port, "0029")
        self.assertEqual(ctx.exception.code, "no-server")

    def test_fail_reply_is_refused(self):
        fixture = SmartSocketFixture({})
        self.addCleanup(fixture.close)
        with self.assertRaises(es.Fail) as ctx:
            es.require_server("127.0.0.1", fixture.port, "0029")
        self.assertEqual(ctx.exception.code, "no-server")

    def test_harness_never_sends_host_kill_or_start(self):
        fixture = SmartSocketFixture({"host:version": b"0029"})
        self.addCleanup(fixture.close)
        es.require_server("127.0.0.1", fixture.port, "0029")
        self.assertFalse([r for r in fixture.requests if r in ("host:kill", "host:start-server")])


class RawServer:
    """A loopback endpoint that replies with raw bytes you choose, to exercise framing and EOF handling."""

    def __init__(self, reply: bytes):
        self.reply = reply
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(4)
        self.port = self.sock.getsockname()[1]
        threading.Thread(target=self._serve, daemon=True).start()

    def _serve(self):
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            with conn:
                try:
                    conn.recv(64)
                    for piece in self.reply:
                        conn.sendall(piece)
                        time.sleep(0.01)
                except OSError:
                    pass

    def close(self):
        self.sock.close()


class ProtocolTests(unittest.TestCase):
    def test_local_version_maps_to_the_wire_protocol(self):
        self.assertEqual(es.adb_protocol_from_version_text(
            "Android Debug Bridge version 1.0.41\nVersion 35.0.2-12345\n"), "0029")

    def test_unsupported_client_major_is_refused(self):
        with self.assertRaises(es.Fail) as ctx:
            es.adb_protocol_from_version_text("Android Debug Bridge version 2.0.0\n")
        self.assertEqual(ctx.exception.code, "protocol")

    def test_missing_version_line_is_refused(self):
        with self.assertRaises(es.Fail) as ctx:
            es.adb_protocol_from_version_text("garbage")
        self.assertEqual(ctx.exception.code, "protocol")

    def test_fragmented_reply_is_read_exactly(self):
        server = RawServer([b"OK", b"AY", b"00", b"04", b"00", b"29"])
        self.addCleanup(server.close)
        self.assertEqual(es.require_server("127.0.0.1", server.port, "0029"), "0029")

    def test_premature_eof_is_a_protocol_failure(self):
        server = RawServer([b"OKAY", b"0004", b"00"])
        self.addCleanup(server.close)
        with self.assertRaises(es.Fail) as ctx:
            es.require_server("127.0.0.1", server.port, "0029")
        self.assertEqual(ctx.exception.code, "protocol")

    def test_non_hex_length_is_a_protocol_failure(self):
        server = RawServer([b"OKAY", b"zzzz"])
        self.addCleanup(server.close)
        with self.assertRaises(es.Fail) as ctx:
            es.require_server("127.0.0.1", server.port, "0029")
        self.assertEqual(ctx.exception.code, "protocol")

    def test_oversize_reply_is_refused(self):
        server = RawServer([b"OKAY", b"ffff"])
        self.addCleanup(server.close)
        with self.assertRaises(es.Fail) as ctx:
            es.require_server("127.0.0.1", server.port, "0029")
        self.assertEqual(ctx.exception.code, "protocol")

    def test_non_exact_version_body_is_refused(self):
        server = RawServer([b"OKAY", b"0005", b"00291"])
        self.addCleanup(server.close)
        with self.assertRaises(es.Fail) as ctx:
            es.require_server("127.0.0.1", server.port, "0029")
        self.assertEqual(ctx.exception.code, "protocol")

    def test_fail_reply_is_refused_with_reason(self):
        server = RawServer([b"FAIL", b"0007", b"refused"])
        self.addCleanup(server.close)
        with self.assertRaises(es.Fail) as ctx:
            es.require_server("127.0.0.1", server.port, "0029")
        self.assertEqual(ctx.exception.code, "no-server")


class MismatchMeansNoDeviceCallTests(unittest.TestCase):
    """A protocol mismatch or invalid wire reply must stop before any adb device-client call."""

    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)

    def _adb_with_replies(self):
        fake = FakeAdb(self.tmp, good_device_replies())
        return fake, es.Adb(fake.binary, ("127.0.0.1", 1), "emulator-5554", "0029")

    def test_protocol_mismatch_before_identity_makes_no_client_call(self):
        fixture = SmartSocketFixture({"host:version": b"0028"})
        self.addCleanup(fixture.close)
        fake, adb = self._adb_with_replies()
        adb.endpoint = ("127.0.0.1", fixture.port)
        with self.assertRaises(es.Fail) as ctx:
            es.check_identity(adb, "conspect-tv-test")
        self.assertEqual(ctx.exception.code, "protocol")
        self.assertEqual(device_calls(fake), [])

    def test_invalid_wire_before_device_check_makes_no_client_call(self):
        server = RawServer([b"OKAY", b"0004", b"00"])
        self.addCleanup(server.close)
        fake, adb = self._adb_with_replies()
        adb.endpoint = ("127.0.0.1", server.port)
        with self.assertRaises(es.Fail) as ctx:
            es.check_device(adb)
        self.assertEqual(ctx.exception.code, "protocol")
        self.assertEqual(device_calls(fake), [])

    def test_server_swapped_mid_run_is_caught_before_the_next_call(self):
        good = SmartSocketFixture({"host:version": b"0029"})
        self.addCleanup(good.close)
        bad = SmartSocketFixture({"host:version": b"0028"})
        self.addCleanup(bad.close)
        fake, adb = self._adb_with_replies()
        adb.endpoint = ("127.0.0.1", good.port)
        es.check_identity(adb, "conspect-tv-test")
        self.assertEqual(len(device_calls(fake)), 2)
        adb.endpoint = ("127.0.0.1", bad.port)
        before = len(device_calls(fake))
        with self.assertRaises(es.Fail) as ctx:
            es.check_device(adb)
        self.assertEqual(ctx.exception.code, "protocol")
        self.assertEqual(len(device_calls(fake)), before)


class EndpointTests(unittest.TestCase):
    def test_default_endpoint_is_loopback_5037(self):
        with mock.patch.dict(os.environ, {}, clear=True):
            self.assertEqual(es.server_endpoint(), ("127.0.0.1", 5037))

    def test_numeric_loopback_socket_is_accepted(self):
        with mock.patch.dict(os.environ, {"ADB_SERVER_SOCKET": "tcp:127.0.0.1:37123"}):
            self.assertEqual(es.server_endpoint(), ("127.0.0.1", 37123))

    def test_port_out_of_range_is_refused(self):
        for raw in ("tcp:127.0.0.1:0", "tcp:127.0.0.1:65536"):
            with self.subTest(raw=raw), mock.patch.dict(os.environ, {"ADB_SERVER_SOCKET": raw}):
                with self.assertRaises(es.Fail) as ctx:
                    es.server_endpoint()
                self.assertEqual(ctx.exception.code, "endpoint")

    def test_remote_or_odd_socket_is_refused(self):
        for raw in ("tcp:203.0.113.9:5037", "tcp:localhost:notaport", "localfilesystem:/tmp/x"):
            with self.subTest(raw=raw), mock.patch.dict(os.environ, {"ADB_SERVER_SOCKET": raw}):
                with self.assertRaises(es.Fail) as ctx:
                    es.server_endpoint()
                self.assertEqual(ctx.exception.code, "endpoint")


class BuildTests(unittest.TestCase):
    def test_successful_gradle_exit_still_requires_each_apk(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            apks = {name: root / name for name in es.APKS}
            with mock.patch.object(es, "APKS", apks), mock.patch.object(es.subprocess, "run") as run:
                run.return_value.returncode = 0
                for missing in apks:
                    for name, path in apks.items():
                        if name == missing:
                            path.unlink(missing_ok=True)
                        else:
                            path.touch()
                    with self.assertRaisesRegex(es.Fail, "missing after build"):
                        es.build()
                run.assert_called_with([es.sys.executable, "-B", str(es.ROOT / "scripts" / "gradle_retry.py"),
                                        str(es.ROOT / "gradlew"), "--no-daemon", "assembleDebug", "assembleDebugAndroidTest"],
                                       cwd=es.ROOT, check=False)


class TransferTests(unittest.TestCase):
    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)

    def test_good_transfer_verifies(self):
        es.verify_dir(make_transfer(self.tmp))

    def test_ci_log_metadata_must_not_be_part_of_the_checksum_file(self):
        dest = make_transfer(self.tmp)
        sums = dest / es.CHECKSUMS
        original = sums.read_text()
        for prefix in ("2026-12-31T11:24:06.0000000Z ", "Built revision: " + "a" * 40 + "\n", "```text\n"):
            with self.subTest(prefix=prefix):
                sums.write_text(prefix + original)
                with self.assertRaises(es.Fail) as ctx:
                    es.verify_dir(dest)
                self.assertEqual(ctx.exception.code, "checksum")
        sums.write_text(original)
        es.verify_dir(dest)

    def test_missing_entry_is_refused(self):
        dest = make_transfer(self.tmp)
        (dest / es.TEST_APK).unlink()
        with self.assertRaises(es.Fail) as ctx:
            es.verify_dir(dest)
        self.assertEqual(ctx.exception.code, "transfer-set")

    def test_extra_entry_is_refused(self):
        dest = make_transfer(self.tmp)
        (dest / "extra.txt").write_text("x")
        with self.assertRaises(es.Fail) as ctx:
            es.verify_dir(dest)
        self.assertEqual(ctx.exception.code, "transfer-set")

    def test_checksum_mismatch_is_refused(self):
        dest = make_transfer(self.tmp)
        (dest / es.APP_APK).write_bytes(b"tampered")
        with self.assertRaises(es.Fail) as ctx:
            es.verify_dir(dest)
        self.assertEqual(ctx.exception.code, "checksum")

    def test_symlink_apk_is_refused(self):
        dest = make_transfer(self.tmp)
        real = self.tmp / "real.apk"
        real.write_bytes(b"app-apk")
        (dest / es.APP_APK).unlink()
        os.symlink(real, dest / es.APP_APK)
        with self.assertRaises(es.Fail) as ctx:
            es.verify_dir(dest)
        self.assertEqual(ctx.exception.code, "non-regular")

    def test_fifo_in_transfer_is_refused_without_blocking(self):
        dest = make_transfer(self.tmp)
        (dest / es.APP_APK).unlink()
        os.mkfifo(dest / es.APP_APK)
        with self.assertRaises(es.Fail) as ctx:
            es.verify_dir(dest)
        self.assertEqual(ctx.exception.code, "non-regular")

    def test_symlink_checksum_file_is_refused(self):
        dest = make_transfer(self.tmp)
        real = self.tmp / "sums.real"
        real.write_text((dest / es.CHECKSUMS).read_text())
        (dest / es.CHECKSUMS).unlink()
        os.symlink(real, dest / es.CHECKSUMS)
        with self.assertRaises(es.Fail) as ctx:
            es.verify_dir(dest)
        self.assertEqual(ctx.exception.code, "non-regular")

    def test_oversize_regular_file_is_refused(self):
        big = self.tmp / "big"
        big.write_bytes(b"0" * 64)
        with self.assertRaises(es.Fail) as ctx:
            es.read_regular(big, 16)
        self.assertEqual(ctx.exception.code, "size")

    def test_pack_writes_exactly_the_two_apks_and_sums(self):
        src = self.tmp / "src"
        for name, data in ((es.APP_APK, b"app"), (es.TEST_APK, b"test")):
            path = src / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        with mock.patch.dict(es.APKS, {
            es.APP_APK: src / es.APP_APK,
            es.TEST_APK: src / es.TEST_APK,
        }):
            es.pack(self.tmp / "out")
        self.assertEqual(sorted(p.name for p in (self.tmp / "out").iterdir()),
                         sorted([es.APP_APK, es.TEST_APK, es.CHECKSUMS]))
        es.verify_dir(self.tmp / "out")

    def test_stage_private_copies_and_verifies(self):
        transfer = make_transfer(self.tmp)
        dest = self.tmp / "private"
        es.stage_private(transfer, dest)
        self.assertEqual(sorted(p.name for p in dest.iterdir()),
                         sorted([es.APP_APK, es.TEST_APK, es.CHECKSUMS]))
        self.assertNotEqual(os.stat(dest / es.APP_APK).st_ino, os.stat(transfer / es.APP_APK).st_ino)
        self.assertEqual(stat.S_IMODE(os.stat(dest / es.APP_APK).st_mode), 0o600)


class FakeAdb:
    """A recording stand-in for the adb binary. Each call appends its argv and ADB_SERVER_SOCKET to a log, and the
    first reply whose key is a substring of the joined argv gives the exit code and stdout."""

    def __init__(self, root: pathlib.Path, replies: dict[str, tuple[int, str]]):
        import json
        self.log = root / "adb.log"
        self.log.write_text("")
        self.replies_file = root / "adb-replies.json"
        self.replies_file.write_text(json.dumps({k: [c, o] for k, (c, o) in replies.items()}))
        self.binary = root / "adb"
        self.binary.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            f"LOG = {str(self.log)!r}\n"
            f"REPLIES = {str(self.replies_file)!r}\n"
            "argv = sys.argv[1:]\n"
            "with open(LOG, 'a') as handle:\n"
            "    handle.write(json.dumps({'argv': argv, 'server': os.environ.get('ADB_SERVER_SOCKET')}) + '\\n')\n"
            "replies = json.load(open(REPLIES))\n"
            "key = ' '.join(argv)\n"
            "for pattern, (code, out) in replies.items():\n"
            "    if (argv == ['version']) if pattern == 'version' else (pattern in key):\n"
            "        sys.stdout.write(out)\n"
            "        sys.exit(code)\n"
            "sys.exit(0)\n"
        )
        self.binary.chmod(0o755)

    def calls(self):
        import json
        return [json.loads(line) for line in self.log.read_text().splitlines() if line.strip()]


def device_calls(fake):
    """Every adb call except the local `version` check, which starts no server and sends no host request."""
    return [c for c in fake.calls() if c["argv"] != ["version"]]


def good_device_replies(serial="emulator-5554", avd="conspect-tv-test"):
    return {
        "version": (0, "Android Debug Bridge version 1.0.41\nVersion 35.0.2-12345\n"),
        "emu avd name": (0, f"{avd}\nOK\n"),
        "get-state": (0, "device\n"),
        "sys.boot_completed": (0, "1\n"),
        "ro.build.version.sdk": (0, "36\n"),
        "ro.product.cpu.abi": (0, "arm64-v8a\n"),
        "has-feature android.software.leanback": (0, "true\n"),
        "install -r": (0, "Success\n"),
        "resolve-activity": (0, f"priority=0\n{es.ACTIVITY}\n"),
        "am start -W": (0, "Status: ok\n"),
        "dumpsys activity activities": (0, f"  mResumedActivity: ActivityRecord{{1 u0 {es.ACTIVITY} t1}}\n"),
        "dumpsys package": (0, "Packages:\n  Package [x]\n    primaryCpuAbi=arm64-v8a\n    secondaryCpuAbi=null\n"),
        f"class {es.SRT_TEST_CLASS} ": (0, srt_run()),
        "am instrument": (0, OK_RUN),
    }


class IdentityAndDeviceTests(unittest.TestCase):
    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.server = SmartSocketFixture({"host:version": b"0029"})
        self.addCleanup(self.server.close)

    def _adb(self, replies, serial="emulator-5554"):
        fake = FakeAdb(self.tmp, replies)
        return fake, es.Adb(fake.binary, ("127.0.0.1", self.server.port), serial, "0029")

    def test_good_identity_and_device_pass(self):
        _fake, adb = self._adb(good_device_replies())
        es.check_identity(adb, "conspect-tv-test")
        es.check_device(adb)

    def test_wrong_avd_name_is_refused(self):
        _fake, adb = self._adb(good_device_replies(avd="someone-else"))
        with self.assertRaises(es.Fail) as ctx:
            es.check_identity(adb, "conspect-tv-test")
        self.assertEqual(ctx.exception.code, "identity")

    def test_wrong_api_is_refused(self):
        replies = good_device_replies()
        replies["ro.build.version.sdk"] = (0, "34\n")
        _fake, adb = self._adb(replies)
        with self.assertRaises(es.Fail) as ctx:
            es.check_device(adb)
        self.assertEqual(ctx.exception.code, "identity")

    def test_missing_leanback_feature_is_refused(self):
        replies = good_device_replies()
        replies["has-feature android.software.leanback"] = (1, "false\n")
        _fake, adb = self._adb(replies)
        with self.assertRaises(es.Fail) as ctx:
            es.check_device(adb)
        self.assertEqual(ctx.exception.code, "feature")
        self.assertIn("does not report android.software.leanback", str(ctx.exception))

    def test_failed_leanback_query_is_distinct_from_missing_feature(self):
        replies = good_device_replies()
        replies["has-feature android.software.leanback"] = (1, "")
        _fake, adb = self._adb(replies)
        with self.assertRaises(es.Fail) as ctx:
            es.check_device(adb)
        self.assertEqual(ctx.exception.code, "feature")
        self.assertIn("cannot query Leanback feature", str(ctx.exception))

    def test_boot_not_completed_is_refused(self):
        replies = good_device_replies()
        replies["sys.boot_completed"] = (0, "0\n")
        _fake, adb = self._adb(replies)
        with self.assertRaises(es.Fail) as ctx:
            es.check_device(adb)
        self.assertEqual(ctx.exception.code, "boot")

    def test_every_device_call_names_the_serial(self):
        fake, adb = self._adb(good_device_replies(serial="emulator-5560"), serial="emulator-5560")
        es.check_identity(adb, "conspect-tv-test")
        es.check_device(adb)
        for call in fake.calls():
            self.assertEqual(call["argv"][:2], ["-s", "emulator-5560"])

    def test_adb_env_pins_the_verified_endpoint_and_drops_inherited_routing(self):
        fake, adb = self._adb(good_device_replies())
        with mock.patch.dict(os.environ, {"ADBHOST": "203.0.113.9", "ANDROID_SERIAL": "other",
                                          "ADB_SERVER_SOCKET": "tcp:198.51.100.1:5037"}):
            es.check_identity(adb, "conspect-tv-test")
        for call in fake.calls():
            self.assertEqual(call["server"], f"tcp:127.0.0.1:{self.server.port}")

    def test_windows_adb_environment_keeps_system_and_profile_paths_only(self):
        _, adb = self._adb(good_device_replies())
        with mock.patch.object(es.sys, "platform", "win32"), mock.patch.dict(os.environ, {
            "SYSTEMROOT": r"C:\Windows", "USERPROFILE": r"C:\Users\tester",
            "ADBHOST": "203.0.113.9", "ANDROID_SERIAL": "other",
        }, clear=True):
            self.assertEqual(adb.env(), {
                "SYSTEMROOT": r"C:\Windows", "USERPROFILE": r"C:\Users\tester",
                "ADB_SERVER_SOCKET": f"tcp:127.0.0.1:{self.server.port}",
            })

    def test_harness_never_passes_kill_or_start_to_adb(self):
        fake, adb = self._adb(good_device_replies())
        es.check_identity(adb, "conspect-tv-test")
        es.check_device(adb)
        es.launch(adb)
        for call in fake.calls():
            joined = " ".join(call["argv"])
            self.assertNotIn("kill-server", joined)
            self.assertNotIn("start-server", joined)
            self.assertNotIn("emu kill", joined)
            self.assertNotIn("nodaemon", joined)


class ProbeTests(unittest.TestCase):
    """Read-only local preflight uses fixtures only and never installs or launches the app."""

    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.server = SmartSocketFixture({"host:version": b"0029"})
        self.addCleanup(self.server.close)

    def test_probe_checks_expected_tv_and_app_on_explicit_serial(self):
        fake = FakeAdb(self.tmp, good_device_replies())
        with mock.patch.dict(os.environ, {"ADB_SERVER_SOCKET": f"tcp:127.0.0.1:{self.server.port}"}):
            es.probe("emulator-5554", "conspect-tv-test", fake.binary)
        calls = device_calls(fake)
        self.assertTrue(calls)
        self.assertTrue(all(c["argv"][:2] == ["-s", "emulator-5554"] for c in calls))
        joined = [" ".join(c["argv"]) for c in calls]
        self.assertTrue(any("resolve-activity" in call and es.APP_ID in call for call in joined))
        self.assertFalse(any(any(word in call for word in ("install", "am start", "am instrument", "emu kill",
                                                             "kill-server", "start-server")) for call in joined))

    def test_probe_refuses_wrong_application_launcher(self):
        replies = good_device_replies()
        replies["resolve-activity"] = (0, "studio.conspect.cast.tv/.Other\n")
        fake = FakeAdb(self.tmp, replies)
        with mock.patch.dict(os.environ, {"ADB_SERVER_SOCKET": f"tcp:127.0.0.1:{self.server.port}"}):
            with self.assertRaises(es.Fail) as ctx:
                es.probe("emulator-5554", "conspect-tv-test", fake.binary)
        self.assertEqual(ctx.exception.code, "app-identity")
        joined = [" ".join(c["argv"]) for c in device_calls(fake)]
        self.assertFalse(any("install" in call or "am start" in call or "am instrument" in call for call in joined))

    def test_probe_refuses_nonzero_launcher_status_with_expected_stdout(self):
        replies = good_device_replies()
        replies["resolve-activity"] = (1, f"priority=0\n{es.ACTIVITY}\n")
        fake = FakeAdb(self.tmp, replies)
        with mock.patch.dict(os.environ, {"ADB_SERVER_SOCKET": f"tcp:127.0.0.1:{self.server.port}"}):
            with self.assertRaises(es.Fail) as ctx:
                es.probe("emulator-5554", "conspect-tv-test", fake.binary)
        self.assertEqual(ctx.exception.code, "app-identity")

    def test_probe_rejects_non_emulator_serial_before_adb(self):
        fake = FakeAdb(self.tmp, good_device_replies())
        with self.assertRaises(es.Fail) as ctx:
            es.probe("192.0.2.1:5555", "conspect-tv-test", fake.binary)
        self.assertEqual(ctx.exception.code, "serial")
        self.assertEqual(fake.calls(), [])


class LaunchAndInstrumentTests(unittest.TestCase):
    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.server = SmartSocketFixture({"host:version": b"0029"})
        self.addCleanup(self.server.close)

    def _adb(self, replies):
        fake = FakeAdb(self.tmp, replies)
        return fake, es.Adb(fake.binary, ("127.0.0.1", self.server.port), "emulator-5554", "0029")

    def test_launch_resolves_then_starts_the_component_explicitly(self):
        fake, adb = self._adb(good_device_replies())
        es.launch(adb)
        starts = [c["argv"] for c in fake.calls() if "start" in c["argv"]]
        self.assertTrue(starts)
        self.assertIn("-n", starts[0])
        self.assertIn(es.ACTIVITY, starts[0])
        self.assertNotIn("-a", starts[0])

    def test_wrong_resolved_launcher_is_refused(self):
        replies = good_device_replies()
        replies["resolve-activity"] = (0, "studio.conspect.cast.tv/.Other\n")
        _fake, adb = self._adb(replies)
        with self.assertRaises(es.Fail) as ctx:
            es.launch(adb)
        self.assertEqual(ctx.exception.code, "launch-resolve")

    def test_failed_start_is_refused(self):
        replies = good_device_replies()
        replies["am start -W"] = (0, "Error: Activity class does not exist.\n")
        _fake, adb = self._adb(replies)
        with self.assertRaises(es.Fail) as ctx:
            es.launch(adb)
        self.assertEqual(ctx.exception.code, "launch-start")

    def test_not_foreground_is_refused(self):
        replies = good_device_replies()
        replies["dumpsys activity activities"] = (0, "  mResumedActivity: ActivityRecord{1 u0 com.other/.Main t1}\n")
        _fake, adb = self._adb(replies)
        with self.assertRaises(es.Fail) as ctx:
            es.launch(adb)
        self.assertEqual(ctx.exception.code, "launch-foreground")

    def test_good_instrument_run_passes_with_exact_count(self):
        self.assertEqual(es.parse_instrument(OK_RUN, 0), 2)

    def test_transport_failure_is_refused_even_with_ok_text(self):
        with self.assertRaises(es.Fail) as ctx:
            es.parse_instrument(OK_RUN, 1)
        self.assertEqual(ctx.exception.code, "instrument-transport")

    def test_missing_final_code_is_refused(self):
        with self.assertRaises(es.Fail) as ctx:
            es.parse_instrument(OK_RUN.replace("INSTRUMENTATION_CODE: -1\n", ""), 0)
        self.assertEqual(ctx.exception.code, "instrument-no-final")

    def test_failure_record_is_refused(self):
        bad = OK_RUN.replace("OK (2 tests)", "FAILURES!!!\nTests run: 2,  Failures: 1")
        with self.assertRaises(es.Fail) as ctx:
            es.parse_instrument(bad, 0)
        self.assertEqual(ctx.exception.code, "instrument-failure")

    def test_zero_tests_is_refused(self):
        with self.assertRaises(es.Fail) as ctx:
            es.parse_instrument("OK (0 tests)\n\nINSTRUMENTATION_CODE: -1\n", 0)
        self.assertEqual(ctx.exception.code, "instrument-count")

    def test_wrong_count_is_refused(self):
        with self.assertRaises(es.Fail) as ctx:
            es.parse_instrument(OK_RUN.replace("OK (2 tests)", "OK (1 test)"), 0)
        self.assertEqual(ctx.exception.code, "instrument-count")


class SrtResultTests(unittest.TestCase):
    def test_stall_evidence_is_mandatory_and_scoped(self):
        for bad in ("", METRIC * 2, METRIC.replace("4800", "1593"), METRIC.replace("3210", "3211"),
                    METRIC.replace("1048576", "16777217"), METRIC.replace("1048576", "-1"), METRIC.splitlines(True)[0]):
            with self.subTest(bad=bad), self.assertRaises(es.Fail):
                es.parse_srt(srt_run().replace(METRIC, bad), 0)
        with self.assertRaises(es.Fail):
            es.parse_srt(METRIC + srt_run().replace(METRIC, ""), 0)

    def test_all_required_passes_of_the_class_are_accepted(self):
        self.assertEqual(es.parse_srt(srt_run(), 0), sorted(SRT_NAMES))
        self.assertEqual(es.parse_srt(srt_run().replace("\n", "\r\n"), 0), sorted(SRT_NAMES))

    def test_anything_but_all_required_passes_is_refused(self):
        cases = {
            "previous failed invocation": "INSTRUMENTATION_CODE: 0\n" + srt_run(),
            "previous successful invocation": "INSTRUMENTATION_CODE: -1\n" + srt_run(),
            "crash before success": "INSTRUMENTATION_RESULT: shortMsg=Process crashed.\n" + srt_run(),
            "overwritten method": "INSTRUMENTATION_STATUS: test=wrong\n" + srt_run(),
            "overwritten class": "INSTRUMENTATION_STATUS: class=other\n" + srt_run(),
            "overwritten count": "INSTRUMENTATION_STATUS: numtests=6\n" + srt_run(),
            "malformed status": "INSTRUMENTATION_STATUS_CODE: bad\n" + srt_run(),
            "substitute stall method": srt_run(tuple(
                "substitute" if name == "aTenSecondReaderStallRecoversAtAWholeKeyframe" else name for name in SRT_NAMES
            )),
            "wrong advertised count": srt_run(total=es.SRT_EXPECTED_TESTS + 1),
            "missing start": srt_run().split("INSTRUMENTATION_STATUS_CODE: 1\n", 1)[1],
            "mismatched start": srt_run().replace(f"test={SRT_NAMES[0]}", "test=other", 1),
            "extra start": srt_run().split("INSTRUMENTATION_STATUS_CODE: 0\n", 1)[0] + srt_run(),
            "skipped by assumption": srt_run(code="-4"),
            "ignored": srt_run(code="-3"),
            "error": srt_run(code="-1"),
            "all passes and one skipped": srt_run(SRT_NAMES + ("more",), code="-4"),
            "one test twice": srt_run(SRT_NAMES[:-1] + SRT_NAMES[:1]),
            "another class": srt_run(cls=es.TEST_CLASS),
            "extra pass": srt_run(SRT_NAMES + ("more",)),
            "two summaries": srt_run(tail=f"\n{SRT_SUMMARY}\n{SRT_SUMMARY}\n\nINSTRUMENTATION_CODE: -1\n"),
            "no end code": srt_run(tail=f"\n{SRT_SUMMARY}\n"),
            "runner failed": srt_run(tail=f"\n{SRT_SUMMARY}\n\nINSTRUMENTATION_CODE: 0\n"),
            "the smoke class": OK_RUN,
        }
        for name, out in cases.items():
            with self.subTest(name), self.assertRaises(es.Fail):
                es.parse_srt(out, 0)
        with self.assertRaises(es.Fail):
            es.parse_srt(srt_run(), 1)

    def test_the_kotlin_class_has_exactly_the_expected_tests(self):
        """A test added or removed there must change the expected count here, before an emulator run finds out."""
        path = HERE.parent / "app/src/androidTest/kotlin" / (es.SRT_TEST_CLASS.replace(".", "/") + ".kt")
        source = path.read_text()
        import re
        self.assertEqual(set(re.findall(r"@Test\s+fun\s+(\w+)\(", source)), es.SRT_METHODS)
        self.assertEqual(source.count("@Test "), es.SRT_EXPECTED_TESTS)
        self.assertEqual(es.SRT_EXPECTED_TESTS, 6)
        self.assertNotIn("@Ignore", source)
        self.assertNotIn("assume", source)


class SmokeFlowTests(unittest.TestCase):
    """The whole attach flow against a fake smart-socket server and a recording fake adb."""

    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.transfer = make_transfer(self.tmp)

    def _run(self, replies, serial="emulator-5554", avd="conspect-tv-test", server_version=b"0029", srt=None):
        server = SmartSocketFixture({"host:version": server_version})
        self.addCleanup(server.close)
        fake = FakeAdb(self.tmp, replies)
        self.fake = fake
        with mock.patch.dict(os.environ, {"ADB_SERVER_SOCKET": f"tcp:127.0.0.1:{server.port}"}):
            es.smoke(self.transfer, serial, avd, fake.binary, srt)
        return server, fake

    def instrumented(self):
        """The value of every `-e class` argument sent to the device, in order."""
        return [c["argv"][c["argv"].index("class") + 1] for c in self.fake.calls() if "instrument" in c["argv"]]

    def test_good_path_attaches_installs_launches_and_instruments(self):
        server, fake = self._run(good_device_replies())
        self.assertTrue(server.requests)
        self.assertTrue(all(r == "host:version" for r in server.requests))
        self.assertGreaterEqual(len(server.requests), len(device_calls(fake)))
        joined = [" ".join(c["argv"]) for c in fake.calls()]
        self.assertTrue(any("install -r" in j for j in joined))
        self.assertTrue(any("am instrument" in j for j in joined))

    def test_plain_smoke_runs_only_its_own_class(self):
        self._run(good_device_replies())
        self.assertEqual(self.instrumented(), [es.TEST_CLASS])

    def srt(self):
        return es.SrtQualification(self.tmp / "srt-messages.log", HEAD)

    def test_srt_class_runs_by_itself_after_the_smoke_class_and_keeps_its_output(self):
        srt = self.srt()
        self._run(good_device_replies(), srt=srt)
        self.assertEqual(self.instrumented(), [es.TEST_CLASS, es.SRT_TEST_CLASS])
        self.assertFalse(any("package" in c["argv"] and "-e" in c["argv"] for c in self.fake.calls()))
        text = srt.log.read_text()
        self.assertTrue(text.endswith(srt_run()))
        app = hashlib.sha256(b"app-apk").hexdigest()
        test = hashlib.sha256(b"test-apk").hexdigest()
        self.assertEqual(es.srt_record(text, HEAD), {
            "result": "passed", "test_class": es.SRT_TEST_CLASS, "tests": sorted(SRT_NAMES), "app_abi": "arm64-v8a",
            "head_sha": HEAD, "app_apk_sha256": app, "test_apk_sha256": test})

    def test_srt_failure_fails_the_smoke_and_still_keeps_its_output(self):
        for reply, code in (((0, srt_run(code="-2", tail="\nFAILURES!!!\nTests run: 5,  Failures: 1\n\nINSTRUMENTATION_CODE: -1\n")), "instrument-failure"),
                            ((1, srt_run()), "instrument-transport"),
                            ((0, srt_run(SRT_NAMES[:4], tail="\nOK (4 tests)\n\nINSTRUMENTATION_CODE: -1\n")), "instrument-count"),
                            ((0, ""), "instrument-no-final")):
            with self.subTest(code=code):
                replies = good_device_replies() | {f"class {es.SRT_TEST_CLASS} ": reply}
                srt = self.srt()
                with self.assertRaises(es.Fail) as ctx:
                    self._run(replies, srt=srt)
                self.assertEqual(ctx.exception.code, code)
                self.assertTrue(srt.log.read_text().endswith(reply[1]))
                with self.assertRaises(es.Fail):
                    es.srt_record(srt.log.read_text(), HEAD)

    def test_srt_does_not_run_when_the_smoke_class_fails(self):
        replies = good_device_replies() | {"am instrument": (0, OK_RUN.replace("OK (2 tests)", "OK (1 test)"))}
        srt = self.srt()
        with self.assertRaises(es.Fail):
            self._run(replies, srt=srt)
        self.assertEqual(self.instrumented(), [es.TEST_CLASS])
        self.assertFalse(srt.log.exists())

    def test_srt_timeout_keeps_what_was_printed(self):
        srt = self.srt()
        real = es.subprocess.run

        def run(cmd, **kw):
            if es.SRT_TEST_CLASS in cmd:
                raise es.subprocess.TimeoutExpired(cmd, kw["timeout"], output=b"INSTRUMENTATION_STATUS: test=gap\n")
            return real(cmd, **kw)

        with mock.patch.object(es.subprocess, "run", run), self.assertRaises(es.Fail) as ctx:
            self._run(good_device_replies(), srt=srt)
        self.assertEqual(ctx.exception.code, "timeout")
        self.assertIn("exit: timeout", srt.log.read_text())
        self.assertIn("test=gap", srt.log.read_text())

    def test_srt_needs_the_app_installed_for_the_device_abi(self):
        for dump in ("", "    primaryCpuAbi=null\n", "    primaryCpuAbi=armeabi-v7a\n",
                     "    primaryCpuAbi=arm64-v8a\n    primaryCpuAbi=x86_64\n"):
            with self.subTest(dump=dump), self.assertRaises(es.Fail) as ctx:
                self._run(good_device_replies() | {"dumpsys package": (0, dump)}, srt=self.srt())
            self.assertEqual(ctx.exception.code, "app-abi")
            self.assertEqual(self.instrumented(), [es.TEST_CLASS])

    def test_command_line_needs_log_and_exact_head_together(self):
        base = ["smoke", "dir", "--serial", "emulator-5554", "--avd", "x"]
        with mock.patch.object(es, "smoke") as run:
            for extra in (["--srt-log", "a.log"], ["--head", HEAD], ["--srt-log", "a.log", "--head", "main"]):
                with self.subTest(extra=extra), mock.patch("sys.stderr"), self.assertRaises(SystemExit):
                    es.main(base + extra)
            run.assert_not_called()
            self.assertEqual(es.main(base), 0)
            self.assertIsNone(run.call_args.args[-1])
            self.assertEqual(es.main(base + ["--srt-log", "a.log", "--head", HEAD]), 0)
            self.assertEqual(run.call_args.args[-1], es.SrtQualification(pathlib.Path("a.log"), HEAD))

    def test_kept_log_of_another_commit_or_class_proves_nothing(self):
        srt = self.srt()
        self._run(good_device_replies(), srt=srt)
        text = srt.log.read_text()
        for bad, head in ((text, "b" * 40), (text.replace(es.SRT_TEST_CLASS, es.TEST_CLASS, 1), HEAD),
                          (text.replace("exit: 0", "exit: 1"), HEAD), (text.partition("\n")[2], HEAD)):
            with self.assertRaises(es.Fail):
                es.srt_record(bad, head)

    def test_missing_server_stops_before_any_device_call(self):
        probe = socket.socket()
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
        probe.close()
        fake = FakeAdb(self.tmp, good_device_replies())
        with mock.patch.dict(os.environ, {"ADB_SERVER_SOCKET": f"tcp:127.0.0.1:{port}"}):
            with self.assertRaises(es.Fail) as ctx:
                es.smoke(self.transfer, "emulator-5554", "conspect-tv-test", fake.binary)
        self.assertEqual(ctx.exception.code, "no-server")
        self.assertEqual(device_calls(fake), [])

    def test_bad_serial_shape_is_refused(self):
        with self.assertRaises(es.Fail) as ctx:
            self._run(good_device_replies(), serial="R58M1234ABC")
        self.assertEqual(ctx.exception.code, "serial")

    def test_odd_console_port_is_refused(self):
        with self.assertRaises(es.Fail) as ctx:
            self._run(good_device_replies(), serial="emulator-5555")
        self.assertEqual(ctx.exception.code, "serial")

    def test_wrong_avd_stops_before_install(self):
        fake_replies = good_device_replies(avd="other-avd")
        with self.assertRaises(es.Fail) as ctx:
            self._run(fake_replies, avd="conspect-tv-test")
        self.assertEqual(ctx.exception.code, "identity")

    def test_tampered_transfer_stops_before_device_use(self):
        (self.transfer / es.APP_APK).write_bytes(b"tampered")
        with self.assertRaises(es.Fail) as ctx:
            self._run(good_device_replies())
        self.assertEqual(ctx.exception.code, "checksum")

    def test_failed_install_is_reported(self):
        replies = good_device_replies()
        replies["install -r"] = (1, "Failure [INSTALL_FAILED]\n")
        with self.assertRaises(es.Fail) as ctx:
            self._run(replies)
        self.assertEqual(ctx.exception.code, "install")


if __name__ == "__main__":
    unittest.main()
