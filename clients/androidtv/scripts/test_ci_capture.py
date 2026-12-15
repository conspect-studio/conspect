"""Tests for the pure checks and refusals of ci_capture.py (#838). No SDK or emulator is used.

Run: python3 -m unittest -q clients/androidtv/scripts/test_ci_capture.py
"""
from __future__ import annotations

import os
import pathlib
import struct
import subprocess
import sys
import tempfile
import unittest
import zlib
from unittest import mock

import yaml

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import ci_capture as cc  # noqa: E402


def chunk(kind: bytes, body: bytes) -> bytes:
    return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))


def png(width: int, rows: list[tuple[int, bytes]]) -> bytes:
    header = struct.pack(">IIBBBBB", width, len(rows), 8, 6, 0, 0, 0)
    pixels = b"".join(bytes([kind]) + row for kind, row in rows)
    return cc.PNG_SIGNATURE + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(pixels)) + chunk(b"IEND", b"")


BLACK = bytes([0, 0, 0, 255])
WHITE = bytes([255, 255, 255, 255])


class PngStatsTests(unittest.TestCase):
    def test_counts_lit_pixels_and_ignores_alpha(self):
        self.assertEqual(cc.png_stats(png(2, [(0, BLACK + WHITE), (0, BLACK + BLACK)])), (2, 2, 1))

    def test_every_filter_reconstructs_the_row_above(self):
        white_row = WHITE + WHITE
        zero = bytes(4)
        # Encodings of a second all-white row under filters Sub, Up, Average and Paeth.
        encoded = {
            1: WHITE + zero,
            2: zero + zero,
            3: bytes([128, 128, 128, 128]) + zero,
            4: zero + zero,
        }
        for kind, row in encoded.items():
            with self.subTest(kind=kind):
                self.assertEqual(cc.png_stats(png(2, [(0, white_row), (kind, row)])), (2, 2, 4))

    def test_refuses_non_png_truncated_and_corrupt(self):
        good = png(1, [(0, WHITE)])
        for data in (b"not a png", good[:-12], good[:20], good[:-1] + b"\x00"):
            with self.subTest(data=data[:12]), self.assertRaises(cc.es.Fail):
                cc.png_stats(data)


def idle_dump(sender_height=52, package=None, **change):
    """A uiautomator dump of the idle screen as a 1080p TV reports it; `change` replaces (text, bounds) by id."""
    package = package or cc.es.APP_ID
    nodes = {}
    for row, (name, text) in enumerate(cc.IDLE_COPY.items()):
        top = 100 + row * 80
        nodes[name] = (text, f"[200,{top}][900,{top + 60}]")
    nodes["idle_sender"] = (cc.IDLE_COPY["idle_sender"], f"[400,260][1520,{260 + sender_height}]")
    nodes["idle_step_2"] = ("Select\xa0\xa0\xa0Cast, then choose what to\xa0show", nodes["idle_step_2"][1])
    nodes["idle_version"] = ("Version 0.1.0", "[880,970][1040,1000]")
    nodes |= change
    body = "".join(
        f'<node text="{text.replace(chr(160), "&#160;")}" resource-id="{cc.es.APP_ID}:id/{name}" '
        f'package="{package}" bounds="{bounds}" />'
        for name, (text, bounds) in nodes.items() if text is not None)
    return f"<?xml version='1.0' encoding='UTF-8' ?><hierarchy>{body}</hierarchy>"


class IdleLayoutTests(unittest.TestCase):
    def test_full_copy_inside_the_safe_area_is_accepted(self):
        self.assertEqual(cc.idle_layout(idle_dump())[0], "")
        self.assertEqual(cc.idle_layout(idle_dump(sender_height=68))[1], 68)

    def test_each_problem_is_refused(self):
        cases = {
            "idle_step_3 missing": idle_dump(idle_step_3=(None, "")),
            "idle_sender text": idle_dump(idle_sender=("Ready to cast", "[200,400][900,460]")),
            "idle_step_2 text": idle_dump(idle_step_2=("Select Cast", "[200,400][900,460]")),
            "idle_version text": idle_dump(idle_version=("0.1.0", "[880,970][1040,1000]")),
            "idle_wordmark outside": idle_dump(idle_wordmark=("Conspect", "[95,100][900,160]")),
            "idle_version outside": idle_dump(idle_version=("Version 0.1.0", "[880,970][1040,1027]")),
            "idle_step_1 outside": idle_dump(idle_step_1=(cc.IDLE_COPY["idle_step_1"], "[200,500][200,560]")),
            "idle_wordmark missing": idle_dump(package="android"),
        }
        for why, dump in cases.items():
            with self.subTest(why):
                self.assertIn(why, cc.idle_layout(dump)[0])
        self.assertTrue(cc.idle_layout("not xml")[0])


class FontScaleTests(unittest.TestCase):
    def device(self, reported=None, grows=True):
        state = {"scale": "1.0"}
        image = png(32, [(0, WHITE * 32)] * 18)

        def answer(args):
            if args[1:4] == ("settings", "put", "system"):
                state["scale"] = args[-1]
                return 0, ""
            if args[1:4] == ("settings", "get", "system"):
                return 0, reported or state["scale"]
            if args == ("shell", "-T", "screencap", "-p"):
                return 0, image
            if args[1] == "am":
                return 0, "Status: ok\n"
            if args[1] == "dumpsys":
                return 0, resumed(self.foreground)
            if args[1] == "input":
                self.foreground = LAUNCHER
            if args[1] == "cat":
                return 0, idle_dump(sender_height=68 if grows and state["scale"] == "1.3" else 52)
            return 0, ""

        class Device(FakeDevice):
            def start(device, *args):
                self.foreground = cc.es.ACTIVITY

        self.foreground = cc.es.ACTIVITY
        return Device(answer)

    def captures(self, device):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(cc, "time", Clock()):
            return cc.captures(device, pathlib.Path(tmp))

    def test_original_states_at_1_0_then_a_cold_start_at_1_3(self):
        shots = self.captures(self.device())
        self.assertEqual([(s["file"], s["font_scale"]) for s in shots], [
            ("01-idle-cold-start.png", "1.0"), ("02-idle-resumed.png", "1.0"),
            ("03-idle-cast-launch.png", "1.0"), ("04-idle-font-1.3.png", "1.3")])

    def test_a_scale_that_is_not_set_or_not_drawn_is_refused(self):
        for device, why in ((self.device(reported="1.0"), "font_scale"), (self.device(grows=False), "not larger")):
            with self.subTest(why), self.assertRaisesRegex(cc.es.Fail, why):
                self.captures(device)


class IdentityTests(unittest.TestCase):
    def test_resumed_component(self):
        dump = "  topResumedActivity=ActivityRecord{1a2 u0 studio.conspect.cast.tv/.MainActivity t12}\n"
        self.assertEqual(cc.resumed_component(dump), cc.es.ACTIVITY)
        self.assertEqual(cc.resumed_component("nothing resumed"), "")

    def test_idle_text_must_belong_to_the_app(self):
        node = '<node index="0" text="Cast to this TV" package="{}" />'
        self.assertTrue(cc.shows_idle_screen(node.format(cc.es.APP_ID)))
        self.assertFalse(cc.shows_idle_screen(node.format("android")))
        self.assertFalse(cc.shows_idle_screen(f'<node text="Keeps stopping" package="{cc.es.APP_ID}" />'))


class FakeDevice(cc.Device):
    """Scripted adb: `answer(args)` returns (exit code, stdout)."""

    def __init__(self, answer):
        super().__init__(pathlib.Path("/nonexistent"))
        self.answer, self.calls = answer, []

    def raw(self, *args, timeout=60):
        self.calls.append(args)
        code, out = self.answer(args)
        return subprocess.CompletedProcess(args, code, out if isinstance(out, bytes) else out.encode(), b"")


class Clock:
    def __init__(self):
        self.now = 0.0

    def monotonic(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds


def resumed(component):
    return f"  topResumedActivity=ActivityRecord{{1 u0 {component} t1}}\n" if component else ""


LAUNCHER = "com.google.android.tvlauncher/.MainActivity"


class StatusTests(unittest.TestCase):
    def test_non_zero_exit_is_a_failure_whatever_it_printed(self):
        device = FakeDevice(lambda args: (1, "Status: ok"))
        for call in (lambda: device.shell("input", "keyevent", "KEYCODE_HOME"), lambda: device.start("-n", "a/.b"),
                     lambda: cc.screencap(device)):
            with self.assertRaises(cc.es.Fail):
                call()

    def test_launch_needs_status_ok(self):
        for out in ("", "Status: timeout\n", "Error: Activity class does not exist.\nStatus: ok\n"):
            with self.subTest(out=out), self.assertRaises(cc.es.Fail):
                FakeDevice(lambda args: (0, out)).start("-n", cc.es.ACTIVITY)
        FakeDevice(lambda args: (0, "Status: ok\r\nComplete\r\n")).start("-n", cc.es.ACTIVITY)


class ScreencapTests(unittest.TestCase):
    def capture(self, exit_code):
        image = png(32, [(0, WHITE * 32)] * 18)  # 576 lit pixels, landscape
        node = idle_dump()

        def answer(args):
            if args == ("shell", "-T", "screencap", "-p"):
                return exit_code, image
            if args[1] == "dumpsys":
                return 0, resumed(cc.es.ACTIVITY)
            return 0, node if args[1] == "cat" else ""

        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(cc, "time", Clock()):
            try:
                cc.capture_app(FakeDevice(answer), pathlib.Path(tmp), "shot", "state")
            finally:
                self.written = sorted(p.name for p in pathlib.Path(tmp).iterdir())

    def test_valid_png_with_zero_exit_is_kept(self):
        self.capture(0)
        self.assertEqual(self.written, ["shot.png"])

    def test_valid_png_with_non_zero_exit_is_rejected(self):
        with self.assertRaisesRegex(cc.es.Fail, "exited 1"):
            self.capture(1)
        self.assertEqual(self.written, [])


class HomeTests(unittest.TestCase):
    def leave(self, *foregrounds, key_exit=0):
        seen = list(foregrounds)

        def answer(args):
            if args[1] == "input":
                return key_exit, ""
            return 0, resumed(seen.pop(0) if len(seen) > 1 else seen[0])

        with mock.patch.object(cc, "time", Clock()):
            return cc.leave_to_home(FakeDevice(answer))

    def test_confirmed_other_app(self):
        self.assertEqual(self.leave(cc.es.ACTIVITY, "", LAUNCHER, LAUNCHER), LAUNCHER)

    def test_empty_unchanged_own_or_flickering_foreground_is_never_away(self):
        for seen in (("",), (cc.es.ACTIVITY,), (cc.es.APP_ID + "/.Other",), (LAUNCHER, "") * 20):
            with self.subTest(seen=seen[:2]), self.assertRaises(cc.es.Fail):
                self.leave(*seen)

    def test_failed_key_event(self):
        with self.assertRaises(cc.es.Fail):
            self.leave(LAUNCHER, key_exit=1)


def complete_record(staged):
    shots = []
    for name in cc.SHOTS:
        (staged / f"{name}.png").write_bytes(name.encode())
        shots.append({"file": f"{name}.png", "sha256": cc.hashlib.sha256(name.encode()).hexdigest()})
    return {"run_url": "u", "device": {"leanback": "true", "locale": "en-US", "play_services_installed": False},
            "smoke": {"result": "passed"}, "screenshots": shots}


class PublicationTests(unittest.TestCase):
    def run_main(self, collect):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        out = pathlib.Path(tmp.name)
        head = "a" * 40
        with mock.patch.dict(os.environ, {"GITHUB_ACTIONS": "true", "HEAD_SHA": head}), \
                mock.patch.object(cc.subprocess, "check_output", return_value=head + "\n"), \
                mock.patch.object(cc, "collect", collect):
            code = cc.main([tmp.name])
        return code, sorted(str(p.relative_to(out)) for p in out.rglob("*") if p.is_file())

    def collector(self, change=lambda record, staged: None, error=None):
        def collect(head, work, staged, logs):
            (logs / "smoke.log").write_text("smoke")
            record = complete_record(staged)
            change(record, staged)
            if error:
                raise error
            return record
        return collect

    def test_success_publishes_screenshots_and_provenance(self):
        code, files = self.run_main(self.collector())
        self.assertEqual(code, 0)
        self.assertEqual(files, sorted(["logs/smoke.log", "evidence/smoke.log", "evidence/provenance.json",
                                        *(f"evidence/{name}.png" for name in cc.SHOTS)]))

    def test_any_failure_or_missing_attestation_leaves_logs_only(self):
        def drop(record, staged):
            record["screenshots"].pop()

        cases = {
            "capture failed": self.collector(error=cc.fail("boom")),
            "tool timeout": self.collector(error=subprocess.TimeoutExpired("adb", 1)),
            "empty locale": self.collector(lambda r, s: r["device"].update(locale="")),
            "no run url": self.collector(lambda r, s: r.update(run_url="")),
            "not leanback": self.collector(lambda r, s: r["device"].update(leanback="false")),
            "smoke failed": self.collector(lambda r, s: r["smoke"].update(result="failed")),
            "missing shot": self.collector(drop),
            "changed image": self.collector(lambda r, s: (s / f"{cc.SHOTS[0]}.png").write_bytes(b"other")),
        }
        for name, collect in cases.items():
            with self.subTest(name):
                self.assertEqual(self.run_main(collect), (1, ["logs/smoke.log"]))


BADGING = "package: name='studio.conspect.cast.tv' versionCode='1' versionName='0.1.0' platformBuildVersionName=''\n"


class ReleaseBuildTests(unittest.TestCase):
    def test_identity_refuses_debuggable_and_other_packages(self):
        self.assertEqual(cc.release_identity(BADGING), {"version_code": "1", "version_name": "0.1.0"})
        for badging in (BADGING + "application-debuggable\n", BADGING.replace(".tv'", ".tv.test'"), ""):
            with self.subTest(badging=badging[-30:]), self.assertRaises(cc.es.Fail):
                cc.release_identity(badging)

    def test_installed_apk_must_be_the_signed_release(self):
        def answer(digest, install="Success"):
            def reply(args):
                if args[0] == "uninstall":
                    return 0, "Success"
                if args[0] == "install":
                    return 0, install
                return (0, "package:/data/app/base.apk") if args[1] == "pm" else (0, f"{digest}  base.apk")
            return reply

        device = FakeDevice(answer("good"))
        cc.install_release(device, pathlib.Path("signed.apk"), "good")
        self.assertEqual([c[:2] for c in device.calls[:2]],
                         [("uninstall", cc.es.TEST_APP_ID), ("uninstall", cc.es.APP_ID)])
        for reply in (answer("debug"), answer("good", install="Failure")):
            with self.assertRaises(cc.es.Fail):
                cc.install_release(FakeDevice(reply), pathlib.Path("signed.apk"), "good")


class WorkflowTests(unittest.TestCase):
    def test_evidence_uploads_on_success_and_only_logs_on_failure(self):
        path = pathlib.Path(__file__).resolve().parents[3] / ".github/workflows/android-tv-capture.yml"
        steps = yaml.safe_load(path.read_text())["jobs"]["capture"]["steps"]
        uploads = {s["if"]: s["with"]["path"] for s in steps if "upload-artifact" in s.get("uses", "")}
        self.assertEqual(sorted(uploads), ["failure()", "success()"])
        self.assertTrue(uploads["success()"].endswith("/evidence"))
        self.assertTrue(uploads["failure()"].endswith("/logs/*.log"))
        self.assertNotIn("secrets.", path.read_text())


class RefusalTests(unittest.TestCase):
    def test_refuses_to_own_adb_outside_ci(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(os.environ, {"GITHUB_ACTIONS": ""}), \
                mock.patch.object(cc.subprocess, "run") as spawned:
            self.assertEqual(cc.main([tmp]), 1)
            spawned.assert_not_called()


if __name__ == "__main__":
    unittest.main()
