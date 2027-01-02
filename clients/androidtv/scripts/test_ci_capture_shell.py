"""Tests for the pure checks and refusals of ci_capture_shell.py (#850). No SDK or emulator is used."""
from __future__ import annotations

import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import textwrap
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


class MoqSchedulingTests(unittest.TestCase):
    def test_only_applying_probe_label_queues_moq_in_an_isolated_group(self):
        workflow = (ROOT / ".github/workflows/android-tv-capture.yml").read_text()
        label_event = "github.event.action == 'labeled' && github.event.label.name == 'android-moq-probe'"
        triggers = re.search(r"(?m)^    types: \[([^\n]+)\]$", workflow)
        self.assertIsNotNone(triggers)
        self.assertIn("labeled", triggers[1].split(", "))
        self.assertNotIn("unlabeled", triggers[1].split(", "))
        moq = workflow.split("\n  moq-probe:\n", 1)[1].split("\n    steps:", 1)[0]
        self.assertIn("\n    if: github.event_name == 'pull_request' && " + label_event + "\n", moq)
        self.assertIn("${{ " + label_event + " && 'moq' || 'capture' }}", workflow.split("\npermissions:", 1)[0])
        capture = workflow.split("\n  capture:\n", 1)[1].split("\n    steps:", 1)[0]
        self.assertIn("!(" + label_event + ") &&", capture)


class MoqProbeProvenanceTests(unittest.TestCase):
    def test_all_three_revisions_must_match_before_setup(self):
        job = (ROOT / ".github/workflows/android-tv-capture.yml").read_text().split("\n  moq-probe:\n", 1)[1]
        before, step = job.split("      - name: Verify MoQ source revisions before toolchain setup\n", 1)
        self.assertIn("path: receiver-src", before)
        self.assertNotIn("wrapper-validation@", before)
        self.assertNotIn("cargo build", before)
        script = textwrap.dedent(step.split("\n      - ", 1)[0].split("        run: |\n", 1)[1])
        fixture = '''
git() {
  case "$*" in
    *probe-src*) echo probe ;;
    *receiver-src*) echo receiver ;;
    *) echo app ;;
  esac
}
'''
        pins = dict(HEAD_SHA="app", PROBE_SHA="probe", RECEIVER_SHA="receiver")
        for key in (None, *pins):
            with self.subTest(mismatch=key):
                env = dict(os.environ, GITHUB_WORKSPACE=str(ROOT), **pins)
                if key:
                    env[key] = "wrong"
                run = subprocess.run(["bash", "-c", fixture + script], env=env, capture_output=True, text=True, timeout=10)
                self.assertEqual(run.returncode, 1 if key else 0, run.stdout + run.stderr)

    def test_receiver_dependency_check_rejects_missing_libraries_and_ldd_failure(self):
        workflow = (ROOT / ".github/workflows/android-tv-capture.yml").read_text()
        check = workflow.split("          # Name any runtime soname", 1)[1].split("\n", 1)[1]
        script = textwrap.dedent(check.split("          # Only the receiver process", 1)[0])
        fixture = 'ldd() { printf "%s\\n" "$LDD_OUTPUT"; return "$LDD_STATUS"; }\n'
        for output, status, expected in (
            ("libavcodec.so => /fixture/libavcodec.so", "0", 0),
            ("libavcodec.so => not found", "0", 1),
            ("", "2", 1),
        ):
            with self.subTest(output=output, status=status):
                run = subprocess.run(
                    ["bash", "-euo", "pipefail", "-c", fixture + script],
                    env=dict(os.environ, FFMPEG_PREFIX="/fixture", LDD_OUTPUT=output, LDD_STATUS=status),
                    capture_output=True, text=True, timeout=10,
                )
                self.assertEqual(run.returncode, expected, run.stdout + run.stderr)

    def test_revision_mismatch_stops_probe_and_failure_retains_log(self):
        workflow = (ROOT / ".github/workflows/android-tv-capture.yml").read_text()
        step = workflow.split("      - name: boot, play and publish\n", 1)[1].split("\n      - ", 1)[0]
        script = textwrap.dedent(step.split("\n        run: |\n", 1)[1])
        fixture = '''
git() {
  case "$*" in
    *probe-src*) echo probe ;;
    *receiver-src*) echo receiver ;;
    *) echo app ;;
  esac
}
python3() {
  test "$#" -eq 4 && test "$4" = "$GITHUB_WORKSPACE/receiver-src/target/release/examples/moq_ingest_receiver" || return 8
  touch "$RUNNER_TEMP/probe-called"
  if [ "$FAIL_PROBE" = 1 ]; then return 9; fi
  mkdir -p "$RUNNER_TEMP/android-moq-probe/evidence"
}
'''
        for revision, fail, expected, seconds in (
            ("wrong", "0", 1, "120"), ("", "0", 1, "120"),
            ("receiver", "1", 9, "120"), ("receiver", "0", 0, "600"),
        ):
            with self.subTest(revision=revision, fail=fail, seconds=seconds), tempfile.TemporaryDirectory() as d:
                run = subprocess.run(
                    ["bash", "-eo", "pipefail", "-c", fixture + script], cwd=ROOT,
                    env=dict(os.environ, GITHUB_WORKSPACE=str(ROOT), RUNNER_TEMP=d,
                             HEAD_SHA="app", PROBE_SHA="probe", RECEIVER_SHA=revision, FAIL_PROBE=fail,
                             MOQ_BG_NET_LOSS_S=seconds),
                    capture_output=True, text=True, timeout=10,
                )
                self.assertEqual(run.returncode, expected, run.stdout + run.stderr)
                self.assertEqual((pathlib.Path(d) / "probe-called").exists(), expected != 1)
                out = pathlib.Path(d) / "android-moq-probe"
                log = out / "logs/source-revisions.txt"
                evidence = out / "evidence/source-revisions.txt"
                self.assertEqual(log.exists(), expected != 1)
                self.assertEqual(evidence.exists(), expected == 0)
                if log.exists():
                    self.assertIn(f"receiver={revision}\n", log.read_text())
                    self.assertRegex(log.read_text(), r"probe_patch_sha256=[0-9a-f]{64}\n")
                    self.assertIn(f"network_loss_seconds={seconds}\n", log.read_text())
                if evidence.exists():
                    self.assertEqual(log.read_bytes(), evidence.read_bytes())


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
                (cs.TEXT["reject"], "android.widget.Button", True, "[0,150][40,190]"),
                (cs.TEXT["ready"], "android.widget.TextView", True, "[0,140][9,149]")]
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

    def test_live_lab_in_dex_or_manifest_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            for marker in (b"LiveLabActivity", b"LiveLabInstaller", b"Lstudio/conspect/cast/tv/live/lab/X;"):
                for member in ("classes_dex", "AndroidManifest_xml"):
                    with self.assertRaises(cs.es.Fail):
                        cs.release_is_fixture_free(self.apk(tmp, **{member: b".." + marker + b".."}))

    def test_live_layout_fixture_is_refused_but_release_provider_is_allowed(self):
        with tempfile.TemporaryDirectory() as tmp:
            cs.release_is_fixture_free(self.apk(tmp, classes_dex=b"LiveLayoutOverrides LiveLayoutOverride"))
            for member in ("classes_dex", "classes2_dex", "AndroidManifest_xml"):
                with self.assertRaises(cs.es.Fail):
                    cs.release_is_fixture_free(self.apk(tmp, **{member: b"Lstudio/conspect/cast/tv/live/ui/LiveLayoutFixture;"}))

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
        self.assertEqual(strings["shell_accept_ready"], cs.TEXT["ready"])
        self.assertEqual(strings["shell_start_needs_camera"], cs.TEXT["needs_camera"])
        self.assertEqual(strings["shell_simulated_tag"], cs.TEXT["simulated_tag"])
        self.assertTrue(strings["shell_running_simulated"].startswith(cs.TEXT["simulated_prefix"]))
        self.assertEqual(strings["shell_source_unavailable"], cs.TEXT["unavailable"])
        self.assertEqual(strings["shell_no_sources"], cs.TEXT["no_sources"])
        self.assertEqual(strings["shell_start_confirm_sources"].replace("%1$s", "Camera"), cs.TEXT["start_sources_camera"])
        for key, name in (("shell_right_screen", cs.SCREENS), ("shell_right_camera", cs.CAMERA), ("shell_right_mic", cs.MIC)):
            self.assertEqual(strings[key], name.split(cs.TICK + " ")[1])
        self.assertEqual(strings["shell_label_approved_by"].upper(), "APPROVED BY")
        self.assertEqual(strings["shell_label_org"].upper(), "ORGANISATION")
        self.assertEqual(strings["shell_label_instance"].upper(), "INSTANCE")
        self.assertEqual(f'{strings["shell_label_start_to"].upper()} Studio A (fixture) ID: fx-a', cs.DESTINATION_CARD)
        self.assertEqual(strings["shell_label_may"].upper(), "THIS DEVICE MAY")

    def test_fixture_activity_exists_only_in_debug_manifest(self):
        self.assertIn("FixtureShellActivity", (ROOT / "clients/androidtv/app/src/debug/AndroidManifest.xml").read_text())
        self.assertNotIn("Fixture", (ROOT / "clients/androidtv/app/src/main/AndroidManifest.xml").read_text())
        self.assertTrue(cs.SHELL.endswith(".link.ShellActivity"))

    def test_live_lab_requires_privileged_shell_permission(self):
        from xml.etree import ElementTree

        manifest = ElementTree.parse(ROOT / "clients/androidtv/app/src/debug/AndroidManifest.xml")
        android = "{http://schemas.android.com/apk/res/android}"
        lab, = [activity for activity in manifest.findall("./application/activity")
                if activity.get(android + "name") == ".live.lab.LiveLabActivity"]
        self.assertEqual(lab.get(android + "permission"), "android.permission.DUMP")
        self.assertEqual(lab.get(android + "exported"), "true")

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
        self.assertNotIn("secrets.", yaml.safe_dump({
            **workflow, "jobs": {name: value for name, value in workflow["jobs"].items() if name != "moq-probe"},
        }))
        moq = workflow["jobs"]["moq-probe"]
        login = next(s for s in moq["steps"] if s.get("uses", "").startswith("docker/login-action@"))
        self.assertEqual(login["with"]["registry"], "ghcr.io")
        self.assertEqual(login["with"]["password"], "${{ secrets.GITHUB_TOKEN }}")
        self.assertEqual(text.count("secrets."), 1)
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
    def test_coverage_credits_only_exact_windows_and_never_guesses_gaps(self):
        exp = cs.expected_columns(False)[0]
        cov = cs.RowCoverage(False)
        cov.observe([exp[:4]])
        self.assertIn("not yet observed", cov.problem())
        cov.observe([exp[3:9]])
        cov.observe([exp[8:]])
        self.assertEqual(cov.problem(), "")
        self.assertEqual(cov.observed(), exp)

    def test_unknown_reordered_or_regrouped_rows_fail(self):
        exp = cs.expected_columns(False)[0]
        for view in ([exp[1], exp[0]], exp[:2] + ["extra"], [exp[4], exp[6]]):
            with self.assertRaises(cs.es.Fail):
                cs.RowCoverage(False).observe([view])

    def test_tv_real_hosted_dump_shape_has_no_false_gap(self):
        # Hosted run 49614033655: the TV left column showed title..organisation, then the default-off note directly,
        # because the right column holds the instances. All expected rows were present, in order.
        left, right = cs.expected_columns(True)
        cov = cs.RowCoverage(True)
        cov.observe([left[:6], right[:3]])
        self.assertIn("not yet observed", cov.problem())
        cov.observe([left[4:], right[2:]])
        self.assertEqual(cov.problem(), "")
        self.assertEqual(cov.observed(), left + right)

    def test_tv_early_accept_with_missing_rows_is_reported(self):
        left, right = cs.expected_columns(True)
        cov = cs.RowCoverage(True)
        cov.observe([left[:4], right[:3]])
        self.assertIn(left[-1][:20], cov.problem())
        self.assertIn(right[-1][:10], cov.problem())

    def test_ambiguous_repeated_rows_credit_only_what_every_placement_shares(self):
        exp = cs.expected_columns(False)[0]
        screens = exp.index(cs.norm(cs.SCREENS))
        cov = cs.RowCoverage(False)
        cov.observe([[cs.norm(cs.SCREENS)]])      # appears twice (instance A and B): ambiguous alone
        self.assertEqual(cov.covered[0], set())
        cov.observe([[cs.norm(cs.MAY), cs.norm(cs.SCREENS)]])
        self.assertEqual(cov.covered[0], set())   # the pair also repeats
        cov.observe([[cs.norm(cs.INSTANCE_A), cs.norm(cs.MAY), cs.norm(cs.SCREENS)]])
        self.assertTrue({screens - 2, screens - 1, screens} <= cov.covered[0])

    def test_body_texts_orders_top_to_bottom_and_skips_buttons(self):
        nodes = cs.ui_nodes(dump(("B", "android.widget.TextView", True, "[0,50][9,60]"),
                                 ("A", "android.widget.TextView", True, "[0,10][9,20]"),
                                 ("Accept", "android.widget.Button", True, "[0,90][9,99]")))
        self.assertEqual(cs.body_texts(nodes), ["A", "B"])

    def test_every_form_has_an_exact_shot_set(self):
        self.assertEqual(len(cs.expected_shots("phone")), 30)
        self.assertEqual(len(cs.expected_shots("tablet")), 25)
        self.assertEqual(len(cs.expected_shots("tv")), 37)
        self.assertEqual(len(cs.expected_shots("phone", True)), 33)
        self.assertEqual(len(cs.expected_shots("tv", True)), 41)
        self.assertTrue(all(any(k in n for n in cs.expected_shots("tv")) for k in ("focus-reject", "focus-accept", "will-share-to")))
        self.assertFalse(any("focus-" in n for n in cs.expected_shots("phone")))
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

    def shot(self, name, component, state, ok, extra=None, ignore_enabled=False, seek=False):
        nodes = self.dumps[min(self.index, len(self.dumps) - 1)]
        if not ok(nodes):
            raise cs.es.Fail("capture", f"{name}: predicate failed")
        self.shot_names.append(name)
        self.shots.append({"file": name, "sha256": f"sha-{len(self.shots)}-{self.index}"} | (extra or {}))
        return nodes


T, B = "android.widget.TextView", "android.widget.Button"


def screen(rows, accept_enabled, hint, top=100, ready=True):
    items = [(t, T, True, f"[10,{top + i * 100}][900,{top + i * 100 + 60}]") for i, t in enumerate(rows)]
    if hint:
        items.append((cs.HINT, T, True, "[10,1500][900,1560]"))
    if accept_enabled and ready:
        items.append((cs.TEXT["ready"], T, True, "[10,1600][900,1660]"))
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

    def test_accept_enabled_with_only_the_default_off_note_unobserved_fails_closed(self):
        # Hosted run 49632202047: every tracked row seen, Accept on, but the untracked default-off note never in a dump.
        without_note = self.SEQ[:-1]
        with self.assertRaises(cs.es.Fail) as ctx:
            self.run_driver([screen(self.SEQ[:3], False, False), screen(without_note[2:], True, False)])
        self.assertIn("stay off", str(ctx.exception))
        self.assertNotIn("ops@example", str(ctx.exception).split("last dump")[-1])

    def test_never_enabled_fails_closed(self):
        with self.assertRaises(cs.es.Fail):
            self.run_driver([screen(self.SEQ[:3], False, False)] * 3)


class SeekTests(unittest.TestCase):
    def driver(self, dumps):
        d = FakeDriver(dumps)
        d.wait = lambda component, ok, why: dumps[0]
        d.shot = cs.Driver.shot.__get__(d)
        return d

    def test_seek_scrolls_to_state_below_and_keeps_the_assertion(self):
        top = cs.ui_nodes(dump(("Linked", T, True, "[0,0][9,9]")))
        full = cs.ui_nodes(dump(("Linked", T, True, "[0,0][9,9]"), (cs.TEXT["denied"] + " x", T, True, "[0,5000][9,5050]")))
        d = self.driver([top, top, full])
        with mock.patch.object(cs.time, "sleep"):
            self.assertIs(d.seek(cs.FIXTURE, lambda n: cs.has_text(n, cs.TEXT["denied"]), "denied"), full)
        self.assertEqual(d.swipes, 2)

    def test_seek_fails_closed_when_the_state_never_appears(self):
        top = cs.ui_nodes(dump(("Linked", T, True, "[0,0][9,9]")))
        d = self.driver([top])
        with mock.patch.object(cs.time, "sleep"), self.assertRaises(cs.es.Fail):
            d.seek(cs.FIXTURE, lambda n: cs.has_text(n, cs.TEXT["denied"]), "denied")


class ViewportPredicateTests(unittest.TestCase):
    """The linked page is long: its title and a source's notice never share a viewport, so no predicate may demand both."""

    def region(self, *rows):
        return cs.ui_nodes(dump(*[(t, c, True, "[0,0][9,9]") for t, c in rows]))

    def test_denied_state_is_judged_in_its_own_viewport_with_the_pinned_bar(self):
        lower = self.region(("Blocked here. Clearing removes only x", T), ("Clear block", B), ("Forget this link", B))
        self.assertTrue(cs.linked_denied_ok(lower))              # no "Linked" title in this viewport
        self.assertFalse(cs.linked_top_ok(lower))                # and the top predicate does not pretend it is the top
        top = self.region(("Linked", T), ("Forget this link", B))
        self.assertTrue(cs.linked_top_ok(top))
        self.assertFalse(cs.linked_denied_ok(top))

    def test_mutually_exclusive_states_never_both_pass(self):
        denied = self.region(("Blocked here. x", T), ("Clear block", B), ("Forget this link", B))
        cleared = self.region(("Camera is off. It stays off.", T), ("Forget this link", B))
        self.assertTrue(cs.linked_denied_ok(denied) and not cs.linked_cleared_ok(denied))
        self.assertTrue(cs.linked_cleared_ok(cleared) and not cs.linked_denied_ok(cleared))
        unlinked = self.region(("Not linked", T))
        for check in (cs.linked_top_ok, cs.linked_denied_ok, cs.linked_cleared_ok, cs.sharing_fixture_ok):
            self.assertFalse(check(unlinked))
        self.assertTrue(cs.forgotten_ok(unlinked))
        dialog = self.region(("Blocked here. x", T), ("Clear block", B), ("Forget this link", B), ("Clear this block?", T))
        self.assertFalse(cs.linked_denied_ok(dialog))

    def test_metrics_name_only_known_vocabulary_and_never_free_text(self):
        nodes = cs.ui_nodes(dump(("Linked", T, True, "[0,10][9,20]"), ("SECRET-ops@example.test", T, True, "[0,30][9,40]"),
                                 ("Forget this link", B, True, "[0,50][9,60]"), ("Weird", B, True, "[0,70][9,80]")))
        out = cs.Driver.metrics(nodes)
        self.assertNotIn("SECRET", out)
        self.assertNotIn("Weird", out)
        self.assertIn("forget_button", out)
        self.assertIn("other", out)


class TvInitialTests(unittest.TestCase):
    """The TV approval has a fixed header and pinned actions, so both are in the first dump."""

    def view(self, rows=("Approve this link?",), accept=False, focus=True, buttons=True):
        nodes = f'<node text="" class="android.widget.ScrollView" package="{APP}" focused="{"true" if focus else "false"}" enabled="true" bounds="[0,0][9,9]"/>'
        for i, row in enumerate(rows):
            nodes += f'<node text="{row}" class="android.widget.TextView" package="{APP}" enabled="true" bounds="[{0},{i}][9,{i + 1}]"/>'
        if buttons:
            for label, on in (("Reject", True), ("Accept", accept)):
                nodes += f'<node text="{label}" class="android.widget.Button" package="{APP}" enabled="{"true" if on else "false"}" bounds="[0,90][9,99]"/>'
        return cs.ui_nodes(f"<hierarchy>{nodes}</hierarchy>")

    def initial(self, expected=None, fits=False):
        driver = FakeDriver([self.view()], form="tv")
        captured = []
        driver.shot = lambda name, component, state, ok, extra=None, ignore_enabled=False, seek=False: (
            captured.append(ok), driver.shots.append({"file": name}), driver.dumps[0])[2]
        with mock.patch.object(cs.time, "sleep"), self.assertRaises(cs.es.Fail):
            driver.read_approval(cs.FIXTURE, "tv-100", "1.0", expected, may_fit_one_screen=fits)
        return captured[0]

    def test_initial_needs_title_pinned_actions_and_review_focus(self):
        ok = self.initial()
        self.assertTrue(ok(self.view()))
        self.assertFalse(ok(self.view(focus=False)))
        self.assertFalse(ok(self.view(buttons=False)))
        self.assertFalse(ok(self.view(rows=())))

    def test_accept_open_on_first_screen_is_refused_unless_that_dump_shows_every_row(self):
        self.assertFalse(self.initial()(self.view(accept=True)))
        expected = (("only row",), ())
        self.assertFalse(self.initial(expected)(self.view(("Approve this link?", "only row"), accept=True)))
        fits = self.initial(expected, fits=True)
        self.assertTrue(fits(self.view(("Approve this link?", "only row"), accept=True)))
        self.assertFalse(fits(self.view(("Approve this link?",), accept=True)))

    def test_final_needs_the_ready_label(self):
        check = cs.approval_ok(10, 100)
        self.assertFalse(check(self.view(accept=True)))
        self.assertTrue(check(self.view(("Approve this link?", cs.TEXT["ready"]), accept=True)))


class NewStateTests(unittest.TestCase):
    def nodes(self, *items, extra=""):
        return cs.ui_nodes(dump(*[(t, c, e, "[0,0][9,9]") for t, c, e in items]).replace("</hierarchy>", extra + "</hierarchy>"))

    def test_receive_only_has_no_sensor_control_or_start(self):
        base = [(cs.TEXT["no_sources"], T, True), ("Forget this link", B, True)]
        self.assertTrue(cs.receive_only_ok(self.nodes(*base)))
        self.assertFalse(cs.receive_only_ok(self.nodes(*base, ("Start", B, False))))
        self.assertFalse(cs.receive_only_ok(self.nodes(*base, ("Camera", "android.widget.Switch", True))))
        left, right = cs.RECEIVE_TV
        self.assertFalse(any("camera (send)" in r or "microphone (send)" in r for r in left + right))

    def test_unavailable_needs_both_sources_and_a_disabled_start(self):
        two = [(cs.TEXT["unavailable"], T, True)] * 2 + [(cs.TEXT["needs_camera"], T, True)]
        self.assertTrue(cs.unavailable_ok(self.nodes(*two, ("Start", B, False))))
        self.assertFalse(cs.unavailable_ok(self.nodes(*two, ("Start", B, True))))
        self.assertFalse(cs.unavailable_ok(self.nodes(two[0], two[2], ("Start", B, False))))

    def test_denied_start_must_be_disabled_with_its_reason_and_never_enabled(self):
        reason = (cs.TEXT["needs_camera"], T, True)
        self.assertTrue(cs.denied_start_blocked_ok(self.nodes(reason, ("Start", B, False))))
        self.assertFalse(cs.denied_start_blocked_ok(self.nodes(reason, ("Start", B, True))))   # enabled Start: refused
        self.assertFalse(cs.denied_start_blocked_ok(self.nodes(("Start", B, False))))          # no reason shown
        self.assertFalse(cs.denied_start_blocked_ok(self.nodes(reason)))                       # no Start at all
        self.assertFalse(cs.denied_start_blocked_ok(self.nodes(reason, ("Start", B, False), ("Start sharing?", T, True))))

    def test_camera_only_keeps_the_microphone_off(self):
        rows = [("Camera is chosen but not running. x", T, True), ("Microphone is off. x", T, True), ("Start", B, True)]
        self.assertTrue(cs.camera_only_ok(self.nodes(*rows)))
        self.assertFalse(cs.camera_only_ok(self.nodes(rows[0], ("Microphone is chosen but not running. x", T, True), rows[2])))

    def test_sharing_must_be_labelled_simulated_and_never_uses_live_copy(self):
        rows = [("Sharing Camera to Studio A (SIMULATED, no media)", T, True),
                ("SIMULATED (debug fixture): Camera is shown as sharing, but no media is captured or sent.", T, True), ("Stop", B, True)]
        self.assertTrue(cs.sharing_fixture_ok(self.nodes(*rows)))
        self.assertFalse(cs.sharing_fixture_ok(self.nodes(("Sharing Camera to Studio A", T, True), rows[2])))
        self.assertFalse(cs.sharing_fixture_ok(self.nodes(*rows, ("Camera " + cs.TEXT["running"], T, True))))

    def dialog(self, cancel_focused, cancel_box="[0,0][40,9]", ok_box="[50,0][90,9]"):
        def b(i, box, focused):
            return f'<node text="x" resource-id="android:id/button{i}" class="android.widget.Button" package="{APP}" enabled="true" focused="{"true" if focused else "false"}" bounds="{box}"/>'
        return cs.ui_nodes(f"<hierarchy>{b(2, cancel_box, cancel_focused)}{b(1, ok_box, not cancel_focused)}</hierarchy>")

    def test_dialogs_need_cancel_first_and_on_tv_cancel_focused(self):
        self.assertTrue(cs.cancel_first(self.dialog(True), True))
        self.assertFalse(cs.cancel_first(self.dialog(False), True))
        self.assertTrue(cs.cancel_first(self.dialog(False), False))
        self.assertFalse(cs.cancel_first(self.dialog(True, "[50,0][90,9]", "[0,0][40,9]"), True))


class ScrollGeometryTests(unittest.TestCase):
    def nodes(self, scroll_box="[0,100][1080,1500]"):
        return cs.ui_nodes(
            f'<hierarchy><node text="" class="android.widget.ScrollView" package="{APP}" scrollable="true" enabled="true" bounds="{scroll_box}"/>'
            f'<node text="Reject" class="android.widget.Button" package="{APP}" enabled="true" bounds="[0,1600][1080,1800]"/>'
            f'<node text="Accept" class="android.widget.Button" package="{APP}" enabled="false" bounds="[0,1810][1080,2010]"/></hierarchy>')

    def test_swipe_stays_inside_the_scrollable_body_not_the_footer(self):
        # Hosted run 49638542673: at 200% the stacked actions fill the lower screen; the old swipe began at 70% of the
        # screen height (1680 of 2400), on the footer, so the body never scrolled.
        area = cs.scroll_area(self.nodes(), 1080, 2400)
        self.assertEqual(area, (0, 100, 1080, 1500))
        x, y1, _, y2 = cs.swipe_points(area)
        self.assertTrue(100 < y2 < y1 < 1500)
        self.assertLess(y1, 1600)  # never on Reject/Accept
        up = cs.swipe_points(area, up=False)
        self.assertGreater(up[3], up[1])

    def test_swipe_covers_at_most_half_the_viewport_so_screens_overlap(self):
        _, y1, _, y2 = cs.swipe_points((0, 0, 1000, 1000))
        self.assertLessEqual(y1 - y2, 500)

    def test_falls_back_to_the_screen_without_a_scrollable(self):
        self.assertEqual(cs.scroll_area(cs.ui_nodes(dump(("x", T, True, "[0,0][9,9]"))), 1080, 2400), (0, 0, 1080, 2400))

    def test_swipe_uses_the_last_dump_bounds(self):
        driver = cs.Driver(mock.Mock(), pathlib.Path("."), "phone")
        driver.last_nodes = self.nodes()
        driver.swipe_up(1080, 2400)
        args = driver.device.shell.call_args.args
        self.assertEqual(args[0], "input")
        self.assertLess(int(args[3]), 1500)
        self.assertEqual(args[-1], str(cs.SWIPE_MS))


class StuckScrollTests(unittest.TestCase):
    def test_a_scroll_that_never_moves_is_reported_with_sanitized_progress(self):
        SEQ = list(cs.APPROVAL_SEQUENCE_ONE_COLUMN)
        same = screen(SEQ[:3], False, False)
        driver = FakeDriver([same] * 12)
        with mock.patch.object(cs.time, "sleep"), self.assertRaises(cs.es.Fail) as ctx:
            driver.read_approval(cs.FIXTURE, "phone-200", "2.0")
        message = str(ctx.exception)
        self.assertIn("no progress", message)
        self.assertIn("coverage", message)
        self.assertNotIn("ops@example", message)

    def test_tv_intermediate_needs_pinned_disabled_accept_and_review_focus(self):
        check = cs.intermediate_ok(True)
        def panel(focus, accept):
            return cs.ui_nodes(
                f'<hierarchy><node text="" class="android.widget.ScrollView" package="{APP}" focused="{focus}" enabled="true" bounds="[0,0][9,9]"/>'
                f'<node text="Accept" class="android.widget.Button" package="{APP}" enabled="{accept}" bounds="[0,0][9,9]"/></hierarchy>')
        self.assertTrue(check(panel("true", "false")))
        self.assertFalse(check(panel("true", "true")))
        self.assertFalse(check(panel("false", "false")))


class TvFocusPathTests(unittest.TestCase):
    """Hosted run 49641909475: the reading loop's own Down presses had already handed focus from Review to Reject, so the
    old walk (which pressed Down again, consumed by Reject) never saw a change and failed."""

    def view(self, focused):
        def btn(label):
            return (f'<node text="{label}" class="android.widget.Button" package="{APP}" enabled="true" '
                    f'focused="{"true" if focused == label else "false"}" bounds="[0,900][9,1000]"/>')
        panel = f'<node text="" class="android.widget.ScrollView" package="{APP}" focused="{"true" if focused == "panel" else "false"}" enabled="true" bounds="[0,0][9,9]"/>'
        return cs.ui_nodes(f"<hierarchy>{panel}{btn('Reject')}{btn('Accept')}</hierarchy>")

    def run_path(self, dumps):
        driver = FakeDriver(dumps, form="tv")
        keys = []
        driver.device.shell = lambda *a, **k: keys.append(a[-1]) if a[:2] == ("input", "keyevent") else ""
        driver.shot = lambda name, component, state, ok, extra=None, **kw: driver.shot_names.append((name, extra))
        with mock.patch.object(cs.time, "sleep"):
            driver.tv_focus_path(cs.FIXTURE, "tv-100", "s ")
        return driver, keys

    def test_focus_already_on_reject_sends_no_extra_down(self):
        driver, keys = self.run_path([self.view("Reject")] * 3)
        self.assertEqual(keys, ["KEYCODE_DPAD_RIGHT"])
        self.assertEqual(driver.shot_names[0][1]["reach_reject_key_count"], 0)
        self.assertNotIn("keys_sent_to_reach_reject", driver.shot_names[0][1])

    def test_review_panel_needs_real_down_presses_until_reject(self):
        driver, keys = self.run_path([self.view("panel"), self.view("panel"), self.view("Reject"), self.view("Reject")])
        self.assertEqual(keys[0], "KEYCODE_DPAD_DOWN")
        self.assertEqual(keys[-1], "KEYCODE_DPAD_RIGHT")
        self.assertNotIn("KEYCODE_DPAD_CENTER", keys)
        self.assertNotIn("KEYCODE_ENTER", keys)

    def test_never_reaching_reject_fails_with_sanitized_trail(self):
        with self.assertRaises(cs.es.Fail) as ctx:
            self.run_path([self.view("panel")])
        self.assertIn("trail", str(ctx.exception))


AREA = (0, 308, 1920, 769)  # hosted TV run 49734250859: 461px scroller, density 320 (fade 56px + slack)
MARGIN = 62


def tv_document():
    """Rows of the TV approval in content coordinates: (text, left, top, height), stacked like the app lays them out."""
    rows = [("Read every line. Accept stays off until all of it has been shown.", 96, 20, 50),
            ("APPROVED BY", 140, 90, 34), ("ops@example.test", 140, 124, 48),
            ("ORGANISATION", 1000, 90, 34), ("Example Org (fixture)", 1000, 124, 48),
            ("INSTANCE", 140, 188, 34), (cs.INSTANCE_A, 140, 222, 92),
            (cs.MAY, 1000, 188, 34), (cs.SCREENS, 1000, 222, 80), (cs.CAMERA, 1000, 302, 80), (cs.MIC, 1000, 382, 80),
            ("INSTANCE", 140, 480, 34), (cs.INSTANCE_B, 140, 514, 92), (cs.MAY, 1000, 480, 34), (cs.SCREENS, 1000, 514, 52),
            (cs.APPROVAL_NOTE, 96, 620, 60)]
    return rows


def tv_view(offset, accept=False, ready=False, rows=None):
    """One dump at a scroll offset: rows are clipped to the scroller exactly as uiautomator reports them."""
    items = []
    for text, left, top, height in rows or tv_document():
        y0, y1 = AREA[1] + top - offset, AREA[1] + top - offset + height
        if y1 > AREA[1] and y0 < AREA[3]:
            items.append((text, T, True, f"[{left},{max(y0, AREA[1])}][{left + 700},{min(y1, AREA[3])}]"))
    items += [("Approve this link?", T, True, "[96,200][900,260]"), ("Reject", B, True, "[96,900][900,980]"),
              ("Accept", B, accept, "[1000,900][1800,980]")]
    items.append((cs.TEXT["ready"], T, True, "[96,800][900,850]") if ready else (cs.HINT, T, True, "[96,800][900,850]"))
    xml = dump(*items).replace("</hierarchy>", f'<node text="" class="android.widget.ScrollView" package="{APP}" scrollable="true" '
                               f'focused="true" enabled="true" bounds="[0,{AREA[1]}][1920,{AREA[3]}]"/></hierarchy>')
    return cs.ui_nodes(xml)


class RightsAcrossFramesTests(unittest.TestCase):
    def prove(self, offsets, rows=None):
        tracker, proven, per_frame = cs.ScrollTracker(), set(), []
        for offset in offsets:
            nodes = tv_view(offset, rows=rows)
            tracker.observe(nodes, AREA)
            seen = set(cs.rights_visible(nodes, True, tracker, AREA, MARGIN))
            per_frame.append(seen)
            proven |= seen
        return proven, per_frame, tracker

    def test_half_viewport_steps_prove_every_row_without_one_frame_holding_the_group(self):
        proven, per_frame, tracker = self.prove([0, 230])
        self.assertEqual(proven, set(cs.TV_RIGHTS_KEYS))
        self.assertFalse(any(len(f) == len(cs.TV_RIGHTS_KEYS) for f in per_frame))
        self.assertEqual(tracker.offset, 230)

    def test_clipped_or_faded_rows_are_never_proven(self):
        _, per_frame, _ = self.prove([0])
        self.assertNotIn("mic", per_frame[0])  # cut by the scroller's bottom edge at offset 0
        self.assertEqual(per_frame[0], set(cs.TV_RIGHTS_KEYS) - {"mic"})

    def test_another_instances_rows_are_never_taken_for_a(self):
        rows = [r for r in tv_document() if r[0] != cs.CAMERA]
        proven, _, _ = self.prove([0, 230], rows)
        self.assertEqual(proven & {"camera", "mic"}, set())
        no_id = [r for r in tv_document() if r[0] != cs.INSTANCE_A]
        self.assertEqual(self.prove([0, 230], no_id)[0], set())

    def test_a_single_visible_copy_of_a_repeated_right_never_anchors(self):
        # Seen in simulation: A's "Show screens" scrolled off while B's appeared, giving a false shift.
        tracker = cs.ScrollTracker()
        tracker.observe(tv_view(0), AREA)
        self.assertEqual(tracker.observe(tv_view(230), AREA), 230)

    def test_lost_continuity_fails_closed(self):
        tracker = cs.ScrollTracker()
        tracker.observe(tv_view(0), AREA)
        with self.assertRaises(cs.es.Fail):
            tracker.observe(tv_view(600), AREA)  # nothing shared with what was placed

    def test_the_read_loop_captures_distinct_frames_over_the_remote_path(self):
        views = [tv_view(0), tv_view(0), tv_view(230), tv_view(230, True, True), tv_view(230, True, True), tv_view(230, True, True)]
        driver = FakeDriver(views, form="tv")
        driver.size = lambda: (1920, 1080)
        driver.margin = lambda: MARGIN
        driver.tv_focus_path = lambda *a: None
        with mock.patch.object(cs.time, "sleep"):
            driver.read_approval(cs.FIXTURE, "tv-100", "1.0", rights_frame=True)
        shots = {s["file"] + ".png": s for s in driver.shots}
        for s in driver.shots:
            if "rights_rows_proven_in" in s:
                s["rights_rows_proven_in"] = {k: v + ".png" for k, v in s["rights_rows_proven_in"].items()}
        final = shots["tv-100-approval-final.png"] | {"file": "tv-100-approval-final.png"}
        for shot in shots.values():
            self.assertEqual(cs.empty_paths(shot, "shot"), [])
            if "rights_frame" in shot:
                cs.require_rights_frame(shot["rights_frame"], "f")
        cs.require_final("tv", "100", final, shots)
        frames = [n for n in driver.shot_names if cs.RIGHTS_SHOT in n]
        self.assertGreaterEqual(len(frames), 1)
        self.assertEqual(len({sh["sha256"] for sh in driver.shots}), len(driver.shots))
        self.assertEqual(driver.swipes, 0)  # D-pad only on TV
        keys = [c.args[-1] for c in driver.device.shell.call_args_list if c.args[:2] == ("input", "keyevent")]
        self.assertEqual(set(keys), {"KEYCODE_DPAD_DOWN"})

    def test_a_row_never_shown_whole_fails_with_geometry_only(self):
        rows = [(t, l, top, 400 if t == cs.MIC else h) for t, l, top, h in tv_document()]  # cannot fit the usable 337px
        driver = FakeDriver([tv_view(0, rows=rows), tv_view(230, True, True, rows=rows), tv_view(230, True, True, rows=rows)], form="tv")
        driver.size = lambda: (1920, 1080)
        driver.margin = lambda: MARGIN
        with mock.patch.object(cs.time, "sleep"), self.assertRaises(cs.es.Fail) as ctx:
            driver.read_approval(cs.FIXTURE, "tv-100", "1.0", rights_frame=True)
        self.assertNotIn("ops@example", str(ctx.exception))

    def test_phone_needs_the_whole_microphone_row(self):
        def mic(top, bottom):
            return cs.ui_nodes(dump((cs.MIC, T, True, f"[10,{top}][400,{bottom}]")))
        area = (0, 100, 1000, 900)
        self.assertIn("mic", cs.rights_visible(mic(400, 460), False, cs.ScrollTracker(), area, 40))
        for top, bottom in ((120, 180), (850, 900), (850, 950)):
            self.assertEqual(cs.rights_visible(mic(top, bottom), False, cs.ScrollTracker(), area, 40), {})

    def test_numbered_rights_frames_are_accepted_as_optional(self):
        got = cs.expected_shots("tv")
        at = got.index("tv-100-approval-final.png")
        got[at:at] = ["tv-100-rights-frame.png", "tv-100-rights-frame-2.png"]
        self.assertTrue(cs.any_optional_subset("tv", got))

    def test_margin_follows_density(self):
        driver = cs.Driver(mock.Mock(), pathlib.Path("."), "tv")
        driver.device.shell.return_value = "Physical density: 320"
        self.assertEqual(driver.margin(), MARGIN)


class DistinctIntermediateTests(unittest.TestCase):
    SEQ = list(cs.APPROVAL_SEQUENCE_ONE_COLUMN)

    def test_intermediate_is_taken_at_a_new_scroll_position_with_distinct_pixels(self):
        driver = FakeDriver([screen(self.SEQ[:3], False, False), screen(self.SEQ[:3], False, False), screen(self.SEQ[2:7], False, False),
                             screen(self.SEQ[6:], False, True), screen(self.SEQ[6:], True, False), screen(self.SEQ[6:], True, False),
                             screen(self.SEQ[6:], True, False)])
        with mock.patch.object(cs.time, "sleep"):
            driver.read_approval(cs.FIXTURE, "phone-200", "2.0")
        names = driver.shot_names
        self.assertEqual(names[0], "phone-200-approval-initial")
        self.assertEqual(names.count("phone-200-approval-intermediate"), 1)
        self.assertEqual(len({s["sha256"] for s in driver.shots}), len(driver.shots))

    def test_byte_identical_intermediate_fails_closed(self):
        driver = FakeDriver([screen(self.SEQ[:3], False, False), screen(self.SEQ[:3], False, False, top=300),
                             screen(self.SEQ[2:7], False, False), screen(self.SEQ[6:], True, False), screen(self.SEQ[6:], True, False),
                             screen(self.SEQ[6:], True, False)])
        real = driver.shot

        def same_pixels(name, *a, **k):
            result = real(name, *a, **k)
            driver.shots[-1]["sha256"] = "identical"
            return result
        driver.shot = same_pixels
        with mock.patch.object(cs.time, "sleep"), self.assertRaises(cs.es.Fail) as ctx:
            driver.read_approval(cs.FIXTURE, "phone-200", "2.0")
        self.assertIn("byte-identical", str(ctx.exception))


class AcceptProofDriverTests(unittest.TestCase):
    def view(self, focus, accept=True, linked=False):
        def btn(label, enabled=True):
            return (f'<node text="{label}" class="android.widget.Button" package="{APP}" enabled="{str(enabled).lower()}" '
                    f'focused="{"true" if focus == label else "false"}" bounds="[0,900][9,1000]"/>')
        body = (f'<node text="Linked" class="android.widget.TextView" package="{APP}" enabled="true" bounds="[0,0][9,9]"/>' if linked else
                f'<node text="Approve this link?" class="android.widget.TextView" package="{APP}" enabled="true" bounds="[0,0][9,9]"/>')
        return cs.ui_nodes(f"<hierarchy>{body}{btn('Reject')}{btn('Accept', accept)}</hierarchy>")

    def run_proof(self, dumps):
        driver = FakeDriver(dumps, form="tv")
        driver.size = lambda: (1920, 1080)
        calls = []
        driver.device.shell = lambda *a, **k: calls.append(a) or ""
        driver.shot = lambda name, component, state, ok, extra=None, **kw: (driver.shot_names.append(name), driver.shots.append(
            {"file": name, "state": state} | (extra or {})), driver.dumps[min(driver.index, len(driver.dumps) - 1)])[2]
        with mock.patch.object(cs.time, "sleep") as slept, mock.patch.object(cs.time, "monotonic", side_effect=iter(range(0, 1000, 1))):
            driver.tv_accept_proof(cs.FIXTURE, "tv-accept")
        return driver, calls, slept

    def good(self):
        return [self.view("Accept"), self.view("Reject"), self.view("Accept"), self.view("Accept"), self.view("Accept"),
                self.view("Accept"), self.view("Accept"), self.view("Accept"), self.view("Accept")]

    def test_only_key_events_in_the_documented_order_and_never_a_tap(self):
        driver, calls, slept = self.run_proof(self.good())
        commands = [a[2:] for a in calls if a[:2] == ("input", "keyevent")]
        self.assertEqual(commands, [("KEYCODE_DPAD_LEFT",), ("KEYCODE_DPAD_RIGHT", "KEYCODE_DPAD_CENTER"),
                                    ("--longpress", "KEYCODE_DPAD_CENTER"), ("KEYCODE_DPAD_CENTER",)])
        self.assertFalse([a for a in calls if a[:2] == ("input", "tap") or a[:2] == ("input", "swipe")])
        self.assertEqual(driver.shot_names, ["tv-accept-after-right-center", "tv-accept-after-longpress-center", "tv-accept-after-center"])
        self.assertGreaterEqual([c.args[0] for c in slept.call_args_list].count(cs.ACCEPT_WAIT_S), 2)
        record = driver.shots[-1]["accept_observations"]
        self.assertEqual([c["command"] for c in record["cases"]], list(cs.ACCEPT_COMMANDS))
        self.assertEqual(record["unknown"], list(cs.ACCEPT_UNKNOWN))
        claims = json.dumps(driver.shots).lower()
        for word in ("ignored", "under 1", "over 1 s", "down, repeat", "by construction"):
            self.assertNotIn(word, claims)

    def test_an_early_press_that_accepts_fails_closed(self):
        dumps = self.good()
        dumps[2] = self.view("Accept", linked=True)  # the early press linked the fixture
        with self.assertRaises(cs.es.Fail) as ctx:
            self.run_proof(dumps)
        self.assertIn("after RIGHT CENTER", str(ctx.exception))

    def test_a_held_press_that_accepts_fails_closed(self):
        dumps = self.good()
        for i in range(3, len(dumps)):
            dumps[i] = self.view("Accept", linked=True)
        with self.assertRaises(cs.es.Fail) as ctx:
            self.run_proof(dumps)
        self.assertIn("after --longpress CENTER", str(ctx.exception))

    def test_focus_not_on_accept_or_accept_disabled_at_the_start_fails(self):
        for first in (self.view("Reject"), self.view("Accept", accept=False)):
            with self.assertRaises(cs.es.Fail):
                self.run_proof([first])
        with self.assertRaises(cs.es.Fail):  # Left did not reach Reject
            self.run_proof([self.view("Accept"), self.view("Accept")])


class DialogRemoteTests(unittest.TestCase):
    def dialog(self, focus):
        def b(i):
            return (f'<node text="x" resource-id="android:id/button{i}" class="android.widget.Button" package="{APP}" enabled="true" '
                    f'focused="{"true" if focus == i else "false"}" bounds="[0,0][9,9]"/>')
        return cs.ui_nodes(f"<hierarchy>{b(2)}{b(1)}</hierarchy>")

    def answer(self, form, first, after, button):
        driver = FakeDriver([after], form=form)
        calls = []
        driver.device.shell = lambda *a, **k: calls.append(a) or ""
        driver.tap_id = lambda nodes, ident: calls.append(("tap", ident))
        with mock.patch.object(cs.time, "sleep"):
            return driver.answer_dialog(cs.FIXTURE, first, button), calls

    def test_tv_uses_only_the_remote(self):
        got, calls = self.answer("tv", self.dialog(2), self.dialog(1), "android:id/button1")
        self.assertEqual([c[-1] for c in calls], ["KEYCODE_DPAD_RIGHT", "KEYCODE_DPAD_CENTER"])
        self.assertEqual(got["dialog_remote"]["answered"], "button1")
        _, calls = self.answer("tv", self.dialog(2), self.dialog(2), "android:id/button2")
        self.assertEqual([c[-1] for c in calls], ["KEYCODE_DPAD_CENTER"])

    def test_tv_never_presses_ok_on_the_wrong_focus(self):
        for first, after, button in ((self.dialog(1), self.dialog(1), "android:id/button2"),
                                     (self.dialog(2), self.dialog(2), "android:id/button1")):
            driver = FakeDriver([after], form="tv")
            calls = []
            driver.device.shell = lambda *a, **k: calls.append(a) or ""
            with mock.patch.object(cs.time, "sleep"), self.assertRaises(cs.es.Fail):
                driver.answer_dialog(cs.FIXTURE, first, button)
            self.assertNotIn(("input", "keyevent", "KEYCODE_DPAD_CENTER"), calls)

    def test_handheld_still_taps(self):
        got, calls = self.answer("phone", self.dialog(None), self.dialog(None), "android:id/button2")
        self.assertEqual((got, calls), ({}, [("tap", "android:id/button2")]))


def input_event(seq, key, action, focus, at, bracket, down_time):
    return {"seq": seq, "key": "KEYCODE_" + ("DPAD_CENTER" if key == "CENTER" else key), "action": action, "repeat": 0,
            "canceled": False, "focus": focus, "down_time_ms": down_time, "device_id": -1, "focus_from_ms": bracket[0],
            "focus_by_ms": bracket[1], "before_ms": at, "after_ms": at + 1}


def input_case(name, status=None):
    outcome, wanted = cs.INPUT_CASES[name]
    events, pressed = [], {}
    for i, (key, action, focus) in enumerate(wanted):
        at = (20 if name == "early" else 2000) + 10 * i
        bracket = (21, 22) if name == "early" else (100, 101)
        if name == "held_before_focus":
            at, bracket = (50, (-1, -1)) if i == 0 else (60, (-1, -1)) if i == 1 else (2000, (100, 101))
        if name == "focus_loss" and i == 3:
            at, bracket = 2500, (2300, 2301)
        if name == "early" and i == 0:
            bracket = (-1, -1)
        if name == "early" and i:
            at = 30 + 10 * i
        if name == "back" and i:
            at += 500
        events.append(input_event(i, key, action, focus or "Accept", at, bracket, pressed.setdefault(key, at)))
    if name == "repeat":
        events[1]["repeat"] = 1
    if name == "cancel":
        events[-1]["canceled"] = True
    judged = events[-1] if name == "held_before_focus" else next(e for e in events if e["key"] == "KEYCODE_DPAD_CENTER")
    case = {"case": name, "status": status or ("observed" if name == "directional" else "pass"), "reason": "r",
            "outcome": outcome or "approval", "events": events,
            "dwell": {"at": "up" if name == "held_before_focus" else "down", "seq": judged["seq"],
                      "lower_ms": judged["before_ms"] - judged["focus_by_ms"],
                      "upper_ms": judged["after_ms"] - judged["focus_from_ms"]}}
    if name not in ("valid", "directional"):
        case["control"] = {"outcome": "linked", "events": [
            input_event(50, "CENTER", "down", "Accept", 9000, (7000, 7001), 9000),
            input_event(51, "CENTER", "up", "Accept", 9010, (7000, 7001), 9000)]}
    return case


def input_cases():
    return [input_case(name) for name in cs.INPUT_CASES]


class AcceptInputEvidenceTests(unittest.TestCase):
    def test_platform_back_release_after_leaving_accept(self):
        # API 36 TV run 50687608411: Back up alone canceled, both releases unfocused.
        def platform_back():
            case = input_case('back')
            case['events'][2].update(canceled=True, focus='none')
            case['events'][3].update(focus='none')
            return case

        cs.require_input_case(platform_back())
        for index, fields in [(0, dict(canceled=True)), (1, dict(canceled=True)),
                              (3, dict(canceled=True)), (2, dict(focus='Accept')),
                              (3, dict(focus='Accept')), (1, dict(focus_from_ms=99))]:
            case = platform_back()
            case['events'][index].update(fields)
            with self.assertRaises(cs.es.Fail):
                cs.require_input_case(case)
        for change in ('extra', 'device', 'linked', 'control'):
            case = platform_back()
            if change == 'extra':
                case['events'].append(dict(case['events'][-1], key='KEYCODE_ENTER', seq=4))
            elif change == 'device':
                for e in case['events'][1:3]:
                    e['device_id'] += 1
            elif change == 'linked':
                case['outcome'] = 'linked'
            else:
                del case['control']
            with self.assertRaises(cs.es.Fail):
                cs.require_input_case(case)

    def refused(self, name, change):
        case = input_case(name)
        change(case)
        with self.assertRaises(cs.es.Fail, msg=name):
            cs.require_input_case(case)

    def test_every_clean_case_passes_and_summarises_without_gaps(self):
        summary = cs.input_evidence(input_cases(), "a" * 64)
        self.assertEqual(summary["observed_only"], ["directional"])
        self.assertNotIn("unproven", summary)
        self.assertNotIn("directional", summary["passed"])

    def test_only_repeat_cancel_and_directional_may_be_unproven_and_are_never_passed(self):
        for name in cs.INPUT_CASES:
            case = input_case(name, "inconclusive")
            if name in cs.INPUT_MAY_BE_INCONCLUSIVE:
                cases = [case if c["case"] == name else c for c in input_cases()]
                summary = cs.input_evidence(cases, "a" * 64)
                self.assertIn(name, summary["unproven"])
                self.assertNotIn(name, summary["passed"])
            else:
                with self.assertRaises(cs.es.Fail):
                    cs.require_input_case(case)

    def test_a_pass_needs_delivered_events_flags_dwell_outcome_and_control(self):
        for name in cs.INPUT_CASES:
            self.refused(name, lambda c: c["events"].pop(0))
            self.refused(name, lambda c: c.__setitem__("status", "fail"))
        self.refused("repeat", lambda c: c["events"][1].__setitem__("repeat", 0))
        self.refused("cancel", lambda c: c["events"][-1].__setitem__("canceled", False))
        self.refused("focus_loss", lambda c: c["events"][-1].__setitem__("canceled", True))
        self.refused("second_key", lambda c: c["events"][0].__setitem__("repeat", 1))
        self.refused("held_before_focus", lambda c: c["events"][0].__setitem__("focus", "Accept"))
        self.refused("back", lambda c: c.__setitem__("outcome", "approval"))
        self.refused("focus_loss", lambda c: c.__setitem__("outcome", "linked"))
        self.refused("early", lambda c: c.pop("control"))
        self.refused("valid", lambda c: c.pop("dwell"))

    def test_published_bounds_cannot_replace_the_recorded_focus_bracket(self):
        down = lambda c: next(e for e in c["events"] if e["key"] == "KEYCODE_DPAD_CENTER")
        self.refused("valid", lambda c: c["dwell"].__setitem__("lower_ms", c["dwell"]["lower_ms"] + 1))
        self.refused("early", lambda c: c["dwell"].__setitem__("upper_ms", 1))
        self.refused("valid", lambda c: down(c).pop("focus_by_ms"))
        self.refused("valid", lambda c: down(c).__setitem__("focus_from_ms", -1))       # negative
        self.refused("valid", lambda c: down(c).__setitem__("focus_from_ms", 102))      # inverted
        self.refused("valid", lambda c: down(c).__setitem__("focus_by_ms", 5000))       # completes after dispatch
        self.refused("valid", lambda c: down(c).__setitem__("after_ms", 0))
        # A recorded bracket that does not establish the threshold, with a matching published number, is still refused.
        def late(c, bracket, lower, upper):
            for e in c["events"]:
                if e["key"] == "KEYCODE_DPAD_CENTER":
                    e["focus_from_ms"], e["focus_by_ms"] = bracket
            c["dwell"] |= {"lower_ms": lower, "upper_ms": upper}
        self.refused("valid", lambda c: late(c, (1500, 1501), 499, 501))

    def test_the_dwell_is_bound_to_the_exact_matched_event_and_press(self):
        self.refused("valid", lambda c: c["dwell"].__setitem__("seq", 1))              # the up, not the down
        self.refused("held_before_focus", lambda c: c["dwell"].__setitem__("at", "down"))
        for name in ("valid", "second_key", "repeat", "cancel", "held_before_focus", "focus_loss", "back"):
            self.refused(name, lambda c: c["events"][-1].__setitem__("down_time_ms", 1))  # another press's up
            self.refused(name, lambda c: c["events"][-1].__setitem__("device_id", 7))
        self.refused("valid", lambda c: c["events"][1].__setitem__("seq", 0))
        self.refused("valid", lambda c: c["events"].append(dict(c["events"][1], seq=9, before_ms=4000, after_ms=4001)))
        self.refused("second_key", lambda c: c["events"][-1].__setitem__("focus_by_ms", 102))  # focus moved mid-press
        self.refused("focus_loss", lambda c: c["events"][-1].update(focus_from_ms=100, focus_by_ms=101))
        self.refused("early", lambda c: c["events"][0].__setitem__("before_ms", 25))   # focus predates Right

    def test_back_must_be_delivered_and_outside_the_tv_key_chord(self):
        self.refused("back", lambda c: c["events"].pop(1))
        self.refused("back", lambda c: [e.__setitem__("down_time_ms", 2150) for e in c["events"] if e["key"] == "KEYCODE_BACK"])
        # What the chord produced on the emulator: no Back at all, and a cancelled OK up.
        self.refused("back", lambda c: c.update(outcome="approval", events=[c["events"][0], dict(c["events"][-1], canceled=True)]))

    def test_the_control_press_is_recomputed_from_its_own_events(self):
        control = lambda c: c["control"]["events"]
        self.refused("back", lambda c: c["control"].__setitem__("outcome", "pending"))
        self.refused("back", lambda c: control(c).pop())
        self.refused("back", lambda c: control(c)[0].__setitem__("focus", "Reject"))
        self.refused("back", lambda c: control(c)[0].__setitem__("focus_by_ms", -1))
        self.refused("back", lambda c: [e.update(focus_from_ms=8500, focus_by_ms=8501) for e in control(c)])
        self.refused("back", lambda c: control(c)[1].__setitem__("down_time_ms", 1))
        self.refused("back", lambda c: control(c)[0].__setitem__("seq", 0))

    def test_the_control_press_is_one_ordered_down_then_up_on_accept_after_the_case(self):
        control = lambda c: c["control"]["events"]
        def up_first(c):
            down, up = control(c)
            c["control"]["events"] = [dict(up, seq=50, before_ms=9000, after_ms=9001), dict(down, seq=51, before_ms=9010, after_ms=9011)]
        def before_case(c):  # the case's last event happens after the control press
            c["events"][-1].update(before_ms=20000, after_ms=20001)
        for name in ("early", "back", "second_key"):
            self.refused(name, up_first)
            self.refused(name, before_case)
            self.refused(name, lambda c: control(c)[1].__setitem__("focus", "Reject"))
            self.refused(name, lambda c: control(c)[1].update(focus_from_ms=8000, focus_by_ms=8001))  # another bracket
            self.refused(name, lambda c: control(c)[1].__setitem__("focus_by_ms", -1))
            self.refused(name, lambda c: control(c)[1].__setitem__("before_ms", 9000))               # overlaps the down
            self.refused(name, lambda c: control(c)[1].__setitem__("canceled", True))
            self.refused(name, lambda c: control(c)[0].__setitem__("repeat", 1))
            self.refused(name, lambda c: [e.__setitem__("down_time_ms", 1) for e in control(c)])     # pressed before the case
            self.refused(name, lambda c: control(c).insert(1, dict(control(c)[0], key="KEYCODE_ENTER", seq=50)))
            self.refused(name, lambda c: control(c).append(dict(control(c)[1], seq=52, key="KEYCODE_ENTER", before_ms=9020,
                                                                after_ms=9021)))

    def test_the_case_set_is_exact(self):
        for cases in (input_cases()[1:], input_cases() + [input_case("valid")]):
            with self.assertRaises(cs.es.Fail):
                cs.input_evidence(cases, "a" * 64)

    def test_instrument_output(self):
        def out(tests, extra="", code=-1):
            body = "".join(f"INSTRUMENTATION_STATUS: conspect_case={json.dumps(c)}\nINSTRUMENTATION_STATUS_CODE: 2\n"
                           for c in input_cases())
            return f"{body}{extra}INSTRUMENTATION_RESULT: stream=\nOK ({tests} tests)\nINSTRUMENTATION_CODE: {code}\n"
        self.assertEqual(cs.parse_input_cases(out(len(cs.INPUT_CASES))), input_cases())
        for bad in (out(2), out(9, "INSTRUMENTATION_STATUS_CODE: -2\n"), out(9, "FAILURES!!!\n"), out(9, code=0), ""):
            with self.assertRaises(cs.es.Fail):
                cs.parse_input_cases(bad)

    def test_smoke_selection_is_unchanged_and_every_case_has_one_test(self):
        self.assertEqual((cs.es.TEST_CLASS, cs.es.EXPECTED_TESTS), ("studio.conspect.cast.tv.TsExtractorInstrumentedTest", 2))
        source = (cs.es.ROOT / "app/src/androidTest/kotlin/studio/conspect/cast/tv/link/TvAcceptInputInstrumentedTest.kt").read_text()
        self.assertEqual(source.count("@Test fun"), len(cs.INPUT_CASES))
        for name in cs.INPUT_CASES:
            self.assertIn(f'"{name}"', source)


class ReleaseNavigationTests(unittest.TestCase):
    def setUp(self):
        self.entry = cs.ui_nodes(dump(("Not linked", T, True, "[0,5][50,20]"),
                                      (cs.TEXT["unconfigured"], T, True, "[0,90][50,110]"),
                                      ("Record ISO offline", B, True, "[0,30][100,70]")))
        self.setup = cs.ui_nodes(dump(("Camera", T, True, "[0,50][100,70]"),
                                      ("✓ Record ISO", B, True, "[0,80][100,110]"),
                                      ("Allow camera access", B, True, "[0,900][100,970]"),
                                      ("Recordings", B, True, "[100,10][200,40]")))
        self.library = cs.ui_nodes(dump(("Recordings", T, True, "[0,50][100,70]"),
                                        ("No recordings yet", T, True, "[0,80][100,110]")))

    def drive(self, form):
        drv = FakeDriver([], form)
        screens = iter([self.entry, self.setup, self.library, self.setup, self.entry])
        def shot(name, component, state, ok, **kwargs):
            nodes = next(screens)
            if not ok(nodes):
                raise cs.cc.fail(name)
            return nodes
        drv.shot = mock.Mock(side_effect=shot)
        cs.run_release_states(drv)
        return drv

    def test_only_entry_recordings_and_back_twice_on_handheld(self):
        camera, library = APP + '/.iso.ui.IsoActivity', APP + '/.iso.library.IsoLibraryActivity'
        for form in ('phone', 'tablet', 'tv'):
            drv = self.drive(form)
            components = [cs.SHELL] if form == 'tv' else [cs.SHELL, camera, library, camera, cs.SHELL]
            self.assertEqual([c.args[1] for c in drv.shot.call_args_list], components)
            self.assertEqual([c.args[0] + '.png' for c in drv.shot.call_args_list], cs.expected_shots(form)[:len(components)])
            self.assertEqual(drv.device.mock_calls, [] if form == 'tv' else [
                mock.call.shell('input', 'tap', '50', '50'), mock.call.shell('input', 'tap', '150', '25'),
                mock.call.shell('input', 'keyevent', 'KEYCODE_BACK'), mock.call.shell('input', 'keyevent', 'KEYCODE_BACK')])

    def test_refuse_wrong_or_unsafe_controls_and_nonempty_library(self):
        for nodes, i, change in ((self.entry, -1, {'enabled': False}), (self.setup, -1, {'class': T}),
                                 (self.setup, -1, {'box': (0, 0, 0, 0)}), (self.setup, 2, {'text': 'Preview camera'}),
                                 (self.library, -1, {'text': 'No recordings yet (sample)'})):
            with mock.patch.dict(nodes[i], change), self.assertRaises(cs.es.Fail):
                self.drive('phone')

    def test_a_moving_recordings_target_aborts_before_the_tap(self):
        drv = FakeDriver([])
        moved = self.setup[:-1] + [self.setup[-1] | {"box": (200, 10, 300, 40)}]
        drv.wait = mock.Mock(return_value=self.setup)
        drv.dump = mock.Mock(return_value=moved)
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(cs.cc, "screencap", return_value=b"png"), \
                mock.patch.object(cs.cc, "png_stats", return_value=(1000, 2000, cs.MIN_LIT_PIXELS)):
            drv.out = pathlib.Path(tmp)
            with self.assertRaisesRegex(cs.es.Fail, "control bounds"):
                cs.Driver.shot(drv, "phone-release-iso-setup", cs.ISO_SETUP, "setup", bool)


class FlowOrderTests(unittest.TestCase):
    """The driven flow must produce exactly the attested shot set, and never confirm a Start."""

    def test_reopened_long_review_must_show_disabled_accept_and_read_hint(self):
        check = cs.reopened_ok(100, 200)
        rows = [(cs.TEXT["approve_title"], "android.widget.TextView", True, "[0,0][9,9]"),
                (cs.TEXT["reject"], "android.widget.Button", True, "[0,150][40,190]"),
                (cs.HINT, "android.widget.TextView", True, "[0,140][9,149]"),
                (cs.TEXT["accept"], "android.widget.Button", False, "[50,150][90,190]")]
        self.assertTrue(check(cs.ui_nodes(dump(*rows))))
        for i in range(len(rows)):
            self.assertFalse(check(cs.ui_nodes(dump(*rows[:i], *rows[i + 1:]))))
        for enabled, bounds in ((True, rows[-1][3]), (False, "[50,150][90,250]")):
            self.assertFalse(check(cs.ui_nodes(dump(*rows[:-1], (*rows[-1][:2], enabled, bounds)))))
        self.assertFalse(check(cs.ui_nodes(dump(*rows, (cs.TEXT["ready"], "android.widget.TextView", True, "[0,140][9,149]")))))

    def test_reentry_is_required_after_back_without_relaunch(self):
        for form in ("phone", "tablet", "tv"):
            drv = mock.Mock(form=form)
            drv.size.return_value = (100, 200)
            with mock.patch.object(cs.cc, "set_font_scale"), mock.patch.object(cs, "button", return_value={}):
                cs.run_fixture_states(drv, form == "phone")
            for scale in (("100", "200") if form == "phone" else ("100",)):
                tag = f"{form}-{scale}"
                name = f"{tag}-reopened-unread"
                shots = cs.expected_shots(form)
                self.assertFalse(cs.any_optional_subset(form, [s for s in shots if s != name + ".png"]))
                i = next(i for i, c in enumerate(drv.method_calls) if c[0] == "shot" and c.args[0] == tag + "-after-back-pending")
                self.assertEqual([c[0] for c in drv.method_calls[i-1:i+5]], ["back", "shot", "tap", "shot", "back", "wait"])
                self.assertEqual(drv.method_calls[i+2].args[0], name)

    def test_each_form_drives_its_exact_shot_set_and_cancels_every_start(self):
        for form, large in (("phone", True), ("tablet", False), ("tv", False)):
            names, taps = ["release-unlinked"], []
            if form != "tv":
                names += ["release-iso-setup", "release-iso-empty-library", "release-iso-back-setup", "release-iso-back-unlinked"]
            drv = mock.Mock(form=form)
            drv.size.return_value = (1000, 2000)
            drv.shot.side_effect = lambda name, *a, **k: names.append(name.removeprefix(form + "-")) or []
            drv.tap_id.side_effect = lambda nodes, ident: taps.append((names[-1], ident))
            drv.answer_dialog.side_effect = lambda component, nodes, ident: taps.append((names[-1], ident)) or {}

            def read(component, tag, scale, expected=None, may_fit_one_screen=False, rights_frame=False):
                t = tag.removeprefix(form + "-")
                focus = [f"{t}-focus-reject", f"{t}-focus-accept"] if form == "tv" else []
                names.extend([f"{t}-approval-initial", f"{t}-approval-final", *focus])
            drv.read_approval.side_effect = read
            drv.tv_accept_proof.side_effect = lambda component, tag: names.extend(
                [f"{tag.removeprefix(form + '-')}-{n}" for n in ("after-right-center", "after-longpress-center", "after-center")])
            with mock.patch.object(cs.cc, "set_font_scale"), mock.patch.object(cs, "button", return_value={}):
                cs.run_fixture_states(drv, large)
            self.assertEqual([f"{form}-{n}.png" for n in names], cs.expected_shots(form), form)
            for shot, ident in taps:
                if "start-confirm" in shot:
                    self.assertEqual(ident, "android:id/button2", shot)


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


def full_record(form: str, staged: pathlib.Path) -> dict:
    """A complete, valid provenance record for `form`, with real files and hashes."""
    tv = form == "tv"
    names = cs.expected_shots(form)
    if form == "phone":
        names.insert(names.index("phone-200-approval-final.png"), "phone-200-rights-frame.png")
    if tv:
        names.insert(names.index("tv-100-approval-final.png"), "tv-100-rights-frame.png")
    shots = []
    for name in names:
        data = name.encode()
        (staged / name).write_bytes(data)
        component, state = cs.release_states(form).get(name, (cs.FIXTURE, "s"))
        shot = {"file": name, "state": state, "foreground": component, "width": 1000, "height": 2000,
                "lit_pixels": cs.MIN_LIT_PIXELS, "sha256": cs.hashlib.sha256(data).hexdigest(),
                "bars": {"first_content_top_px": 0, "last_content_bottom_px": 9, "screen_height_px": 2000, "note": "n"}}
        if "rights-frame" in name:
            keys = list(cs.rights_wanted(tv))
            shot["rights_frame"] = {"area": [0, 100, 1000, 900], "margin_px": 40, "scroll_offset_px": 0,
                                    "shows_whole": {k: [10, 200, 400, 260] for k in keys}, "newly_proven": keys}
        for suffix, command in zip(("right-center", "longpress-center", "center"), cs.ACCEPT_COMMANDS):
            if name == f"tv-accept-after-{suffix}.png":
                shot["accept_command"] = command
        if name == "tv-accept-after-center.png":
            approval, linked = cs.OBSERVED_APPROVAL, cs.OBSERVED_LINKED
            shot["accept_observations"] = {"unknown": list(cs.ACCEPT_UNKNOWN), "cases": [
                {"command": cs.ACCEPT_COMMANDS[0], "observed_after": approval},
                {"command": cs.ACCEPT_COMMANDS[1], "observed_after": approval, "host_wait_before_s": 4.1},
                {"command": cs.ACCEPT_COMMANDS[2], "observed_after": linked, "host_wait_before_s": 4.0}]}
        for dialog, (answered, keys) in cs.DIALOG_ANSWERS.items():
            if name == f"tv-{dialog}.png":
                shot["dialog_remote"] = {"answered": answered, "keys_sent": list(keys)}
        for tag in ("100", "200", "receive", "accept"):
            if name == f"{form}-{tag}-approval-final.png":
                expected = [[cs.norm(t) for t in c] for c in cs.RECEIVE_TV] if tag == "receive" else cs.expected_columns(tv)
                required = (tv and tag == "100") or (form == "phone" and tag == "200")
                shot |= {"accept_enabled_in_first_screenful": False, "read_steps": 0,
                         "rows_in_order": [r for c in expected for r in c],
                         "action_layout": "stacked" if form == "phone" else "side-by-side", "intermediate_shot": False,
                         "rights_frame_required": required, "controls_stable": True,
                         "font_scale": "2.0" if tag == "200" else "1.0", "focus_at_final": "none",
                         "accept_ready_label": True, "coverage_proof": cs.COVERAGE_PROOF}
                if tv:
                    shot["tv_instance_rows_aligned"] = False  # an observation: False is a value, not a gap
                if required:
                    shot["rights_rows_proven_in"] = {k: f"{form}-{tag}-rights-frame.png" for k in cs.rights_wanted(tv)}
            if name == f"{form}-{tag}-focus-reject.png":
                shot |= {"focus": "Reject", "reach_reject_key_count": 0, "focus_trail": [{"reject_in_view": False, "span": (0, 0)}]}
            if name == f"{form}-{tag}-focus-accept.png":
                shot |= {"focus": "Accept", "keys_sent": ["KEYCODE_DPAD_RIGHT"], "accept_pressed": False}
        shots.append(shot)
    observed = {"ui_mode_type": 4 if tv else 1, "smallest_width_dp": 800 if form == "tablet" else 411}
    extra = {"accept_input_instrumentation": cs.input_evidence(input_cases(), "b" * 64)} if form == "tv" else {}
    return extra | {"head_sha": "a" * 40, "run_url": "u", "form_factor": form, "observed_device": observed, "launcher": cs.launcher_evidence(form),
            "release_build": {"version_code": "1", "version_name": "0.1.0", "variant": "release", "debuggable": False, "target_sdk": 36,
                              "signer": cs.TEST_SIGNER, "play_build": False, "test_certificate_sha256": "1" * 64,
                              "unsigned_apk_sha256": "2" * 64, "signed_apk_sha256": "3" * 64,
                              "fixture_in_dex_or_manifest": False, "launcher_unlinked_shots": 1},
            "debug_build": {"variant": cs.DEBUG_VARIANT, "apk_sha256": "4" * 64, "target_sdk": 36},
            "system_image": {"a": "b"}, "emulator_revision": "1", "device": {"a": "b"}, "screenshots": shots,
            "not_claimed": ["x"]}


class TargetSdkTests(unittest.TestCase):
    def test_apk_target_not_compile_or_emulator_sdk(self):
        header = f"package: name='{cs.es.APP_ID}' versionCode='1' compileSdkVersion='37'\nsdkVersion:'23'\n"
        for target in (35, 36):
            self.assertEqual(cs.apk_target(header + f"targetSdkVersion:'{target}'\n"), target)
        for row in ("", "targetSdkVersion:'0'", "targetSdkVersion:'36x'", "targetSdkVersion:'VanillaIceCream'",
                    "targetSdkVersion:'35'\ntargetSdkVersion:'36'", "targetSdkVersion:'36'\ntargetSdkVersion:'x'"):
            with self.assertRaises(cs.es.Fail):
                cs.apk_target(header + row)
        with self.assertRaises(cs.es.Fail):
            cs.apk_target(header.replace(cs.es.APP_ID, "other.app") + "targetSdkVersion:'36'")

    def test_unified_mobile_floor_includes_tv(self):
        for form in ("phone", "tablet", "tv"):
            with mock.patch.object(pathlib.Path, "write_bytes"):
                record = full_record(form, pathlib.Path("unused"))
            shots = {s["file"]: s for s in record["screenshots"]}
            cs.require_builds(record, form, shots)
            for key in ("release_build", "debug_build"):
                record[key]["target_sdk"] = 35
            with self.assertRaises(cs.es.Fail, msg=form):
                cs.require_builds(record, form, shots)

    def test_both_variants_must_report_the_same_positive_target(self):
        with mock.patch.object(pathlib.Path, "write_bytes"):
            record = full_record("phone", pathlib.Path("unused"))
        shots = {s["file"]: s for s in record["screenshots"]}
        cs.require_builds(record, "phone", shots)
        for variant in ("release_build", "debug_build"):
            for target in (None, True, 35, 37, "36", 0):
                build = record[variant].copy()
                if target is None:
                    del build["target_sdk"]
                else:
                    build["target_sdk"] = target
                with self.assertRaises(cs.es.Fail):
                    cs.require_builds(record | {variant: build}, "phone", shots)


class AttestationTests(unittest.TestCase):
    def check(self, form, mutate=None):
        with tempfile.TemporaryDirectory() as tmp:
            staged = pathlib.Path(tmp)
            record = full_record(form, staged)
            if mutate:
                mutate(record, {s["file"]: s for s in record["screenshots"]}, staged)
            cs.require_attested(record, staged)

    def refused(self, form, mutate):
        with self.assertRaises(cs.es.Fail):
            self.check(form, mutate)

    def test_complete_records_pass_for_every_form_including_tv_receive_only(self):
        for form in ("phone", "tablet", "tv"):
            self.check(form)
        self.assertIn("tv-receive-approval-final.png", cs.expected_shots("tv"))

    def test_gaps_nested_inside_lists_are_refused(self):
        for value in (None, "", [], {}):
            with self.subTest(value=value):
                self.refused("tablet", lambda r, s, d: r["screenshots"][3].__setitem__("extra", value))
                self.refused("tablet", lambda r, s, d: r["screenshots"][3].__setitem__("extra", [{"x": value}]))
                self.refused("tablet", lambda r, s, d: r["not_claimed"].append(value))
        self.refused("tablet", lambda r, s, d: s["tablet-100-approval-final.png"].__setitem__("tv_instance_rows_aligned", None))

    def test_mandatory_per_shot_keys_types_files_and_hashes(self):
        for key in cs.SHOT_KEYS:
            self.refused("phone", lambda r, s, d: r["screenshots"][2].pop(key))
        for key, value in (("width", True), ("width", 0), ("sha256", "0" * 64), ("file", "../x.png"), ("lit_pixels", 0)):
            self.refused("phone", lambda r, s, d: r["screenshots"][2].__setitem__(key, value))
        self.refused("phone", lambda r, s, d: (d / "phone-denied.png").unlink())
        self.refused("phone", lambda r, s, d: (d / "phone-denied.png").write_bytes(b"other"))
        self.refused("phone", lambda r, s, d: r.__setitem__("screenshots", ["phone-denied.png"]))

    def test_every_final_approval_needs_its_evidence(self):
        for form, tag in (("phone", "100"), ("phone", "200"), ("tablet", "100"), ("tv", "100"), ("tv", "receive")):
            name = f"{form}-{tag}-approval-final.png"
            for key in cs.FINAL_KEYS:
                with self.subTest(name=name, key=key):
                    self.refused(form, lambda r, s, d: s[name].pop(key))
            self.refused(form, lambda r, s, d: s[name]["rows_in_order"].pop())

    def test_rights_references_must_name_an_image_that_proves_the_row(self):
        for form, name in (("phone", "phone-200-approval-final.png"), ("tv", "tv-100-approval-final.png")):
            self.refused(form, lambda r, s, d: s[name].pop("rights_rows_proven_in"))
            self.refused(form, lambda r, s, d: s[name]["rights_rows_proven_in"].pop("mic"))
            self.refused(form, lambda r, s, d: s[name]["rights_rows_proven_in"].__setitem__("mic", "missing.png"))
            self.refused(form, lambda r, s, d: s[name]["rights_rows_proven_in"].__setitem__("mic", f"{form}-release-unlinked.png"))
        frame = "tv-100-rights-frame.png"
        self.refused("tv", lambda r, s, d: s[frame]["rights_frame"]["shows_whole"].__setitem__("mic", [10, 880, 400, 900]))
        self.refused("tv", lambda r, s, d: s[frame]["rights_frame"].pop("margin_px"))
        self.refused("tv", lambda r, s, d: s[frame]["rights_frame"].__setitem__("overlap_with_previous_frame_px", 0))

    def test_contradictory_release_build_claims_are_refused(self):
        bad = (("fixture_in_dex_or_manifest", True), ("debuggable", True), ("play_build", True), ("variant", "debug"),
               ("signer", "Play app signing key"), ("launcher_unlinked_shots", 0), ("launcher_unlinked_shots", 2),
               ("signed_apk_sha256", "x"), ("signed_apk_sha256", "4" * 64))  # the last: the debug APK presented as release
        for form in ("phone", "tablet", "tv"):
            for key, value in bad:
                with self.subTest(form=form, key=key, value=value):
                    self.refused(form, lambda r, s, d: r["release_build"].__setitem__(key, value))
            for key in cs.RELEASE_KEYS:
                self.refused(form, lambda r, s, d: r["release_build"].pop(key))
            self.refused(form, lambda r, s, d: r["debug_build"].__setitem__("variant", "release"))

    def test_release_and_fixture_shots_cannot_swap_roles(self):
        for form in ("phone", "tablet", "tv"):
            release = f"{form}-release-unlinked.png"
            with self.subTest(form=form):
                self.refused(form, lambda r, s, d: s[release].__setitem__("foreground", cs.FIXTURE))
                self.refused(form, lambda r, s, d: s[release].__setitem__("state", "s"))
                self.refused(form, lambda r, s, d: s[f"{form}-denied.png"].__setitem__("foreground", cs.SHELL))
                self.refused(form, lambda r, s, d: s[f"{form}-denied.png"].__setitem__("state", cs.RELEASE_STATE))
                self.refused(form, lambda r, s, d: s[f"{form}-denied.png"].__setitem__("foreground", "other/.Activity"))

    def test_iso_images_need_their_exact_release_activity_state_and_hash(self):
        for form in ("phone", "tablet"):
            for name in cs.expected_shots(form)[1:5]:
                self.refused(form, lambda r, s, d: s[name].update(foreground=cs.FIXTURE))
                self.refused(form, lambda r, s, d: s[name].update(state=cs.RELEASE_STATE))
                self.refused(form, lambda r, s, d: (d / name).write_bytes(b"other"))
                self.refused(form, lambda r, s, d: r["screenshots"].remove(s[name]))

    def test_launcher_evidence_is_exact_per_form(self):
        self.assertEqual(cs.launcher_evidence("tv")["resolved_launcher_component"], cs.es.APP_ID + "/.MainActivity")
        self.assertEqual(cs.launcher_evidence("phone")["resolved_launcher_component"], cs.SHELL)
        self.refused("tv", lambda r, s, d: r.__setitem__("launcher", cs.launcher_evidence("phone")))
        self.refused("phone", lambda r, s, d: r["launcher"].__setitem__("explicit_start", "am start -n " + cs.FIXTURE))

    def test_signer_text_is_what_the_signer_records(self):
        source = pathlib.Path(cs.cc.__file__).read_text(encoding="utf-8")
        self.assertIn(f'"signer": "{cs.TEST_SIGNER}"', source)

    def test_accept_record_holds_only_commands_observations_and_explicit_unknowns(self):
        name = "tv-accept-after-center.png"
        rec = lambda s: s[name]["accept_observations"]
        self.refused("tv", lambda r, s, d: s[name].pop("accept_observations"))
        self.refused("tv", lambda r, s, d: rec(s)["cases"].reverse())
        self.refused("tv", lambda r, s, d: rec(s)["cases"].pop())
        self.refused("tv", lambda r, s, d: rec(s)["cases"][2].__setitem__("command", "input tap 1 1"))
        self.refused("tv", lambda r, s, d: rec(s)["cases"][0].__setitem__("observed_after", cs.OBSERVED_LINKED))
        self.refused("tv", lambda r, s, d: rec(s)["cases"][2].__setitem__("host_wait_before_s", 0.2))
        self.refused("tv", lambda r, s, d: rec(s)["unknown"].pop())
        self.refused("tv", lambda r, s, d: rec(s).__setitem__("delivered_repeat", True))        # no extra claims
        self.refused("tv", lambda r, s, d: rec(s)["cases"][0].__setitem__("dwell", "under 1 s"))
        self.refused("tv", lambda r, s, d: s["tv-accept-after-right-center.png"].pop("accept_command"))

    def test_the_tv_record_alone_carries_consistent_input_instrumentation(self):
        self.refused("tv", lambda r, s, d: r.pop("accept_input_instrumentation"))
        self.refused("phone", lambda r, s, d: r.__setitem__("accept_input_instrumentation", {}))
        self.refused("tv", lambda r, s, d: r["accept_input_instrumentation"]["passed"].append("directional"))
        self.refused("tv", lambda r, s, d: r["accept_input_instrumentation"]["cases"].pop())
        self.refused("tv", lambda r, s, d: r["accept_input_instrumentation"].__setitem__("test_apk_sha256", "x"))

    def test_tv_dialog_answers_must_be_the_remote_keys(self):
        for name in cs.DIALOG_ANSWERS:
            self.refused("tv", lambda r, s, d: s[f"tv-{name}.png"].pop("dialog_remote"))
        self.refused("tv", lambda r, s, d: s["tv-start-cancelled.png"]["dialog_remote"].__setitem__("answered", "button1"))
        self.refused("tv", lambda r, s, d: s["tv-forget-forgotten.png"]["dialog_remote"].__setitem__("keys_sent", ["KEYCODE_DPAD_CENTER"]))

    def test_focus_evidence(self):
        for name in ("tv-100-focus-accept.png", "tv-receive-focus-accept.png"):
            self.refused("tv", lambda r, s, d: s[name].__setitem__("accept_pressed", True))
            self.refused("tv", lambda r, s, d: s[name]["keys_sent"].append("KEYCODE_ENTER"))
        self.refused("tv", lambda r, s, d: s["tv-100-focus-reject.png"].__setitem__("reach_reject_key_count", 1))


if __name__ == "__main__":
    unittest.main()
