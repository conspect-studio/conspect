"""Tests for the pure checks and refusals of ci_capture_shell.py (#850). No SDK or emulator is used."""
from __future__ import annotations

import os
import pathlib
import re
import sys
import tempfile
import unittest
import zipfile
from unittest import mock

try:
    import yaml
except ImportError:  # the shell tests stay stdlib-only; workflow wiring is checked where PyYAML exists (CI)
    yaml = None

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import ci_capture_shell as cs  # noqa: E402

APP = cs.es.APP_ID
ROOT = pathlib.Path(__file__).resolve().parents[3]


def dump(*nodes, package=APP):
    body = "".join(f'<node text="{t}" class="{c}" package="{package}" enabled="{str(e).lower()}" bounds="{b}"/>'
                   for t, c, e, b in nodes)
    return f"<hierarchy>{body}</hierarchy>"


class ParseTests(unittest.TestCase):
    def test_ignores_other_packages_and_bad_xml(self):
        self.assertEqual(cs.ui_nodes(dump(("x", "android.widget.Button", True, "[0,0][10,10]"), package="com.other")), [])
        self.assertEqual(cs.ui_nodes("<not xml"), [])

    def test_button_and_reachability(self):
        nodes = cs.ui_nodes(dump(("Accept", "android.widget.Button", False, "[0,90][50,120]"),
                                 ("Accept", "android.widget.TextView", True, "[0,0][5,5]")))
        accept = cs.button(nodes, "accept")
        self.assertFalse(accept["enabled"])
        self.assertEqual(cs.center(accept), (25, 105))
        self.assertTrue(cs.on_screen(accept, 100, 120))
        self.assertFalse(cs.on_screen(accept, 100, 100))

    def test_states_need_all_signals(self):
        good = cs.ui_nodes(dump((cs.TEXT["unlinked_title"], "android.widget.TextView", True, "[0,0][9,9]"),
                                (cs.TEXT["unconfigured"], "android.widget.TextView", True, "[0,0][9,9]")))
        self.assertTrue(cs.unlinked_ok(good))
        fixture = good + cs.ui_nodes(dump(("Studio A (fixture)", "android.widget.TextView", True, "[0,0][9,9]")))
        self.assertFalse(cs.unlinked_ok(fixture))
        self.assertFalse(cs.pending_ok(good))

    def test_approval_requires_enabled_accept_on_screen(self):
        check = cs.approval_ok(100, 200)
        rows = [(cs.TEXT["approve_title"], "android.widget.TextView", True, "[0,0][9,9]"),
                (cs.TEXT["reject"], "android.widget.Button", True, "[0,150][40,190]")]
        for enabled, expect in ((True, True), (False, False)):
            nodes = cs.ui_nodes(dump(*rows, (cs.TEXT["accept"], "android.widget.Button", enabled, "[50,150][90,190]")))
            self.assertEqual(check(nodes), expect)
        offscreen = cs.ui_nodes(dump(*rows, (cs.TEXT["accept"], "android.widget.Button", True, "[50,150][90,250]")))
        self.assertFalse(check(offscreen))


class ReleaseTests(unittest.TestCase):
    def apk(self, tmp, **members):
        path = pathlib.Path(tmp) / "a.apk"
        with zipfile.ZipFile(path, "w") as z:
            for name, data in members.items():
                z.writestr(name.replace("_", "."), data)
        return path

    def test_fixture_in_dex_or_manifest_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            cs.release_is_fixture_free(self.apk(tmp, classes_dex=b"ShellActivity", AndroidManifest_xml=b"x"))
            for member in ("classes_dex", "AndroidManifest_xml"):
                with self.assertRaises(cs.es.Fail):
                    cs.release_is_fixture_free(self.apk(tmp, **{member: b"..FixtureShellActivity.."}))

    def test_fixture_source_only_in_debug_or_test(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            (root / "debug").mkdir(); (root / "main").mkdir()
            (root / "debug/FixtureShellActivity.kt").write_text("")
            cs.fixture_only_in_debug(root)
            (root / "main/FixtureX.kt").write_text("")
            with self.assertRaises(cs.es.Fail):
                cs.fixture_only_in_debug(root)

    def test_real_source_tree_is_clean(self):
        cs.fixture_only_in_debug(cs.FIXTURE_ROOT)


class ContractTests(unittest.TestCase):
    def test_copied_strings_match_the_app(self):
        xml = (ROOT / "clients/androidtv/app/src/main/res/values/strings.xml").read_text(encoding="utf-8")
        strings = {m.group(1): m.group(2) for m in re.finditer(r'<string name="(\w+)">(.*?)</string>', xml)}
        wanted = {"unlinked_title": "shell_unlinked_title", "unconfigured": "shell_unconfigured",
                  "pending_title": "shell_pending_title", "pending_status": "shell_pending_status",
                  "review": "shell_review", "approve_title": "shell_approve_title", "accept": "shell_accept",
                  "reject": "shell_reject", "default_off": "shell_approve_default_off",
                  "linked_title": "shell_linked_title", "clear_button": "shell_clear_denial",
                  "clear_title": "shell_clear_title", "forget_button": "shell_forget",
                  "forget_title": "shell_forget_title", "cancel": "shell_cancel"}
        for key, name in wanted.items():
            self.assertEqual(cs.TEXT[key], strings[name].replace("\\u2019", "\u2019"), key)
        self.assertTrue(strings["shell_denied"].startswith(cs.TEXT["denied"]))
        self.assertEqual(strings["shell_accept_hint"], cs.HINT)
        self.assertEqual(strings["shell_forget_confirm"], cs.TEXT["forget_confirm"])
        self.assertEqual(strings["shell_clear_denial"], cs.TEXT["clear_confirm"])
        self.assertEqual(strings["shell_stop"], cs.TEXT["stop"])
        self.assertTrue(strings["shell_sharing"].startswith(cs.TEXT["sharing"]))
        self.assertTrue(strings["shell_running"].endswith(cs.TEXT["running"]))
        self.assertEqual(strings["shell_label_start_to"], cs.TEXT["start_to"])
        self.assertEqual(strings["shell_start"], cs.TEXT["start"])
        self.assertEqual(strings["shell_start_confirm_title"], cs.TEXT["start_title"])
        self.assertEqual(strings["shell_start_confirm_sources"].replace("%1$s", "Microphone"), cs.TEXT["start_sources"])
        self.assertEqual(strings["shell_start_confirm_target"].replace("\\n", " ").replace("%1$s", "Studio A (fixture)").replace("%2$s", "fx-a"),
                         cs.TEXT["start_target"])
        self.assertTrue(strings["shell_off_default"].startswith("%1$s is off"))
        for key, name in (("shell_right_screen", cs.APPROVAL_COLUMN_RIGHT[1].split(cs.TICK + " ")[1]),
                          ("shell_right_camera", cs.APPROVAL_COLUMN_RIGHT[2].split(cs.TICK + " ")[1]),
                          ("shell_right_mic", cs.APPROVAL_COLUMN_RIGHT[3].split(cs.TICK + " ")[1])):
            self.assertEqual(strings[key], name)
        self.assertEqual(f"APPROVED BY {'ops@example.test'}", cs.APPROVAL_COLUMN_LEFT[2])
        self.assertEqual(strings["shell_label_may"].upper(), "THIS DEVICE MAY")

    def test_fixture_activity_exists_only_in_debug_manifest(self):
        self.assertIn("FixtureShellActivity", (ROOT / "clients/androidtv/app/src/debug/AndroidManifest.xml").read_text())
        self.assertNotIn("Fixture", (ROOT / "clients/androidtv/app/src/main/AndroidManifest.xml").read_text())
        self.assertTrue(cs.SHELL.endswith(".link.ShellActivity"))

    @unittest.skipIf(yaml is None, "PyYAML not installed")
    def test_workflow_is_manual_secretless_and_uploads_only_on_success(self):
        path = ROOT / ".github/workflows/android-tv-capture.yml"
        text = path.read_text()
        workflow = yaml.safe_load(text)
        job = workflow["jobs"]["shell"]
        self.assertIn("inputs.shell_form != 'none'", job["if"])
        self.assertIn("workflow_dispatch", job["if"])  # never on pull_request
        capture = workflow["jobs"]["capture"]["if"]
        self.assertIn("inputs.shell_form == 'none'", capture)  # the TV job is skipped for a shell dispatch
        self.assertEqual(workflow[True]["workflow_dispatch"]["inputs"]["shell_form"]["default"], "none")
        self.assertEqual(workflow["permissions"], {"contents": "read"})
        self.assertNotIn("secrets.", text)
        self.assertEqual(workflow["permissions"], {"contents": "read"})
        self.assertNotIn("--licenses", text)
        steps = workflow["jobs"]["shell"]["steps"]
        uploads = {s["if"]: s["with"]["path"] for s in steps if "upload-artifact" in s.get("uses", "")}
        self.assertEqual(sorted(uploads), ["failure()", "success()"])
        self.assertTrue(uploads["success()"].endswith("/evidence"))
        checkout = next(s for s in steps if s.get("uses", "").startswith("actions/checkout"))
        self.assertEqual(checkout["with"]["ref"], "${{ inputs.sha }}")

    def test_profiles_are_official_images(self):
        for profile in cs.PROFILES.values():
            self.assertRegex(profile["image"], r"^system-images;android-36;(google_apis|google_apis_tablet|android-tv);x86_64$")


class ReadingTests(unittest.TestCase):
    def test_merge_overlaps_and_flags_gaps(self):
        a = ["t", "u", "v"]
        self.assertEqual(cs.merge_ordered(a, ["v", "w", "x"]), ["t", "u", "v", "w", "x"])
        self.assertEqual(cs.merge_ordered(a, ["v"]), a)
        self.assertIn(cs.GAP, cs.merge_ordered(a, ["y", "z"]))

    def test_sequence_must_match_exactly_in_order(self):
        for tv, seq in ((False, cs.APPROVAL_SEQUENCE_ONE_COLUMN), (True, cs.APPROVAL_SEQUENCE)):
            good = [cs.norm(t) for t in seq]
            self.assertEqual(cs.sequence_problem(good, tv), "")
            swapped = good[:5] + [good[8]] + good[6:8] + [good[5]] + good[9:]
            self.assertNotEqual(cs.sequence_problem(swapped, tv), "")
            self.assertNotEqual(cs.sequence_problem(good[:-1], tv), "")
            self.assertNotEqual(cs.sequence_problem(good + [cs.GAP], tv), "")
        self.assertNotEqual(cs.sequence_problem([cs.norm(t) for t in cs.APPROVAL_SEQUENCE], False), "")

    def test_tv_columns_split_and_hint_is_ignored(self):
        node = lambda t, x, y: (t, "android.widget.TextView", True, f"[{x},{y}][{x + 9},{y + 9}]")
        nodes = cs.ui_nodes(dump(node("L1", 10, 10), node("R1", 600, 5), node("L2", 10, 30), node(cs.HINT, 10, 50)))
        self.assertEqual(cs.body_columns(nodes, 500), [["L1", "L2"], ["R1"]])
        self.assertEqual(cs.body_columns(nodes, None), [["L1", "L2", "R1"][0:0] or ["R1", "L1", "L2"], []])

    def test_action_layout_stacked_or_side_by_side(self):
        reject, accept = {"box": (0, 100, 200, 150)}, {"box": (0, 160, 200, 210)}
        self.assertEqual(cs.action_layout(accept, reject), "stacked")
        self.assertEqual(cs.action_layout({"box": (210, 100, 400, 150)}, reject), "side-by-side")

    def test_dialog_needs_title_and_platform_buttons(self):
        def mk(cancel="Cancel", ok="Clear block"):
            return cs.ui_nodes(
                '<hierarchy><node text="Clear this block?" class="android.widget.TextView" package="%s" enabled="true" bounds="[0,0][9,9]"/>'
                '<node text="%s" resource-id="android:id/button2" class="android.widget.Button" package="%s" enabled="true" bounds="[0,0][9,9]"/>'
                '<node text="%s" resource-id="android:id/button1" class="android.widget.Button" package="%s" enabled="true" bounds="[0,0][9,9]"/></hierarchy>'
                % (APP, cancel, APP, ok, APP))
        check = cs.dialog_ok(cs.TEXT["clear_title"], cs.TEXT["clear_confirm"])
        self.assertTrue(check(mk()))
        self.assertFalse(check(mk(cancel="Dismiss")))
        self.assertFalse(check(mk(ok="Forget")))

    def test_start_dialog_and_cancel_predicates(self):
        T = "android.widget.TextView"
        def dlg(cancel="Cancel", ok="Start", sources=cs.TEXT["start_sources"], target=cs.TEXT["start_target"]):
            return cs.ui_nodes(
                '<hierarchy>' + "".join(f'<node text="{t}" class="{T}" package="{APP}" enabled="true" bounds="[0,{i}][9,{i + 5}]"/>'
                                        for i, t in enumerate((cs.TEXT["start_title"], sources, target)))
                + f'<node text="{cancel}" resource-id="android:id/button2" class="android.widget.Button" package="{APP}" enabled="true" bounds="[0,0][9,9]"/>'
                f'<node text="{ok}" resource-id="android:id/button1" class="android.widget.Button" package="{APP}" enabled="false" bounds="[0,0][9,9]"/></hierarchy>')
        self.assertTrue(cs.start_dialog_ok(dlg()))
        self.assertFalse(cs.start_dialog_ok(dlg(sources="Sharing: Camera. Nothing else on this device is used.")))
        self.assertFalse(cs.start_dialog_ok(dlg(target="To: Other ID: x")))
        self.assertFalse(cs.start_dialog_ok(dlg(cancel="Dismiss")))
        tv = lambda *rows: cs.ui_nodes(dump(*[(t, c, True, "[0,0][9,9]") for t, c in rows]))
        B = "android.widget.Button"
        ok = [("Linked", T), ("Microphone is chosen but not running. Nothing starts until you press Start.", T), ("Start", B)]
        self.assertTrue(cs.started_nothing_ok(tv(*ok)))
        self.assertFalse(cs.started_nothing_ok(tv(*ok, ("Stop", B))))
        self.assertFalse(cs.started_nothing_ok(tv(*ok, ("Start sharing?", T))))
        self.assertFalse(cs.started_nothing_ok(tv(*ok, ("Microphone is sharing to this destination now. Press Stop to end it.", T))))

    def test_post_confirm_predicates(self):
        tv = lambda *rows: cs.ui_nodes(dump(*[(t, c, True, "[0,0][9,9]") for t, c in rows]))
        T, B = "android.widget.TextView", "android.widget.Button"
        cleared = tv(("Linked", T), ("Camera is off. It stays off until you choose it and press Start.", T), ("Forget this link", B))
        self.assertTrue(cs.linked_cleared_ok(cleared))
        self.assertFalse(cs.linked_cleared_ok(tv(("Linked", T), ("Blocked here. x", T), ("Clear block", B), ("Forget this link", B))))
        self.assertTrue(cs.forgotten_ok(tv(("Not linked", T))))
        self.assertFalse(cs.forgotten_ok(tv(("Linked", T), ("Forget this link", B))))
        live = [("Linked", T), ("Sharing Camera to X (fx-a)", T), ("Camera is sharing to this destination now. Press Stop to end it.", T), ("Stop", B)]
        self.assertTrue(cs.sharing_fixture_ok(tv(*live)))
        self.assertFalse(cs.sharing_fixture_ok(tv(*live, ("Start", B))))
        self.assertFalse(cs.sharing_fixture_ok(tv(*live, ("Start will share to", T))))
        self.assertFalse(cs.sharing_fixture_ok(tv(("Linked", T), ("Stop", B))))

    def test_body_texts_orders_top_to_bottom_and_skips_buttons(self):
        nodes = cs.ui_nodes(dump(("B", "android.widget.TextView", True, "[0,50][9,60]"),
                                 ("A", "android.widget.TextView", True, "[0,10][9,20]"),
                                 ("Accept", "android.widget.Button", True, "[0,90][9,99]")))
        self.assertEqual(cs.body_texts(nodes), ["A", "B"])

    def test_every_form_has_an_exact_shot_set(self):
        self.assertEqual(len(cs.expected_shots("phone")), 19)
        self.assertEqual(len(cs.expected_shots("tablet")), 15)
        self.assertEqual(len(cs.expected_shots("phone", True)), 21)
        self.assertTrue(any("200-approval-final" in n for n in cs.expected_shots("phone")))
        self.assertFalse(any("200-" in n for n in cs.expected_shots("tablet")))
        self.assertTrue(cs.any_optional_subset("phone", cs.expected_shots("phone")))
        self.assertFalse(cs.any_optional_subset("phone", cs.expected_shots("phone")[:-1]))
        self.assertEqual(cs.expected_shots("tv")[0], "tv-release-unlinked.png")


class CaptionTests(unittest.TestCase):
    def test_sharing_fixture_caption_says_no_media(self):
        source = pathlib.Path(cs.__file__).read_text()
        self.assertIn("NO camera or microphone is open", source)
        self.assertIn("nothing is streamed", source)

    def test_approval_caption_makes_no_full_coverage_claim(self):
        text = cs.APPROVAL_CAPTION.format(scale="1.0").lower()
        self.assertIn("limited proof", text)
        self.assertIn("may be clipped", text)
        for overclaim in ("every row was read", "after every row", "on screen"):
            self.assertNotIn(overclaim, text)
        source = pathlib.Path(cs.__file__).read_text().lower()
        for overclaim in ("after every row was read", "reject/accept on screen", "reading every row"):
            self.assertNotIn(overclaim, source.replace("not " + overclaim, ""))


class FakeDriver(cs.Driver):
    """Driver over scripted uiautomator dumps: no device, no sleeps, no screenshots."""

    def __init__(self, dumps, form="phone"):
        super().__init__(mock.Mock(), pathlib.Path("."), form)
        self.dumps, self.index, self.shot_names, self.swipes = dumps, 0, [], 0

    def size(self): return 1000, 2000
    def foreground(self, component): pass

    def dump(self):
        nodes = self.dumps[min(self.index, len(self.dumps) - 1)]
        self.index += 1
        return nodes

    def swipe_up(self, width, height): self.swipes += 1

    def shot(self, name, component, state, ok, extra=None, ignore_enabled=False):
        nodes = self.dumps[min(self.index, len(self.dumps) - 1)]
        if not ok(nodes):
            raise cs.es.Fail("capture", f"{name}: predicate failed")
        self.shot_names.append(name)
        self.shots.append({"file": name})
        return nodes


T, B = "android.widget.TextView", "android.widget.Button"


def screen(rows, accept_enabled, hint, top=100):
    items = [(t, T, True, f"[10,{top + i * 100}][900,{top + i * 100 + 60}]") for i, t in enumerate(rows)]
    if hint:
        items.append((cs.HINT, T, True, "[10,1500][900,1560]"))
    items += [(cs.TEXT["reject"], B, True, "[10,1700][990,1800]"), (cs.TEXT["accept"], B, accept_enabled, "[10,1810][990,1910]")]
    return cs.ui_nodes(dump(*items))


class ApprovalDriverTests(unittest.TestCase):
    SEQ = list(cs.APPROVAL_SEQUENCE_ONE_COLUMN)

    def run_driver(self, dumps):
        driver = FakeDriver(dumps)
        with mock.patch.object(cs.time, "sleep"):
            driver.read_approval(cs.FIXTURE, "phone-200", "2.0")
        return driver

    def test_valid_200_percent_run_has_no_hint_until_its_scroll_position(self):
        dumps = [screen(self.SEQ[:3], False, False), screen(self.SEQ[:3], False, False), screen(self.SEQ[2:7], False, False),
                 screen(self.SEQ[6:], False, True), screen(self.SEQ[6:], True, False), screen(self.SEQ[6:], True, False),
                 screen(self.SEQ[6:], True, False)]
        driver = self.run_driver(dumps)
        self.assertEqual(driver.shot_names[0], "phone-200-approval-initial")
        self.assertIn("phone-200-approval-intermediate", driver.shot_names)
        self.assertEqual(driver.shot_names[-1], "phone-200-approval-final")
        self.assertGreaterEqual(driver.swipes, 2)

    def test_early_accept_still_fails_closed(self):
        with self.assertRaises(cs.es.Fail):
            self.run_driver([screen(self.SEQ[:3], False, False), screen(self.SEQ[:3], True, False)])

    def test_complete_rows_and_disabled_accept_with_no_hint_fails_closed(self):
        full = screen(self.SEQ, False, False)
        with self.assertRaises(cs.es.Fail):
            self.run_driver([screen(self.SEQ[:3], False, False)] + [full] * 10)

    def test_never_enabled_fails_closed(self):
        with self.assertRaises(cs.es.Fail):
            self.run_driver([screen(self.SEQ[:3], False, False)] * 3)


class NotClaimedTests(unittest.TestCase):
    def test_sharing_fixture_wording_matches_the_required_capture(self):
        text = " ".join(cs.NOT_CLAIMED).lower()
        self.assertNotIn("never captured", text)
        self.assertIn("presentation-only fixture", text)
        self.assertIn("no camera or microphone was opened or streamed", text)
        self.assertTrue(any("fixture-sharing-state" in n for n in cs.expected_shots("phone")))


class UiModeTests(unittest.TestCase):
    def test_reads_observed_mode_and_width(self):
        tv = cs.parse_ui_mode("config: mcc310 en-US ldltr sw540dp w960dp h540dp 213dpi television finger")
        self.assertEqual((tv["ui_mode_type"], tv["smallest_width_dp"]), (4, 540))
        self.assertTrue(cs.form_matches("tv", tv))
        tablet = cs.parse_ui_mode("config: sw800dp w1280dp h800dp xhdpi finger")
        self.assertTrue(cs.form_matches("tablet", tablet))
        self.assertFalse(cs.form_matches("phone", tablet))
        self.assertTrue(cs.form_matches("phone", cs.parse_ui_mode("sw411dp w411dp")))
        with self.assertRaises(cs.es.Fail):
            cs.parse_ui_mode("nothing")


class RuntimeProfileTests(unittest.TestCase):
    TV = "config: en-rUS-ldltr-sw540dp-w960dp-h540dp-large-long-notround-nowidecg-lowdr-land-television-notnight-xhdpi-finger"
    PHONE = "config: en-rUS-ldltr-sw411dp-w411dp-h866dp-normal-long-port-notnight-420dpi-finger"
    TABLET = "config: en-rUS-ldltr-sw800dp-w1280dp-h800dp-xlarge-land-notnight-xhdpi-finger"

    def test_literal_hosted_tv_config(self):
        literal = ("config: en-rUS-ldltr-sw540dp-w960dp-h540dp-large-long-notround-nowidecg-lowdr-land-television-night-"
                   "xhdpi-finger-keysexposed-qwerty-navexposed-dpad-1920x1080-v36")
        observed = cs.parse_ui_mode(literal)
        self.assertEqual((observed["ui_mode_type"], observed["smallest_width_dp"]), (4, 540))
        self.assertTrue(cs.form_matches("tv", observed))
        self.assertFalse(cs.form_matches("tablet", observed))
        self.assertFalse(cs.form_matches("phone", observed))

    def test_real_hyphen_configs(self):
        tv = cs.parse_ui_mode(self.TV)
        self.assertEqual((tv["ui_mode_type"], tv["smallest_width_dp"]), (4, 540))
        self.assertEqual(cs.parse_ui_mode(self.PHONE)["ui_mode_type"], 1)

    def test_every_form_rejects_the_other_profiles(self):
        seen = {"tv": cs.parse_ui_mode(self.TV), "phone": cs.parse_ui_mode(self.PHONE), "tablet": cs.parse_ui_mode(self.TABLET)}
        for form in seen:
            for other, observed in seen.items():
                self.assertEqual(cs.form_matches(form, observed), form == other, (form, other))

    def test_ambiguous_or_missing_config_fails(self):
        for text in ("sw411dp-sw600dp", "land-television", "television-desk-sw400dp"):
            with self.assertRaises(cs.es.Fail):
                cs.parse_ui_mode(text)

    def test_tv_word_inside_another_token_is_not_a_mode(self):
        self.assertEqual(cs.parse_ui_mode("sw400dp-notelevision")["ui_mode_type"], 1)

    def test_env_scrub_drops_inherited_adb_routes(self):
        with mock.patch.dict(os.environ, {"ADB_SERVER_SOCKET": "tcp:evil:1", "ANDROID_ADB_SERVER_PORT": "1",
                                          "ANDROID_SERIAL": "x", "KEEP": "1"}):
            env = cs.owned_env()
        self.assertEqual(env["ANDROID_ADB_SERVER_PORT"], str(cs.ADB_PORT))
        self.assertNotIn("ADB_SERVER_SOCKET", env)
        self.assertNotIn("ANDROID_SERIAL", env)
        self.assertEqual(env["KEEP"], "1")


class ServerTests(unittest.TestCase):
    def test_foreground_listener_uses_the_proven_aosp_form(self):
        cmd = cs.server_command(pathlib.Path("adb"))
        self.assertEqual(cmd, ["adb", "-L", f"tcp:localhost:{cs.ADB_PORT}", "nodaemon", "server"])
        self.assertNotIn("0.0.0.0", " ".join(cmd))
        self.assertNotEqual(cmd[-2:], ["server", "nodaemon"])

    def test_adbhost_and_socket_routes_are_scrubbed_and_server_pinned(self):
        with mock.patch.dict(os.environ, {"ADBHOST": "evil", "ADB_SERVER_SOCKET": "tcp:evil:1",
                                          "ANDROID_ADB_SERVER_ADDRESS": "evil"}):
            env = cs.owned_env()
        self.assertNotIn("ADBHOST", env)
        self.assertNotIn("ADB_SERVER_SOCKET", env)
        # the emulator notifies the adb server named by these two, which are the owned listener
        self.assertEqual((env["ANDROID_ADB_SERVER_PORT"], env["ANDROID_ADB_SERVER_ADDRESS"]),
                         (str(cs.ADB_PORT), cs.ADB_HOST))

    def test_client_calls_pin_numeric_host_and_port(self):
        device = cs.OwnedDevice(pathlib.Path("/sdk"))
        with mock.patch.object(cs.subprocess, "run") as run:
            run.return_value = mock.Mock(returncode=0, stdout=b"")
            device.raw("get-state")
        argv = run.call_args.args[0]
        self.assertEqual(argv[1:6], ["-H", "127.0.0.1", "-P", str(cs.ADB_PORT), "-s"])

    def test_reserved_listener_makes_the_run_refuse(self):
        import socket
        with socket.socket() as srv:
            srv.bind(("127.0.0.1", 0)); srv.listen(1)
            with mock.patch.object(cs, "ADB_PORT", srv.getsockname()[1]), \
                    mock.patch.object(cs, "CONSOLE_PORTS", (srv.getsockname()[1],)):
                self.assertFalse(all(cs.port_free(p) for p in (cs.ADB_PORT, *cs.CONSOLE_PORTS)))


class OwnershipTests(unittest.TestCase):
    def test_port_free_detects_a_listener(self):
        import socket
        with socket.socket() as srv:
            srv.bind(("127.0.0.1", 0)); srv.listen(1)
            self.assertFalse(cs.port_free(srv.getsockname()[1]))

    def test_terminate_only_touches_a_live_owned_process(self):
        done = mock.Mock(); done.poll.return_value = 0
        with mock.patch.object(cs.os, "killpg") as kill:
            cs.stop_owned(None, None)
            cs.stop_owned(done, done)
            kill.assert_not_called()
        live = mock.Mock(pid=4242); live.poll.return_value = None
        with mock.patch.object(cs.os, "killpg") as kill:
            cs.terminate_owned(live)
            kill.assert_called_once_with(4242, cs.signal.SIGTERM)

    def test_stop_never_uses_global_adb_commands(self):
        source = pathlib.Path(cs.__file__).read_text()
        self.assertNotIn('"emu", "kill"', source)
        self.assertNotIn('"kill-server"', source)


class RefusalTests(unittest.TestCase):
    def test_refuses_outside_ci_and_unknown_form(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(os.environ, {"GITHUB_ACTIONS": ""}), \
                mock.patch.object(cs.subprocess, "run") as spawned:
            self.assertEqual(cs.main(["phone", tmp]), 1)
            self.assertEqual(cs.main(["watch", tmp]), 1)
            self.assertEqual(cs.main(["phone"]), 2)
            spawned.assert_not_called()

    def test_attestation_requires_release_shot_and_hashes(self):
        with tempfile.TemporaryDirectory() as tmp:
            staged = pathlib.Path(tmp)
            record = {"form_factor": "phone", "screenshots": [{"file": "phone-denied.png", "sha256": "0"}]}
            with self.assertRaises(cs.es.Fail):
                cs.require_attested(record, staged)


if __name__ == "__main__":
    unittest.main()
