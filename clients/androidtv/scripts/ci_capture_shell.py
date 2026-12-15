#!/usr/bin/env python3
"""Verification-only actual-device capture of the #850 shell on a CI-owned phone, tablet or TV emulator.

For a disposable GitHub-hosted runner only (it owns and kills adb and the emulator). It installs no SDK package and
accepts no licence. Nothing is rendered, edited or mocked: every screenshot is `adb screencap` of the real app after
UI automation (uiautomator hierarchy, adb input) reached and asserted the intended state in the foreground activity.

Two real APKs are used, both built from this commit: the RELEASE configuration (throwaway test signature, not the
Play build) proves the launcher shell is unlinked and carries no fixture; the DEBUG APK carries the non-live
`FixtureShellActivity` (src/debug only) that presents labelled fixture states. Fixture captures prove presentation
and local state handling only. They are NOT camera or microphone sharing, NOT a live link, NOT end-to-end proof.

`<out-dir>/evidence` (screenshots, provenance.json, SHA256SUMS) exists only when every step and attestation passed.

  ci_capture_shell.py <phone|tablet|tv> <out-dir>     needs ANDROID_HOME, JAVA_HOME, HEAD_SHA and the built APKs
"""
from __future__ import annotations

import hashlib
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import time
import xml.etree.ElementTree as ElementTree
import zipfile

import ci_capture as cc
import emulator_smoke as es

PROFILES = {
    "phone": {"image": "system-images;android-36;google_apis;x86_64", "device": "pixel_6", "large_text": True},
    "tablet": {"image": "system-images;android-36;google_apis_tablet;x86_64", "device": "pixel_tablet", "large_text": False},
    "tv": {"image": "system-images;android-36;android-tv;x86_64", "device": "tv_1080p", "large_text": False},
}
SHELL = es.APP_ID + "/.link.ShellActivity"
FIXTURE = es.APP_ID + "/.link.FixtureShellActivity"
FIXTURE_CLASS = b"FixtureShellActivity"
DEBUG_APK = es.APKS[es.APP_APK]
STEP_DEADLINE = 60
SCROLL_STEPS = 30
MIN_LIT_PIXELS = 500
FIXTURE_ROOT = es.ROOT / "app/src"

# Copy of the shell strings the checks rely on; test_ci_capture_shell.py compares them with strings.xml.
TEXT = {
    "unlinked_title": "Not linked",
    "unconfigured": "Linking is not available in this build yet.",
    "pending_title": "Link waiting for your approval",
    "pending_status": "Pending",
    "review": "Review",
    "approve_title": "Approve this link?",
    "accept": "Accept",
    "reject": "Reject",
    "default_off": "Camera and microphone stay off. You choose each one, and start it, separately.",
    "linked_title": "Linked",
    "denied": "Blocked here.",
    "clear_button": "Clear block",
    "clear_title": "Clear this block?",
    "forget_button": "Forget this link",
    "forget_title": "Forget this link?",
    "cancel": "Cancel",
}
APPROVAL_ROWS = (
    "Approved by ops@example.test", "Organisation: Example Org (fixture)",
    "Studio A (fixture)", "ID: fx-a", "Studio B (fixture)", "ID: fx-b",
    "\u2022 Show its screens on this device",
    "\u2022 May ask to use this device\u2019s camera",
    "\u2022 May ask to use this device\u2019s microphone",
    TEXT["default_off"],
)
NOT_CLAIMED = [
    "Fixture states are non-live presentation: not a live link, not web#580 grant API, not engine inventory.",
    "No camera or microphone was opened or streamed; the fixture sharing state is never captured or labelled sharing.",
    "Not end-to-end proof of the approved screen route or a locally enabled source (gate 2 stays open).",
    "The release APK carries a throwaway test signature; it is not the Play-signed or Play-delivered build.",
    "TV Accept-hold (1 s press guard) and phone/tablet Accept-by-touch are not exercised: Accept is never pressed.",
]


def log(message: str) -> None:
    print(f"[shell-capture] {message}", flush=True)


# ------------------------------------------------------------------ pure checks
def ui_nodes(hierarchy: str) -> list[dict]:
    """Nodes of a uiautomator dump drawn by this app (any other package is ignored), or [] if it is not XML."""
    try:
        root = ElementTree.fromstring(hierarchy)
    except ElementTree.ParseError:
        return []
    out = []
    for node in root.iter("node"):
        if node.get("package") != es.APP_ID:
            continue
        box = re.fullmatch(r"\[(\d+),(\d+)\]\[(\d+),(\d+)\]", node.get("bounds", ""))
        if not box:
            continue
        left, top, right, bottom = map(int, box.groups())
        out.append({"text": re.sub(r"[ \u00a0]+", " ", node.get("text", "")), "class": node.get("class", ""),
                    "enabled": node.get("enabled") == "true", "box": (left, top, right, bottom)})
    return out


def has_text(nodes: list[dict], wanted: str) -> bool:
    return any(wanted.casefold() in n["text"].casefold() for n in nodes)


def is_linked(nodes: list[dict]) -> bool:
    """The exact "Linked" title; a substring would also match "Not linked"."""
    return any(n["text"] == TEXT["linked_title"] for n in nodes)


def button(nodes: list[dict], label: str) -> dict | None:
    return next((n for n in nodes if n["text"].casefold() == label.casefold() and n["class"].endswith("Button")), None)


def center(node: dict) -> tuple[int, int]:
    left, top, right, bottom = node["box"]
    return (left + right) // 2, (top + bottom) // 2


def on_screen(node: dict, width: int, height: int) -> bool:
    left, top, right, bottom = node["box"]
    return 0 <= left < right <= width and 0 <= top < bottom <= height


def release_is_fixture_free(apk: pathlib.Path) -> None:
    """The release APK must hold no fixture class in any dex and no fixture activity in its manifest."""
    with zipfile.ZipFile(apk) as archive:
        for name in archive.namelist():
            if (name.endswith(".dex") or name == "AndroidManifest.xml") and FIXTURE_CLASS in archive.read(name):
                raise cc.fail(f"release APK contains the fixture ({name})")


def fixture_only_in_debug(source_root: pathlib.Path) -> None:
    """Fixture sources live only under a src/debug source set."""
    for path in source_root.rglob("*"):
        if path.is_file() and "Fixture" in path.name and path.suffix in (".kt", ".java"):
            if path.relative_to(source_root).parts[0] not in ("debug", "test"):
                raise cc.fail(f"fixture source outside debug/test: {path}")


# ------------------------------------------------------------------ device driving
class Driver:
    def __init__(self, device: cc.Device, out: pathlib.Path, form: str) -> None:
        self.device, self.out, self.form, self.shots = device, out, form, []
        self.seen: set[str] = set()

    def foreground(self, component: str) -> None:
        now = self.device.foreground()
        if now != component:
            raise cc.fail(f"foreground is {now!r}, expected {component}")

    def dump(self) -> list[dict]:
        self.device.shell("rm", "-f", "/sdcard/ui.xml")
        self.device.shell("uiautomator", "dump", "/sdcard/ui.xml")
        return ui_nodes(self.device.shell("cat", "/sdcard/ui.xml"))

    def wait(self, component: str, ok, why: str) -> list[dict]:
        """Poll until the app is the foreground component and `ok(nodes)`; a failed call is retried within the deadline."""
        deadline, last = time.monotonic() + STEP_DEADLINE, "never checked"
        while time.monotonic() < deadline:
            time.sleep(2)
            try:
                self.foreground(component)
                nodes = self.dump()
                if nodes and ok(nodes):
                    return nodes
                last = "state not reached"
            except es.Fail as exc:
                last = str(exc)
        raise cc.fail(f"{why}: {last}")

    def tap(self, node: dict) -> None:
        x, y = center(node)
        self.device.shell("input", "tap", str(x), str(y))

    def swipe_up(self, width: int, height: int) -> None:
        self.device.shell("input", "swipe", str(width // 2), str(height * 7 // 10), str(width // 2),
                          str(height * 3 // 10), "300")

    def size(self) -> tuple[int, int]:
        width, height, _ = cc.png_stats(cc.screencap(self.device))
        return width, height

    def reveal(self, component: str, label: str) -> dict:
        """Scroll (bounded) until the labelled button is on screen and return its node."""
        width, height = self.size()
        for _ in range(SCROLL_STEPS):
            self.foreground(component)
            node = button(self.dump(), label)
            if node and on_screen(node, width, height):
                return node
            self.swipe_up(width, height)
            time.sleep(1)
        raise cc.fail(f"{label} button never became reachable")

    def shot(self, name: str, component: str, state: str, ok, extra: dict | None = None) -> list[dict]:
        """Wait for the intended state, screencap once, then require the same state and foreground afterwards."""
        nodes = self.wait(component, ok, name)
        data = cc.screencap(self.device)
        width, height, lit = cc.png_stats(data)
        self.foreground(component)
        if not ok(self.dump()) or lit < MIN_LIT_PIXELS:
            raise cc.fail(f"{name}: state changed during capture or nothing drew ({lit} lit pixels)")
        (self.out / f"{name}.png").write_bytes(data)
        log(f"captured {name}.png {width}x{height}")
        self.shots.append({"file": f"{name}.png", "state": state, "foreground": component, "width": width,
                           "height": height, "lit_pixels": lit, "sha256": hashlib.sha256(data).hexdigest()} | (extra or {}))
        return nodes

    def launch(self, component: str, scenario: str | None = None) -> None:
        self.device.shell("am", "force-stop", es.APP_ID)
        args = ["-n", component]
        if scenario:
            args += ["--es", "scenario", scenario]
        self.device.start(*args)

    def back(self) -> None:
        self.device.shell("input", "keyevent", "KEYCODE_BACK")

    def read_approval(self, component: str) -> dict:
        """Read every row (swipe, or D-pad Down on TV) until Accept is enabled; all rows must have been on screen."""
        width, height = self.size()
        first = self.wait(component, lambda n: button(n, TEXT["accept"]) is not None, "approval screen")
        before = button(first, TEXT["accept"])["enabled"]
        self.seen = {n["text"] for n in first}
        steps = 0
        for steps in range(SCROLL_STEPS + 1):
            nodes = self.dump()
            self.foreground(component)
            self.seen |= {n["text"] for n in nodes}
            accept = button(nodes, TEXT["accept"])
            if accept and accept["enabled"]:
                break
            if self.form == "tv":
                self.device.shell("input", "keyevent", "KEYCODE_DPAD_DOWN")
            else:
                self.swipe_up(width, height)
            time.sleep(1)
        else:
            raise cc.fail("Accept never became enabled by reading")
        missing = [row for row in APPROVAL_ROWS if not any(row in text for text in self.seen)]
        if missing:
            raise cc.fail(f"approval rows never shown: {missing}")
        return {"accept_enabled_before_reading": before, "read_steps": steps}


def approval_ok(width: int, height: int):
    def check(nodes: list[dict]) -> bool:
        accept, reject = button(nodes, TEXT["accept"]), button(nodes, TEXT["reject"])
        return bool(accept and reject and accept["enabled"] and on_screen(accept, width, height)
                    and on_screen(reject, width, height) and has_text(nodes, TEXT["approve_title"]))
    return check


def pending_ok(nodes: list[dict]) -> bool:
    return (has_text(nodes, TEXT["pending_title"]) and has_text(nodes, TEXT["pending_status"])
            and button(nodes, TEXT["review"]) is not None and not has_text(nodes, TEXT["approve_title"])
            and not is_linked(nodes))


def unlinked_ok(nodes: list[dict]) -> bool:
    return (has_text(nodes, TEXT["unlinked_title"]) and has_text(nodes, TEXT["unconfigured"])
            and not is_linked(nodes) and not has_text(nodes, "fixture"))


def linked_denied_ok(nodes: list[dict]) -> bool:
    return (is_linked(nodes) and has_text(nodes, TEXT["denied"])
            and button(nodes, TEXT["clear_button"]) is not None and button(nodes, TEXT["forget_button"]) is not None
            and not has_text(nodes, TEXT["clear_title"]) and not has_text(nodes, TEXT["forget_title"]))


def dialog_ok(title: str):
    return lambda nodes: has_text(nodes, title) and button(nodes, TEXT["cancel"]) is not None


def run_fixture_states(drv: Driver, large_text: bool) -> None:
    width, height = drv.size()
    approve = approval_ok(width, height)

    def approval_flow(tag: str, scale: str) -> None:
        drv.launch(FIXTURE, "pending")
        nodes = drv.shot(f"{tag}-pending-card", FIXTURE, f"fixture pending link card, font scale {scale}", pending_ok)
        drv.tap(button(nodes, TEXT["review"]))
        reading = drv.read_approval(FIXTURE)
        drv.shot(f"{tag}-approval-reviewed", FIXTURE,
                 f"fixture approval after every row was read, Accept enabled, Reject/Accept on screen, font scale {scale}",
                 approve, reading | {"font_scale": scale, "rows_seen": list(APPROVAL_ROWS)})
        drv.back()  # Back must leave the approval with the link still pending: never approve
        drv.shot(f"{tag}-after-back-pending", FIXTURE,
                 "Back from the approval: pending card, not linked, Accept never pressed", pending_ok)

    cc.set_font_scale(drv.device, "1.0")
    approval_flow(f"{drv.form}-100", "1.0")
    if large_text:
        cc.set_font_scale(drv.device, "2.0")
        approval_flow(f"{drv.form}-200", "2.0")
        cc.set_font_scale(drv.device, "1.0")

    drv.launch(FIXTURE, "denied")
    drv.shot(f"{drv.form}-denied", FIXTURE, "fixture linked state with a locally blocked source", linked_denied_ok)
    clear = drv.reveal(FIXTURE, TEXT["clear_button"])
    drv.tap(clear)
    drv.shot(f"{drv.form}-clear-block-confirm", FIXTURE, "clear-block confirmation open, nothing cleared",
             dialog_ok(TEXT["clear_title"]))
    drv.back()
    drv.wait(FIXTURE, linked_denied_ok, "Back dismissed the clear-block dialog without clearing")
    forget = drv.reveal(FIXTURE, TEXT["forget_button"])
    drv.tap(forget)
    drv.shot(f"{drv.form}-forget-confirm", FIXTURE, "forget confirmation open, nothing forgotten",
             dialog_ok(TEXT["forget_title"]))
    drv.back()
    drv.wait(FIXTURE, linked_denied_ok, "Back dismissed the forget dialog without forgetting")


# ------------------------------------------------------------------ run
def install(device: cc.Device, apk: pathlib.Path, expected_sha256: str) -> None:
    if b"Success" not in device.checked("install", str(apk), timeout=es.INSTALL_TIMEOUT):
        raise cc.fail(f"install of {apk.name} did not report Success")
    paths = device.shell("pm", "path", es.APP_ID).splitlines()
    if len(paths) != 1 or not paths[0].startswith("package:"):
        raise cc.fail(f"unexpected installed package paths {paths}")
    if device.shell("sha256sum", paths[0].removeprefix("package:")).split()[:1] != [expected_sha256]:
        raise cc.fail(f"installed APK is not {apk.name}")


def uninstall(device: cc.Device) -> None:
    if b"Success" not in device.checked("uninstall", es.APP_ID):
        raise cc.fail("uninstall did not report Success")


def prepare_screen(device: cc.Device) -> None:
    for key in ("window_animation_scale", "transition_animation_scale", "animator_duration_scale"):
        device.shell("settings", "put", "global", key, "0")
    device.shell("input", "keyevent", "KEYCODE_WAKEUP")
    device.raw("shell", "wm", "dismiss-keyguard")


def collect(form: str, head: str, work: pathlib.Path, staged: pathlib.Path, logs: pathlib.Path) -> dict:
    profile = PROFILES[form]
    sdk = pathlib.Path(os.environ["ANDROID_HOME"])
    image = cc.properties(sdk.joinpath(*profile["image"].split(";")) / "source.properties")
    fixture_only_in_debug(FIXTURE_ROOT)
    signed, release = cc.sign_release(sdk, work)
    release_is_fixture_free(signed)
    debug_sha = hashlib.sha256(DEBUG_APK.read_bytes()).hexdigest()
    os.environ["ANDROID_AVD_HOME"] = str(work / "avd")
    (work / "avd").mkdir()
    subprocess.run([str(sdk / "cmdline-tools/latest/bin/avdmanager"), "create", "avd", "-n", f"conspect-{form}-ci",
                    "-k", profile["image"], "-d", profile["device"]], input="no\n", text=True, timeout=120, check=True)
    device = cc.Device(sdk)
    subprocess.run([str(device.adb), "start-server"], timeout=60, check=True)
    emulator = None
    try:
        with (work / "emulator.log").open("wb") as emulator_log:
            emulator = subprocess.Popen(
                [str(sdk / "emulator/emulator"), "-avd", f"conspect-{form}-ci", "-port", str(cc.PORT), "-accel", "on",
                 "-no-window", "-no-audio", "-no-boot-anim", "-no-snapshot", "-no-metrics", "-gpu", "swiftshader_indirect"],
                stdout=emulator_log, stderr=subprocess.STDOUT, start_new_session=True)
            cc.wait_for_boot(device, emulator)
            prepare_screen(device)
            drv = Driver(device, staged, form)

            # 1. RELEASE: the launcher shell is unlinked, says it is unconfigured, and has no fixture.
            install(device, signed, release["signed_apk_sha256"])
            if "FixtureShellActivity" in device.shell("dumpsys", "package", es.APP_ID):
                raise cc.fail("release package registers the fixture activity")
            if form != "tv":
                resolved = device.shell("cmd", "package", "resolve-activity", "--brief", "-a", es.MAIN_ACTION,
                                        "-c", "android.intent.category.LAUNCHER", es.APP_ID)
                if not resolved.endswith(SHELL):
                    raise cc.fail(f"release launcher resolves to {resolved!r}, expected {SHELL}")
            drv.launch(SHELL)
            drv.shot(f"{form}-release-unlinked", SHELL,
                     "release launcher shell: unlinked, unconfigured, no fixture", unlinked_ok)
            release_shots = len(drv.shots)
            uninstall(device)

            # 2. DEBUG: labelled non-live fixtures drive the implemented approval, denial and confirmation states.
            install(device, DEBUG_APK, debug_sha)
            run_fixture_states(drv, profile["large_text"])
            return {
                "head_sha": head, "run_url": os.environ.get("RUN_URL", ""), "form_factor": form,
                "release_build": release | {"fixture_in_dex_or_manifest": False, "launcher_unlinked_shots": release_shots},
                "debug_build": {"variant": "debug, fixture source set src/debug only", "apk_sha256": debug_sha},
                "system_image": {"package": profile["image"], "revision": image.get("Pkg.Revision", "")},
                "emulator_revision": cc.properties(sdk / "emulator/source.properties").get("Pkg.Revision", ""),
                "device": {"avd_profile": profile["device"], "api": device.shell("getprop", "ro.build.version.sdk"),
                           "abi": device.shell("getprop", "ro.product.cpu.abi"),
                           "fingerprint": device.shell("getprop", "ro.build.fingerprint"),
                           "size": device.shell("wm", "size"), "density": device.shell("wm", "density"),
                           "ui_mode": device.shell("cmd", "uimode", "night")},
                "screenshots": drv.shots, "not_claimed": NOT_CLAIMED,
            }
    except BaseException:
        if (work / "emulator.log").exists():
            (logs / "emulator.log").write_bytes((work / "emulator.log").read_bytes()[-65536:])
        if emulator is not None and emulator.poll() is None:
            try:
                (logs / "crash.log").write_bytes(device.checked("logcat", "-d", "-s", "AndroidRuntime:E", timeout=30)[-65536:])
            except es.Fail as exc:
                log(f"no crash log: {exc}")
        raise
    finally:
        cc.stop(device, emulator)


def require_attested(record: dict, staged: pathlib.Path) -> None:
    empty: list[str] = []

    def walk(value, path: str) -> None:
        if isinstance(value, dict):
            for key, item in value.items():
                walk(item, f"{path}.{key}")
        elif value is None or value == "" or value == [] or value == {}:
            empty.append(path)

    walk(record, "provenance")
    if empty:
        raise cc.fail(f"missing attestations: {empty}")
    names = {s["file"] for s in record["screenshots"]}
    if f"{record['form_factor']}-release-unlinked.png" not in names or len(names) != len(record["screenshots"]):
        raise cc.fail("release unlinked capture missing or duplicated")
    for shot in record["screenshots"]:
        if hashlib.sha256((staged / shot["file"]).read_bytes()).hexdigest() != shot["sha256"]:
            raise cc.fail(f"{shot['file']} changed after capture")


def write_sums(staged: pathlib.Path) -> None:
    lines = [f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.name}\n" for p in sorted(staged.iterdir()) if p.name != "SHA256SUMS"]
    (staged / "SHA256SUMS").write_text("".join(lines))


def run(form: str, out: pathlib.Path) -> None:
    if form not in PROFILES:
        raise cc.fail(f"unknown form factor {form!r}")
    if os.environ.get("GITHUB_ACTIONS") != "true":
        raise cc.fail("this script owns and kills the adb server and emulator; it runs only on a CI runner")
    head = os.environ.get("HEAD_SHA", "")
    if not re.fullmatch(r"[0-9a-f]{40}", head):
        raise cc.fail("HEAD_SHA must be the 40-hex commit under test")
    if subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=es.ROOT, text=True).strip() != head:
        raise cc.fail("checkout is not HEAD_SHA")
    logs, evidence = out / "logs", out / "evidence"
    if evidence.exists():
        raise cc.fail(f"{evidence} already exists")
    logs.mkdir(parents=True, exist_ok=True)
    work = pathlib.Path(tempfile.mkdtemp(prefix=f"conspect-{form}-ci-"))
    try:
        staged = work / "evidence"
        staged.mkdir()
        record = collect(form, head, work, staged, logs)
        require_attested(record, staged)
        (staged / "provenance.json").write_text(json.dumps(record, indent=2) + "\n")
        write_sums(staged)
        shutil.move(staged, evidence)
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main(argv: list[str]) -> int:
    if len(argv) != 2:
        print("usage: ci_capture_shell.py <phone|tablet|tv> <out-dir>", file=sys.stderr)
        return 2
    try:
        run(argv[0], pathlib.Path(argv[1]))
    except (OSError, subprocess.SubprocessError, zipfile.BadZipFile) as exc:
        print(f"[shell-capture] FAIL[system]: {exc}", file=sys.stderr)
        return 1
    except es.Fail as exc:
        print(f"[shell-capture] FAIL[{exc.code}]: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
