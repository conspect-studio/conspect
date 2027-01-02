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
import playback_fixture as pf  # noqa: E402


def chunk(kind: bytes, body: bytes) -> bytes:
    return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))


def png(width: int, rows: list[tuple[int, bytes]]) -> bytes:
    header = struct.pack(">IIBBBBB", width, len(rows), 8, 6, 0, 0, 0)
    pixels = b"".join(bytes([kind]) + row for kind, row in rows)
    return cc.PNG_SIGNATURE + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(pixels)) + chunk(b"IEND", b"")


BLACK = bytes([0, 0, 0, 255])
WHITE = bytes([255, 255, 255, 255])


class PngStatsTests(unittest.TestCase):
    def test_pixel_coordinates_and_channels_survive_up_filter(self):
        top = bytes([255, 0, 0, 255, 0, 255, 0, 255])
        bottom = bytes([0, 0, 255, 255, 255, 255, 0, 128])
        delta = bytes((b - a) % 256 for a, b in zip(top, bottom))
        self.assertEqual(cc.png_pixels(png(2, [(0, top), (2, delta)])), (2, 2, 4, [top, bottom]))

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


def srt_log():
    from test_emulator_smoke import srt_run
    values = (cc.es.SRT_TEST_CLASS, 'a' * 40, 'x86_64', 'd' * 64, 'e' * 64, '0')
    return ''.join(f'{key}: {value}\n' for key, value in zip(cc.es.SRT_LOG_HEADER, values)) + '\n' + srt_run()


def srt_record():
    return {"result": "passed", "test_class": cc.es.SRT_TEST_CLASS, "tests": sorted(cc.es.SRT_METHODS), "app_abi": "x86_64",
            "head_sha": "a" * 40, "app_apk_sha256": "d" * 64, "test_apk_sha256": "e" * 64,
            "variant": "debug (not the captured build)", "log": "srt-messages.log",
            "log_sha256": cc.hashlib.sha256(srt_log().encode()).hexdigest()}


def complete_record(staged):
    shots = []
    for name in cc.SHOTS:
        (staged / f"{name}.png").write_bytes(name.encode())
        shots.append({"file": f"{name}.png", "sha256": cc.hashlib.sha256(name.encode()).hexdigest()})
    playback = []
    for name in cc.PLAYBACK_SHOTS:
        (staged / f"{name}.png").write_bytes(name.encode())
        playback.append({"file": f"{name}.png", "sha256": cc.hashlib.sha256(name.encode()).hexdigest()})
    return {"run_url": "u", "device": {"leanback": "true", "locale": "en-US", "abi": "x86_64", "play_services_installed": False},
            "captured_build": {"variant": "release", "debuggable": False, "signed_apk_sha256": "a" * 64},
            "head_sha": "a" * 40, "smoke": {"result": "passed", "apk_sha256": [f"{'d' * 64}  app-debug.apk", f"{'e' * 64}  app-debug-androidTest.apk"]},
            "srt_messages": srt_record(), "screenshots": shots,
            "playback": {"kind": "k", "screenshots": playback, "target_sha256": "a" * 64, "test_apk_sha256": "b" * 64}}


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
            (logs / "srt-messages.log").write_text(srt_log())
            record = complete_record(staged)
            change(record, staged)
            if "replacement" in record:
                (logs / cc.SRT_LOG).write_bytes(record.pop("replacement"))
            if error:
                raise error
            return record
        return collect

    def test_rehashed_bad_measurement_is_not_publishable(self):
        def corrupt(record, staged):
            data = srt_log().replace('srt_stall=4800', 'srt_stall=1').encode()
            record['replacement'] = data
            record['srt_messages']['log_sha256'] = cc.hashlib.sha256(data).hexdigest()
        self.assertEqual(self.run_main(self.collector(corrupt)), (1, ['logs/smoke.log', 'logs/srt-messages.log']))

    def test_success_publishes_screenshots_and_provenance(self):
        code, files = self.run_main(self.collector())
        self.assertEqual(code, 0)
        self.assertEqual(files, sorted(["logs/smoke.log", "logs/srt-messages.log", "evidence/smoke.log",
                                        "evidence/srt-messages.log", "evidence/provenance.json",
                                        *(f"evidence/{name}.png" for name in cc.SHOTS + cc.PLAYBACK_SHOTS)]))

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
            "srt missing": self.collector(lambda r, s: r.pop("srt_messages")),
            "srt failed": self.collector(lambda r, s: r["srt_messages"].update(result="failed")),
            "srt four tests": self.collector(lambda r, s: r["srt_messages"]["tests"].pop()),
            "srt other class": self.collector(lambda r, s: r["srt_messages"].update(test_class=cc.es.TEST_CLASS)),
            "srt other head": self.collector(lambda r, s: r["srt_messages"].update(head_sha="b" * 40)),
            "srt other abi": self.collector(lambda r, s: r["srt_messages"].update(app_abi="arm64-v8a")),
            "srt other app": self.collector(lambda r, s: r["srt_messages"].update(app_apk_sha256="f" * 64)),
            "srt other log": self.collector(lambda r, s: r["srt_messages"].update(log_sha256="f" * 64)),
            "debug target": self.collector(lambda r, s: r["captured_build"].update(debuggable=True)),
            "changed target": self.collector(lambda r, s: r["playback"].update(target_sha256="c" * 64)),
            "missing shot": self.collector(drop),
            "missing playback shot": self.collector(lambda r, s: r["playback"]["screenshots"].pop()),
            "changed playback image": self.collector(lambda r, s: (s / f"{cc.PLAYBACK_SHOTS[1]}.png").write_bytes(b"x")),
            "changed image": self.collector(lambda r, s: (s / f"{cc.SHOTS[0]}.png").write_bytes(b"other")),
        }
        for name, collect in cases.items():
            with self.subTest(name):
                self.assertEqual(self.run_main(collect), (1, ["logs/smoke.log", "logs/srt-messages.log"]))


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
        workflow = yaml.safe_load(path.read_text())
        capture = workflow["jobs"]["capture"]
        steps = capture["steps"]
        uploads = {s["if"]: s["with"]["path"] for s in steps if "upload-artifact" in s.get("uses", "")}
        self.assertEqual(sorted(uploads), ["failure()", "success()"])
        self.assertTrue(uploads["success()"].endswith("/evidence"))
        self.assertTrue(uploads["failure()"].endswith("/logs/*.log"))
        # This job and its inherited settings are secretless; the separate MoQ job has its own token contract.
        self.assertNotIn("secrets.", yaml.safe_dump({**workflow, "jobs": {"capture": capture}}))


ROWS = ("Audio: English, not selected", "Audio: Spanish, selected", "Subtitles: Off, selected",
        "Subtitles: English, not selected", "Subtitles: Spanish, not selected")


def menu_dump(rows=ROWS, focused=None, title="Tracks", package=None, headers=("AUDIO", "SUBTITLES"), footer=None, footer_top=900):
    package = package or cc.es.APP_ID
    y = [200]

    def node(text="", desc="", foc=False, top=None, bottom=None):
        top = y[0] if top is None else top
        bottom = top + 100 if bottom is None else bottom
        y[0] = bottom
        return (f'<node text="{text}" content-desc="{desc}" package="{package}" '
                f'focused="{"true" if foc else "false"}" bounds="[300,{top}][1500,{bottom}]" />')

    parts = [node(title, top=100, bottom=190), node(headers[0], top=200, bottom=240)]
    y[0] = 240
    for i, r in enumerate(rows):
        if i == 2:
            parts.append(node(headers[1]))
        parts.append(node(desc=r, foc=(r == focused)))
    if footer:
        parts.append(node(footer, top=footer_top, bottom=footer_top + 60))
    return "<hierarchy>" + "".join(parts) + "</hierarchy>"


def status_lines(*blocks):
    lines = []
    for block in blocks:
        lines += [f"INSTRUMENTATION_STATUS: conspect_{k}={v}" for k, v in block.items()]
        lines += ["INSTRUMENTATION_STATUS_CODE: 1"]
    return lines


class PlaybackTests(unittest.TestCase):
    def test_complete_track_menu_is_accepted(self):
        self.assertEqual(cc.menu_problem(menu_dump(), audio_selected=1), "")
        self.assertEqual(len(cc.menu_rows(menu_dump())), 5)

    def test_incomplete_or_foreign_menu_is_refused(self):
        raw = ("Audio: en, selected", "Audio: es, not selected") + ROWS[2:]
        bad = {
            "no title": menu_dump(title="Other"),
            "other package": menu_dump(package="com.other"),
            "no headers": menu_dump(headers=("X", "Y")),
            "one audio row": menu_dump(rows=("Audio: English, selected", "Subtitles: Off, selected")),
            "no Off": menu_dump(rows=ROWS[:2] + ("Subtitles: English, selected",) + ROWS[3:]),
            "raw language codes": menu_dump(rows=raw),
            "not xml": "nope",
        }
        for name, dump in bad.items():
            with self.subTest(name):
                self.assertNotEqual(cc.menu_problem(dump, audio_selected=1), "")
        # default audio expected selected but Spanish is the marked one, and vice versa
        self.assertNotEqual(cc.menu_problem(menu_dump()), "")
        self.assertNotEqual(cc.menu_problem(menu_dump(), audio_selected=1, subtitle_selected=1), "")

    def test_focus_ring_is_separate_from_selected(self):
        dump = menu_dump(focused=ROWS[0])
        self.assertEqual(cc.ring_rows(dump), [ROWS[0]])
        self.assertEqual(cc.ring_rows(menu_dump(focused=ROWS[0], package="com.other")), [])
        self.assertEqual(cc.ring_rows(menu_dump()), [])

    def test_layout_requires_one_focused_row_clear_of_title_and_footer(self):
        self.assertEqual(cc.layout_problem(menu_dump(focused=ROWS[2])), "")
        self.assertNotEqual(cc.layout_problem(menu_dump()), "")  # nothing focused
        self.assertNotEqual(cc.layout_problem(menu_dump(focused=ROWS[4], footer="\u25bc 2 more below", footer_top=700)), "")  # overlaps footer

    def test_enlarged_menu_may_overflow_but_needs_frame_and_rows(self):
        self.assertEqual(cc.enlarged_menu_problem(menu_dump(rows=ROWS[:2])), "")
        self.assertNotEqual(cc.enlarged_menu_problem(menu_dump(rows=())), "")
        self.assertNotEqual(cc.enlarged_menu_problem(menu_dump(title="x")), "")

    FIT = {"row": "Subtitles: Spanish, not selected", "row_focused": "true", "row_top": "700", "row_bottom": "800",
           "viewport_top": "200", "viewport_bottom": "850", "footer_top": "2147483647"}

    def test_exact_final_row_must_sit_inside_viewport_and_above_footer(self):
        self.assertEqual(cc.row_fit_problem(self.FIT), "")
        for name, change in {
            "wrong row": {"row": "Subtitles: English, not selected"},
            "unfocused": {"row_focused": "false"},
            "clipped below": {"row_bottom": "900"},
            "clipped above": {"row_top": "100"},
            "over footer": {"footer_top": "780"},
        }.items():
            with self.subTest(name):
                self.assertNotEqual(cc.row_fit_problem(self.FIT | change), "")

    def test_footer_matches_the_measured_geometry(self):
        top = {"footer_visible": "true", "footer_text": "\u25bc 3 more below", "rows": "9",
               "rows_hidden_partly": "1", "rows_hidden_fully": "2"}
        self.assertEqual(cc.footer_problem(top, overflowing=True), "")
        for name, change in {
            "wrong count": {"footer_text": "\u25bc 2 more below"},
            "count ignores partly hidden": {"rows_hidden_partly": "0", "footer_text": "\u25bc 3 more below"},
            "other copy": {"footer_text": "Scroll for more"},
            "not shown": {"footer_visible": "false"},
            "no overflow": {"rows_hidden_partly": "0", "rows_hidden_fully": "0", "footer_text": "\u25bc 0 more below"},
            "everything hidden": {"rows_hidden_partly": "5", "rows_hidden_fully": "4", "footer_text": "\u25bc 9 more below"},
        }.items():
            with self.subTest(name):
                self.assertNotEqual(cc.footer_problem(top | change, overflowing=True), "")

    def test_terminal_footer_must_be_really_hidden_with_nothing_below(self):
        end = {"footer_visible": "false", "footer_text": "", "rows": "9", "rows_hidden_partly": "0", "rows_hidden_fully": "0"}
        self.assertEqual(cc.footer_problem(end, overflowing=False), "")
        for name, change in {
            "visible with other text": {"footer_visible": "true", "footer_text": "Scroll for more"},
            "visible empty": {"footer_visible": "true"},
            "row still below": {"rows_hidden_partly": "1"},
            "hidden row below": {"rows_hidden_fully": "1"},
        }.items():
            with self.subTest(name):
                self.assertNotEqual(cc.footer_problem(end | change, overflowing=False), "")

    def test_down_walk_must_cover_every_row_and_keep_the_last(self):
        rows = ["Audio: English, selected", "Audio: Spanish, not selected", "Subtitles: Off, selected",
                "Subtitles: English, not selected", "Subtitles: French, not selected", "Subtitles: Spanish, not selected"]
        ok = rows + [rows[-1]]
        self.assertEqual(cc.settled_focus(ok, 6), "")
        self.assertNotEqual(cc.settled_focus(rows, 6), "")                # never pressed past the end: not shown to stay
        self.assertNotEqual(cc.settled_focus(ok[:-2] + [rows[-2]], 6), "")  # stopped one row early (the eight-press bug)
        self.assertNotEqual(cc.settled_focus(rows[:2] + rows[:2] + [rows[1]], 6), "")  # revisits a row
        self.assertNotEqual(cc.settled_focus(rows[:-1] + [rows[-2]], 6), "")  # settled on a non-final row
        self.assertNotEqual(cc.settled_focus(ok, 7), "")                  # walk shorter than the list

    def test_sentinels_are_never_valid_observations(self):
        rows = ["Audio: English, selected", "Audio: Spanish, not selected", "Subtitles: Off, selected",
                "Subtitles: Spanish, not selected"]
        for bad in ("<0 rows ringed>", "<2 rows ringed>", ""):
            with self.subTest(bad):
                self.assertNotEqual(cc.settled_focus(rows + [bad, bad], 5), "")
                self.assertNotEqual(cc.settled_focus([bad] + rows + [rows[-1]], 5), "")

    def test_ring_observation_needs_exactly_one_row_after_bounded_retries(self):
        device = mock.Mock()
        device.shell.return_value = ""
        # A transient dump with no ring is re-dumped; the walk then proceeds only on exactly-one observations.
        steps = [ROWS[0], None, ROWS[1], ROWS[1]]  # start, (press 1 -> transient empty dump, then row 1), press 2 -> same
        dumps = iter([menu_dump(focused=ROWS[0]), menu_dump(), menu_dump(focused=ROWS[1]), menu_dump(focused=ROWS[1])])
        with mock.patch.object(cc, "dump_ui", side_effect=lambda d: next(dumps)), mock.patch.object(cc.time, "sleep"):
            with self.assertRaises(cc.es.Fail) as ctx:  # settles after 2 rows, but the list has 5
                cc.traverse_down(device, 5)
            self.assertIn("settled after 2 rows of 5", str(ctx.exception))
        multi = "<hierarchy>" + "".join(
            f'<node content-desc="{r}" package="{cc.es.APP_ID}" focused="true" bounds="[0,0][1,1]" />' for r in ROWS[:2]
        ) + "</hierarchy>"
        with mock.patch.object(cc, "dump_ui", return_value=multi), mock.patch.object(cc.time, "sleep"):
            with self.assertRaises(cc.es.Fail):
                cc.traverse_down(device, 5)
        with mock.patch.object(cc, "dump_ui", return_value=menu_dump()), mock.patch.object(cc.time, "sleep"):
            with self.assertRaises(cc.es.Fail):
                cc.traverse_down(device, 5)

    def test_capture_walks_by_observed_focus_not_a_fixed_key_count(self):
        import inspect
        source = inspect.getsource(cc.playback_captures)
        self.assertIn("traverse_down(device", source)
        self.assertNotIn("range(8)", source)

    def test_menu_pages_by_whole_rows_without_racing_scroll_callbacks(self):
        base = pathlib.Path(__file__).resolve().parents[1] / "app/src/main/kotlin/studio/conspect/cast/tv/"
        dialog = (base / "TrackMenuDialog.kt").read_text()
        self.assertIn("computeScrollDeltaToGetChildRectOnScreen", dialog)
        self.assertIn("TrackMenu.pageForward(action)", dialog)  # directional and generic actions share one page path
        self.assertIn("override fun pageScroll", dialog)
        self.assertIn("override fun arrowScroll", dialog)
        self.assertIn("TrackMenu.endPadding", dialog)   # re-derived from the current viewport on every layout
        self.assertNotIn("scrollTo(0, cut.bottom)", dialog)  # the old post-hoc snap is gone
        self.assertNotIn("scroll.post", dialog)

    def test_footer_and_scroll_have_stable_ids_and_the_test_reads_them(self):
        base = pathlib.Path(__file__).resolve().parents[1] / "app/src"
        self.assertIn("track_menu_footer", (base / "main/res/values/ids.xml").read_text())
        dialog = (base / "main/kotlin/studio/conspect/cast/tv/TrackMenuDialog.kt").read_text()
        self.assertIn("R.id.track_menu_footer", dialog)
        self.assertIn("R.id.track_menu_scroll", dialog)
        test = (base / "androidTest/kotlin/studio/conspect/cast/tv/PlaybackCaptureInstrumentedTest.kt").read_text()
        self.assertIn('idOf("track_menu_footer")', test)
        self.assertNotIn('contains("more below")', test)

    def test_long_list_feed_adds_subtitles_before_spanish_and_keeps_the_fixture(self):
        files = pf.verified_fixture()
        master, extra = pf.long_master(files)
        media = [l for l in master.decode().splitlines() if "TYPE=SUBTITLES" in l]
        self.assertEqual(len(media), 2 + len(pf.EXTRA_SUBTITLES))
        self.assertIn('NAME="English"', media[0])
        self.assertIn('LANGUAGE="spa"', media[-1])
        self.assertEqual(set(extra), {f"sub_x{i}.m3u8" for i in range(len(pf.EXTRA_SUBTITLES))})
        self.assertEqual(files["master.m3u8"], pf.verified_fixture()["master.m3u8"])  # committed master unchanged
        feed = pf.Feed().start()
        try:
            feed.long_subtitles = True
            import urllib.request
            url = f"http://127.0.0.1:{feed.port}/cast/{feed.token}/"
            self.assertEqual(urllib.request.urlopen(url + "master.m3u8").read(), master)
            self.assertEqual(urllib.request.urlopen(url + "sub_x0.m3u8").read(), files["sub_eng.m3u8"])
            feed.long_subtitles = False
            with self.assertRaises(Exception):
                urllib.request.urlopen(url + "sub_x0.m3u8")
        finally:
            feed.stop()

    def test_font_scale_is_reset_and_verified_by_the_activity(self):
        import inspect
        source = inspect.getsource(cc.playback_captures)
        self.assertLess(source.index("set_font_scale(device, FONT_SCALES[0])"), source.index('wait_phase("playing")'))
        self.assertEqual(source.count("effective font scale"), 2)
        test = (pathlib.Path(__file__).resolve().parents[1] / "app/src/androidTest/kotlin/studio/conspect/cast/tv/"
                "PlaybackCaptureInstrumentedTest.kt").read_text()
        self.assertEqual(test.count('"font_scale" to fontScale(activity)'), 2)
        self.assertIn("configuration.fontScale", test)

    def test_row_layout_reserves_room_for_tag_and_selected(self):
        src = (pathlib.Path(__file__).resolve().parents[1] / "app/src/main/kotlin/studio/conspect/cast/tv/"
               "TrackMenuDialog.kt").read_text()
        self.assertIn("LinearLayout.LayoutParams(0, -2, 1f)", src)  # name takes the remaining width
        self.assertIn("TruncateAt.END", src)
        self.assertNotIn("LinearLayout.LayoutParams(0, 1, 1f)", src)

    def test_terminal_row_needs_last_row_and_no_footer(self):
        self.assertEqual(cc.layout_problem(menu_dump(focused=ROWS[4]), last_row=True), "")
        self.assertNotEqual(cc.layout_problem(menu_dump(focused=ROWS[3]), last_row=True), "")
        self.assertNotEqual(cc.layout_problem(menu_dump(focused=ROWS[4], footer="\u25bc 1 more below"), last_row=True), "")

    def test_status_blocks_are_read_in_order(self):
        lines = status_lines({"phase": "playing", "frames_1": "3"}, {"phase": "menu-open"})
        self.assertEqual(cc.phase_of(lines, "menu-open"), {"phase": "menu-open"})
        self.assertEqual(cc.phase_of(lines, "playing")["frames_1"], "3")
        self.assertIsNone(cc.phase_of(lines, "switched"))
        self.assertIsNone(cc.phase_of(["INSTRUMENTATION_STATUS: conspect_phase=playing"], "playing"))  # unfinished block

    def test_unreached_states_say_this_is_not_cast_sender_proof(self):
        self.assertIn("NOT end-to-end", " ".join(cc.UNREACHED))


class FeedTests(unittest.TestCase):
    def test_committed_fixture_matches_its_manifest_and_has_the_tracks(self):
        files = pf.verified_fixture()
        master = files["master.m3u8"].decode()
        self.assertEqual(master.count("TYPE=AUDIO"), 2)
        self.assertEqual(master.count("TYPE=SUBTITLES"), 2)

    def test_tampered_or_extra_fixture_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            (root / "a.m3u8").write_bytes(b"x")
            manifest = root / "m.json"
            manifest.write_text('{"a.m3u8": "%s"}' % cc.hashlib.sha256(b"y").hexdigest())
            with self.assertRaises(pf.FixtureError):
                pf.verified_fixture(root, manifest)

    def test_serves_only_the_token_route_and_counts_without_logging_it(self):
        import urllib.error
        import urllib.request
        feed = pf.Feed({"master.m3u8": b"#EXTM3U\n"}).start()
        self.addCleanup(feed.stop)
        base = f"http://127.0.0.1:{feed.port}/cast/"
        self.assertEqual(len(feed.token), 43)
        ok = urllib.request.urlopen(f"{base}{feed.token}/master.m3u8")
        self.assertEqual((ok.status, ok.read()), (200, b"#EXTM3U\n"))
        for path in (f"{base}{'A' * 43}/master.m3u8", f"{base}{feed.token}/other.m3u8", "http://127.0.0.1:%d/x" % feed.port):
            with self.assertRaises(urllib.error.HTTPError) as caught:
                urllib.request.urlopen(path)
            self.assertEqual(caught.exception.code, 404)
        report = urllib.request.Request(f"{base}{feed.token}/report", data=b"{}", method="POST")
        self.assertEqual(urllib.request.urlopen(report).status, 204)
        self.assertEqual(feed.counts, {"m3u8": 1, "not_found": 3, "post_report": 1})

    def exchange(self, feed, request: bytes) -> bytes:
        import socket
        with socket.create_connection(("127.0.0.1", feed.port), timeout=5) as sock:
            sock.sendall(request)
            data = b""
            while chunk := sock.recv(4096):
                data += chunk
        return data

    def test_post_routes_length_and_counter_keys_are_exact(self):
        feed = pf.Feed({"master.m3u8": b"#EXTM3U\n"}).start()
        self.addCleanup(feed.stop)
        base = f"/cast/{feed.token}"

        def post(path, length="2"):
            raw = f"POST {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{{}}"
            return self.exchange(feed, raw.encode()).split(b"\r\n", 1)[0]

        self.assertIn(b" 204 ", post(f"{base}/report"))
        self.assertIn(b" 404 ", post(f"{base}/ladder"))
        for path in (f"{base}/report?x=1", f"{base}/report/", f"{base}/master.m3u8", f"{base}/evil",
                     f"/cast/{'A' * 43}/report", "/report", f"{base}/report#f"):
            with self.subTest(path=path):
                self.assertIn(b" 404 ", post(path))
        for length in ("-1", "abc", "", "65537", "9999999", "1.5", "+2", "2 2"):
            with self.subTest(length=length):
                self.assertIn(b" 400 ", post(f"{base}/report", length))
        self.assertEqual(feed.counts["post_report"], 1)
        self.assertEqual(feed.counts["post_ladder"], 1)
        self.assertLessEqual(set(feed.counts), set(pf.COUNTER_KEYS))
        self.assertNotIn(feed.token, " ".join(feed.counts))
        with self.assertRaises(ValueError):
            feed.count(f"post_{feed.token}")

    def test_get_with_query_or_extra_path_is_not_served(self):
        feed = pf.Feed({"master.m3u8": b"#EXTM3U\n"}).start()
        self.addCleanup(feed.stop)
        for path in (f"/cast/{feed.token}/master.m3u8?a=1", f"/cast/{feed.token}/master.m3u8/", f"/cast/{feed.token}//master.m3u8"):
            with self.subTest(path=path):
                reply = self.exchange(feed, f"GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n".encode())
                self.assertIn(b" 404 ", reply.split(b"\r\n", 1)[0])
        self.assertEqual(feed.counts, {"not_found": 3})

    def test_capture_script_acknowledges_after_the_switch_capture(self):
        import inspect
        source = inspect.getsource(cc.playback_captures)
        for n, shot in enumerate((2, 3, 4, 5), 1):
            self.assertLess(source.index(f"PLAYBACK_SHOTS[{shot}]"), source.index(f"feed.acknowledge({n})"))
            self.assertLess(source.index(f"feed.acknowledge({n})"), source.index("instrument.finish()"))
        self.assertIn("frames_2", source)
        self.assertNotIn("focused", source)
        self.assertNotIn("run-as", source)
        self.assertNotIn("uninstall", source)
        self.assertNotIn("es.APP_APK", source)
        test = (pathlib.Path(__file__).resolve().parents[1] / "app/src/androidTest/kotlin/studio/conspect/cast/tv/"
                "PlaybackCaptureInstrumentedTest.kt").read_text()
        self.assertIn("FLAG_DEBUGGABLE", test)
        self.assertIn("LoadUrl.parse(", test)
        self.assertNotIn("ParsedLoad(", test)
        self.assertNotIn("run-as", test)
        self.assertNotIn("HostnameVerifier", test)
        self.assertNotIn("capture-ack", test)
        self.assertIn("ack-$", test)


class SrtQualificationTests(unittest.TestCase):
    def test_capture_asks_the_smoke_for_the_srt_class_and_reads_the_kept_log(self):
        import inspect
        source = inspect.getsource(cc.collect)
        self.assertIn('"--srt-log", str(logs / SRT_LOG), "--head", head', source)
        self.assertLess(source.index("smoke.returncode != 0"), source.index("srt_attestation("))
        self.assertLess(source.index("srt_attestation("), source.index("install_release("))

    def test_attestation_comes_from_the_log_alone(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = pathlib.Path(tmp) / cc.SRT_LOG
            log.write_text("not a run")
            with self.assertRaises(cc.es.Fail):
                cc.srt_attestation(log, "a" * 40)

    def test_log_is_covered_by_the_failure_upload(self):
        self.assertTrue(pathlib.PurePath(cc.SRT_LOG).match("*.log"))


class ReleasePlaybackTests(unittest.TestCase):
    def test_failure_tail_redacts_before_truncation_and_limits_lines(self):
        token, cert = "A" * 43, "B" * 1100
        lines = ["old message\n"] * 105 + [cert + "x" * 16_300, token, " TLS failure\n"]
        tail = cc.playback_diagnostics(lines, token, cert)
        self.assertLessEqual(len(tail), 16_384)
        self.assertNotIn("BBBB", tail)
        self.assertNotIn(token, tail)
        self.assertIn("<redacted> TLS failure", tail)
        self.assertNotIn("old message", cc.playback_diagnostics(["old message\n"] + ["ok\n"] * 100, token, cert))

    def test_signer_mismatch_or_multiple_signers_refused(self):
        valid = "Signer #1 certificate SHA-256 digest: " + "a" * 64
        self.assertEqual(cc.single_signer(valid), "a" * 64)
        for wrong in ("", valid + "\n" + valid, valid.replace("a" * 64, "a" * 63)):
            with self.assertRaises(cc.es.Fail):
                cc.single_signer(wrong)

    def test_companion_sign_failure_always_deletes_ephemeral_key(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(os.environ, {"JAVA_HOME": tmp}):
            root = pathlib.Path(tmp)
            apk = root / "fixture.apk"
            apk.write_bytes(b"placeholder")
            key = root / "test-only.p12"
            def tool(*args, **kw):
                if "badging" in args:
                    return BADGING
                if "-genkeypair" in args:
                    key.touch()
                if args[-1] == str(apk) and "sign" in args and "androidTest" in args[args.index("--out") + 1]:
                    raise cc.fail("companion failed")
                return ""
            with mock.patch.object(cc, "RELEASE_APK", apk), mock.patch.object(cc, "tool", tool):
                with self.assertRaisesRegex(cc.es.Fail, "companion failed"):
                    cc.sign_release(root, root, apk)
                self.assertFalse(key.exists())


class RefusalTests(unittest.TestCase):
    def test_refuses_to_own_adb_outside_ci(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(os.environ, {"GITHUB_ACTIONS": ""}), \
                mock.patch.object(cc.subprocess, "run") as spawned:
            self.assertEqual(cc.main([tmp]), 1)
            spawned.assert_not_called()


if __name__ == "__main__":
    unittest.main()
