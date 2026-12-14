"""Focused tests for emulator_smoke.py (#830). Fake tools only: no SDK, emulator, device or network.

Run: python3 -m unittest -q clients/androidtv/scripts/test_emulator_smoke.py
"""
from __future__ import annotations

import hashlib
import importlib.util
import os
import pathlib
import socket
import stat
import tempfile
import textwrap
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


def write_apks(root: pathlib.Path, *, app=b"app-apk", test=b"test-apk"):
    """Build the two APK fixtures under root (mirroring the real output paths) and return a transfer dir."""
    for name, data in ((es.APP_APK, app), (es.TEST_APK, test)):
        src = root / ("app/build/outputs/apk/debug/app-debug.apk" if name == es.APP_APK
                      else "app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk")
        src.parent.mkdir(parents=True, exist_ok=True)
        src.write_bytes(data)
    return root


def make_transfer(root: pathlib.Path, *, app=b"app-apk", test=b"test-apk") -> pathlib.Path:
    dest = root / "transfer"
    dest.mkdir(parents=True)
    (dest / es.APP_APK).write_bytes(app)
    (dest / es.TEST_APK).write_bytes(test)
    lines = "".join(f"{hashlib.sha256(d).hexdigest()}  {n}\n"
                    for n, d in ((es.APP_APK, app), (es.TEST_APK, test)))
    (dest / es.CHECKSUMS).write_text(lines)
    return dest


class FakeAdb:
    """A scripted adb: maps the argument tail to (returncode, stdout). Records every call with its env."""

    def __init__(self, replies: dict[str, tuple[int, str]] | None = None):
        self.replies = replies or {}
        self.calls: list[tuple[list[str], dict[str, str]]] = []

    def __call__(self, cmd, *, env, timeout, input_text=None, cwd=None):
        args = [str(a) for a in cmd[1:]]
        self.calls.append((args, env))
        key = " ".join(args)
        for pattern, (rc, out) in self.replies.items():
            if pattern in key:
                return mock.Mock(returncode=rc, stdout=out, stderr="")
        return mock.Mock(returncode=0, stdout="", stderr="")


def good_replies(serial_avd: str, activity: str = es.ACTIVITY, abi: str = "arm64-v8a") -> dict:
    return {
        "emu avd name": (0, f"{serial_avd}\nOK\n"),
        "ro.product.cpu.abi": (0, abi + "\n"),
        "ro.build.version.sdk": (0, es.API_LEVEL + "\n"),
        "get-state": (0, "device\n"),
        "sys.boot_completed": (0, "1\n"),
        "install -r": (0, "Success\n"),
        "resolve-activity": (0, f"priority=0 preferredOrder=0 match=0x108000\n{activity}\n"),
        "am start -W": (0, f"Starting: Intent {{}}\nStatus: ok\nActivity: {activity}\n"),
        "dumpsys activity activities": (0, f"  mResumedActivity: ActivityRecord{{1 u0 {activity} t1}}\n"),
        "am instrument": (0, OK_RUN),
    }


class PackVerifyTests(unittest.TestCase):
    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(lambda: __import__("shutil").rmtree(self.tmp, ignore_errors=True))

    def test_pack_then_verify_good_set(self):
        root = write_apks(self.tmp / "src")
        with mock.patch.object(es, "APKS", {
            es.APP_APK: root / "app/build/outputs/apk/debug/app-debug.apk",
            es.TEST_APK: root / "app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk",
        }):
            dest = self.tmp / "out"
            es.pack(dest)
            self.assertEqual(sorted(p.name for p in dest.iterdir()), sorted([es.APP_APK, es.TEST_APK, es.CHECKSUMS]))
            es.verify_dir(dest)

    def test_verify_rejects_missing_entry(self):
        dest = make_transfer(self.tmp)
        (dest / es.TEST_APK).unlink()
        with self.assertRaises(es.Fail) as ctx:
            es.verify_dir(dest)
        self.assertEqual(ctx.exception.code, "transfer-set")

    def test_verify_rejects_extra_entry(self):
        dest = make_transfer(self.tmp)
        (dest / "extra.txt").write_text("x")
        with self.assertRaises(es.Fail) as ctx:
            es.verify_dir(dest)
        self.assertEqual(ctx.exception.code, "transfer-set")

    def test_verify_rejects_checksum_mismatch(self):
        dest = make_transfer(self.tmp)
        (dest / es.APP_APK).write_bytes(b"tampered")
        with self.assertRaises(es.Fail) as ctx:
            es.verify_dir(dest)
        self.assertEqual(ctx.exception.code, "checksum")

    def test_verify_rejects_checksum_listing_wrong_name(self):
        dest = make_transfer(self.tmp)
        (dest / es.CHECKSUMS).write_text(
            f"{hashlib.sha256(b'app-apk').hexdigest()}  other.apk\n"
            f"{hashlib.sha256(b'test-apk').hexdigest()}  {es.TEST_APK}\n")
        with self.assertRaises(es.Fail) as ctx:
            es.verify_dir(dest)
        self.assertEqual(ctx.exception.code, "checksum")

    def test_verify_rejects_subdirectory(self):
        dest = make_transfer(self.tmp)
        (dest / "nested").mkdir()
        with self.assertRaises(es.Fail) as ctx:
            es.verify_dir(dest)
        self.assertEqual(ctx.exception.code, "transfer-set")


class PortAndServerTests(unittest.TestCase):
    def test_reserve_ports_skips_an_occupied_port(self):
        blocker = socket.socket()
        blocker.bind(("127.0.0.1", 0))
        blocker.listen(1)
        taken = blocker.getsockname()[1]
        self.addCleanup(blocker.close)
        # Candidate ranges that begin at the taken port must not return it.
        free = socket.socket()
        free.bind(("127.0.0.1", 0))
        free_port = free.getsockname()[1]
        free.close()
        base, server = es.reserve_ports(bases=[taken - taken % 2, taken - taken % 2 + 2],
                                        servers=[taken, free_port])
        self.assertEqual(server, free_port)
        self.assertNotIn(base, (taken, taken - taken % 2))

    def test_reserve_ports_fails_closed_when_no_pair_is_free(self):
        blocker = socket.socket()
        blocker.bind(("127.0.0.1", 0))
        blocker.listen(1)
        self.addCleanup(blocker.close)
        port = blocker.getsockname()[1]
        with self.assertRaises(es.Fail) as ctx:
            es.reserve_ports(bases=[port], servers=range(port, port + 1))
        self.assertEqual(ctx.exception.code, "ports")


class IdentityTests(unittest.TestCase):
    def test_identity_refuses_a_different_avd(self):
        adb = es.Adb("adb", 37037, "emulator-5554")
        fake = FakeAdb({"emu avd name": (0, "conspect-tv-other\nOK\n")})
        with mock.patch.object(es, "run", fake):
            with self.assertRaises(es.Fail) as ctx:
                es.identity(adb, "conspect-tv-mine", "arm64-v8a")
        self.assertEqual(ctx.exception.code, "identity")
        self.assertFalse(adb.verified)

    def test_identity_refuses_wrong_abi(self):
        adb = es.Adb("adb", 37037, "emulator-5554")
        fake = FakeAdb(good_replies("conspect-tv-mine", abi="x86_64"))
        with mock.patch.object(es, "run", fake):
            with self.assertRaises(es.Fail) as ctx:
                es.identity(adb, "conspect-tv-mine", "arm64-v8a")
        self.assertEqual(ctx.exception.code, "identity")

    def test_mutation_refused_before_identity(self):
        adb = es.Adb("adb", 37037, "emulator-5554")
        with self.assertRaises(es.Fail) as ctx:
            adb.mutate("install", "-r", "x.apk")
        self.assertEqual(ctx.exception.code, "identity")

    def test_adb_always_uses_owned_server_and_ignores_inherited_routing(self):
        adb = es.Adb("adb", 37555, "emulator-5554")
        env = adb.env()
        self.assertEqual(env["ADB_SERVER_SOCKET"], "tcp:localhost:37555")
        with mock.patch.dict(os.environ, {"ADB_SERVER_SOCKET": "tcp:203.0.113.9:5037", "ANDROID_SERIAL": "x"}):
            env = adb.env()
            self.assertEqual(env["ADB_SERVER_SOCKET"], "tcp:localhost:37555")
            self.assertNotIn("ANDROID_SERIAL", env)


class LaunchTests(unittest.TestCase):
    def _adb_with(self, replies):
        adb = es.Adb("adb", 37037, "emulator-5554")
        adb.verified = True
        return adb, FakeAdb(replies)

    def test_good_launch(self):
        adb, fake = self._adb_with(good_replies("c"))
        with mock.patch.object(es, "run", fake):
            es.launch(adb)

    def test_launch_refused_when_leanback_resolves_elsewhere(self):
        adb, fake = self._adb_with(good_replies("c", activity="studio.conspect.cast.tv/.Other"))
        with mock.patch.object(es, "run", fake):
            with self.assertRaises(es.Fail) as ctx:
                es.launch(adb)
        self.assertEqual(ctx.exception.code, "launch-resolve")

    def test_launch_fails_when_am_start_is_not_ok(self):
        replies = good_replies("c")
        replies["am start -W"] = (0, "Error: Activity class does not exist.\n")
        adb, fake = self._adb_with(replies)
        with mock.patch.object(es, "run", fake):
            with self.assertRaises(es.Fail) as ctx:
                es.launch(adb)
        self.assertEqual(ctx.exception.code, "launch-start")

    def test_launch_fails_when_not_foreground(self):
        replies = good_replies("c")
        replies["dumpsys activity activities"] = (0, "  mResumedActivity: ActivityRecord{1 u0 com.other/.Main t1}\n")
        adb, fake = self._adb_with(replies)
        with mock.patch.object(es, "run", fake), mock.patch.object(es, "FOREGROUND_TIMEOUT", 0.1):
            with self.assertRaises(es.Fail) as ctx:
                es.launch(adb)
        self.assertEqual(ctx.exception.code, "launch-foreground")


class InstrumentTests(unittest.TestCase):
    def test_good_run_passes_with_exact_count(self):
        self.assertEqual(es.parse_instrument(OK_RUN, 0), 2)

    def test_transport_failure_rejected_even_with_ok_text(self):
        with self.assertRaises(es.Fail) as ctx:
            es.parse_instrument(OK_RUN, 1)
        self.assertEqual(ctx.exception.code, "instrument-transport")

    def test_missing_final_code_rejected(self):
        truncated = OK_RUN.replace("INSTRUMENTATION_CODE: -1\n", "")
        with self.assertRaises(es.Fail) as ctx:
            es.parse_instrument(truncated, 0)
        self.assertEqual(ctx.exception.code, "instrument-no-final")

    def test_failure_record_rejected(self):
        bad = OK_RUN.replace("OK (2 tests)", "FAILURES!!!\nTests run: 2,  Failures: 1")
        with self.assertRaises(es.Fail) as ctx:
            es.parse_instrument(bad, 0)
        self.assertEqual(ctx.exception.code, "instrument-failure")

    def test_zero_tests_rejected(self):
        zero = "OK (0 tests)\n\nINSTRUMENTATION_CODE: -1\n"
        with self.assertRaises(es.Fail) as ctx:
            es.parse_instrument(zero, 0)
        self.assertEqual(ctx.exception.code, "instrument-count")

    def test_wrong_count_rejected(self):
        one = OK_RUN.replace("OK (2 tests)", "OK (1 test)")
        with self.assertRaises(es.Fail) as ctx:
            es.parse_instrument(one, 0)
        self.assertEqual(ctx.exception.code, "instrument-count")


class TeardownTests(unittest.TestCase):
    def test_teardown_stops_only_owned_children_and_never_calls_emu_kill(self):
        stopped = []

        class Fake:
            def __init__(self, name):
                self.name = name
                self.pid = 1000 + len(name)

            def stop(self, grace=10.0):
                stopped.append(self.name)
                return 0

        state = {"server": Fake("server"), "emu": Fake("emu")}
        es.teardown(state)
        self.assertEqual(stopped, ["emu", "server"])

    def test_teardown_tolerates_nothing_started(self):
        es.teardown({"server": None, "emu": None})


class SupervisionTests(unittest.TestCase):
    def test_timeout_is_a_distinct_failure(self):
        with self.assertRaises(es.Fail) as ctx:
            es.run(["/bin/sleep", "5"], env=os.environ.copy(), timeout=0.2)
        self.assertEqual(ctx.exception.code, "timeout")

    def test_wait_for_respects_monotonic_deadline(self):
        with self.assertRaises(es.Fail) as ctx:
            es.wait_for(es.time.monotonic() + 0.2, lambda: False, "boot-timeout", "boot", step=0.05)
        self.assertEqual(ctx.exception.code, "boot-timeout")

    def test_owned_child_death_is_detected(self):
        owned = es.Owned(["/bin/sh", "-c", "exit 3"], env=os.environ.copy(),
                         log_path=pathlib.Path(tempfile.mkstemp()[1]))
        owned.proc.wait(5)
        self.assertFalse(owned.alive())
        self.assertEqual(owned.stop(), 3)

    def test_stop_terminates_a_live_owned_group(self):
        owned = es.Owned(["/bin/sh", "-c", "sleep 30"], env=os.environ.copy(),
                         log_path=pathlib.Path(tempfile.mkstemp()[1]))
        self.assertTrue(owned.alive())
        owned.stop(grace=2)
        self.assertFalse(owned.alive())


class PreconditionTests(unittest.TestCase):
    def test_unsupported_host_is_refused(self):
        with mock.patch.object(es, "host_kind", return_value="linux-arm64"):
            with self.assertRaises(es.Fail) as ctx:
                es.doctor()
        self.assertEqual(ctx.exception.code, "unsupported")

    def test_run_refuses_unverified_transfer_before_boot(self):
        tmp = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(lambda: __import__("shutil").rmtree(tmp, ignore_errors=True))
        dest = make_transfer(tmp, app=b"app-apk")
        (dest / es.APP_APK).write_bytes(b"tampered")
        with mock.patch.object(es, "reserve_ports") as reserve:
            with self.assertRaises(es.Fail) as ctx:
                es.cmd_run(dest)
        self.assertEqual(ctx.exception.code, "checksum")
        reserve.assert_not_called()


if __name__ == "__main__":
    unittest.main()
