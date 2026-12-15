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

import yaml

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

    def test_fixture_activity_exists_only_in_debug_manifest(self):
        self.assertIn("FixtureShellActivity", (ROOT / "clients/androidtv/app/src/debug/AndroidManifest.xml").read_text())
        self.assertNotIn("Fixture", (ROOT / "clients/androidtv/app/src/main/AndroidManifest.xml").read_text())
        self.assertTrue(cs.SHELL.endswith(".link.ShellActivity"))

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
