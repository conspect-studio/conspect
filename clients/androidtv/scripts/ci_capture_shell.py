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
import signal
import socket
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
# The approval body in reading order, one entry per TextView, grouped per instance (whitespace-normalised).
APPROVAL_SEQUENCE = (
    "Approve this link?",
    "Read every line. Accept stays off until all of it has been shown.",
    "Approved by ops@example.test",
    "Organisation: Example Org (fixture)",
    "Studio A (fixture) ID: fx-a",
    "\u2022 Show its screens on this device",
    "\u2022 May ask to use this device\u2019s camera",
    "\u2022 May ask to use this device\u2019s microphone",
    "Studio B (fixture) ID: fx-b",
    "\u2022 Show its screens on this device",
    TEXT["default_off"],
)
ADB_HOST = "127.0.0.1"
ADB_PORT = 15037  # private adb server port for this run; the default 5037 is never used or killed
CONSOLE_PORTS = (cc.PORT, cc.PORT + 1)
# Smallest-width rule the app uses (ShellActivity.formFactor): TV by UI mode, else sw >= 600dp is a tablet.
UI_MODE_TV, UI_MODE_NORMAL = 4, 1


# One honest description for the approval capture; `coverage_proof` in provenance carries the same limit.
APPROVAL_CAPTION = ("fixture approval: UI-automation text dump showed the expected rows in sequence, then enabled "
                    "Reject/Accept with unchanged reported bounds (bounds may be clipped); limited proof, not a "
                    "certification that every row was fully visible, font scale {scale}")


def expected_shots(form: str) -> list[str]:
    names = ["release-unlinked", "100-pending-card", "100-approval-reviewed", "100-after-back-pending"]
    if PROFILES[form]["large_text"]:
        names += ["200-pending-card", "200-approval-reviewed", "200-after-back-pending"]
    names += ["denied", "clear-block-confirm", "forget-confirm"]
    return [f"{form}-{n}.png" for n in names]


NOT_CLAIMED = [
    "Fixture states are non-live presentation: not a live link, not web#580 grant API, not engine inventory.",
    "No camera or microphone was opened or streamed; the fixture sharing state is never captured or labelled sharing.",
    "Not end-to-end proof of the approved screen route or a locally enabled source (gate 2 stays open).",
    "The release APK carries a throwaway test signature; it is not the Play-signed or Play-delivered build.",
    "TV Accept-hold (1 s press guard) and phone/tablet Accept-by-touch are not exercised: Accept is never pressed.",
    "On TV the shell is started by explicit component; the real Leanback launcher stays MainActivity and is covered by the TV idle capture.",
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


def norm(text: str) -> str:
    return re.sub(r"\s+", " ", text.replace("\u00a0", " ")).strip()


def body_texts(nodes: list[dict]) -> list[str]:
    """Non-button TextView texts, top to bottom: the reading order of a scrolling body."""
    rows = [n for n in nodes if n["class"].endswith("TextView") and not n["class"].endswith("Button") and norm(n["text"])]
    return [norm(n["text"]) for n in sorted(rows, key=lambda n: (n["box"][1], n["box"][0]))]


GAP = "<gap: rows scrolled past unseen>"


def merge_ordered(seen: list[str], view: list[str]) -> list[str]:
    """Append one screenful to the running reading order via its longest overlap with the tail.

    No overlap with a non-empty history means rows may have scrolled past unseen: a GAP marker is inserted, which
    can never equal the expected sequence.
    """
    if not seen:
        return list(view)
    for k in range(min(len(seen), len(view)), 0, -1):
        if seen[-k:] == view[:k]:
            return seen + view[k:]
    return seen + [GAP] + view


def sequence_problem(observed: list[str]) -> str:
    """"" if the observed approval body is exactly the expected rows, in order and grouped per instance."""
    expected = [norm(t) for t in APPROVAL_SEQUENCE]
    return "" if observed == expected else f"approval rows {observed} != expected {expected}"


UI_MODE_TOKENS = {"television": 4, "desk": 2, "car": 3, "appliance": 5, "watch": 6, "vrheadset": 7}


def parse_ui_mode(am_config: str) -> dict:
    """UI mode type and smallest width dp from `am get-config`, a hyphen-qualified string such as
    `en-rUS-ldltr-sw540dp-w960dp-h540dp-large-land-television-notnight-...`. A normal mode names no qualifier."""
    tokens = re.split(r"[-\s]+", am_config.strip())
    widths = [int(t[2:-2]) for t in tokens if re.fullmatch(r"sw\d+dp", t)]
    if len(widths) != 1:
        raise cc.fail("could not read exactly one smallest width from the device configuration")
    kinds = [code for token, code in UI_MODE_TOKENS.items() if token in tokens]
    if len(kinds) > 1:
        raise cc.fail(f"device configuration names several UI modes: {kinds}")
    return {"ui_mode_type": kinds[0] if kinds else UI_MODE_NORMAL, "smallest_width_dp": widths[0],
            "config": am_config.strip()[-300:]}


def form_matches(form: str, observed: dict) -> bool:
    kind, width = observed["ui_mode_type"], observed["smallest_width_dp"]
    if form == "tv":
        return kind == UI_MODE_TV
    return kind != UI_MODE_TV and (width >= 600) == (form == "tablet")


def port_free(port: int) -> bool:
    for host, family in (("127.0.0.1", socket.AF_INET), ("::1", socket.AF_INET6)):
        with socket.socket(family) as sock:
            sock.settimeout(1)
            try:
                if sock.connect_ex((host, port)) == 0:
                    return False
            except OSError:
                pass
    return True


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
class OwnedDevice(cc.Device):
    """cc.Device that always talks to the private adb server by numeric address and port."""

    def raw(self, *args: str, timeout: int = 60) -> subprocess.CompletedProcess:
        try:
            return subprocess.run([str(self.adb), "-H", ADB_HOST, "-P", str(ADB_PORT), "-s", cc.SERIAL, *args],
                                  capture_output=True, timeout=timeout, check=False, env=owned_env())
        except subprocess.TimeoutExpired as exc:
            raise cc.fail(f"adb {' '.join(args[:3])} exceeded {timeout}s") from exc


# ADBHOST does not start with ADB_, so it is named explicitly.
INHERITED_ROUTE_PREFIXES = ("ADB_", "ADBHOST", "ANDROID_ADB", "ANDROID_SERIAL")


def owned_env() -> dict[str, str]:
    """Environment without any inherited ADB route, pinned to the private server."""
    env = {k: v for k, v in os.environ.items() if not k.startswith(INHERITED_ROUTE_PREFIXES)}
    return env | {"ANDROID_ADB_SERVER_PORT": str(ADB_PORT), "ANDROID_ADB_SERVER_ADDRESS": ADB_HOST}


def listening(port: int) -> bool:
    with socket.socket(socket.AF_INET) as sock:
        sock.settimeout(1)
        return sock.connect_ex((ADB_HOST, port)) == 0


def server_command(adb: pathlib.Path) -> list[str]:
    """The AOSP foreground-server form, as proven in #830: `adb -L tcp:localhost:<port> nodaemon server`.

    The listener is the name `localhost` (not a numeric bind and not `server nodaemon`); clients and the emulator
    then reach it by numeric 127.0.0.1 and the same port.
    """
    return [str(adb), "-L", f"tcp:localhost:{ADB_PORT}", "nodaemon", "server"]


def start_adb_server(adb: pathlib.Path, log_path: pathlib.Path) -> subprocess.Popen:
    """Foreground adb server in its own session, listening on tcp:localhost:ADB_PORT; we hold its process handle."""
    handle = log_path.open("wb")
    server = subprocess.Popen(server_command(adb),
                              stdout=handle, stderr=subprocess.STDOUT, start_new_session=True, env=owned_env())
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if server.poll() is not None:
            raise cc.fail(f"owned adb server exited {server.returncode}")
        if listening(ADB_PORT):
            return server
        time.sleep(0.5)
    terminate_owned(server)
    raise cc.fail("owned adb server never listened")


def terminate_owned(process: subprocess.Popen | None) -> None:
    """SIGTERM then SIGKILL the process group of a process this run started and still holds (never reaped, so no pid reuse)."""
    if process is None or process.poll() is not None:
        return
    for sig, wait in ((signal.SIGTERM, 20), (signal.SIGKILL, 20)):
        try:
            os.killpg(process.pid, sig)
        except ProcessLookupError:
            return
        try:
            process.wait(timeout=wait)
            return
        except subprocess.TimeoutExpired:
            continue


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
        after = self.dump()
        if not ok(after) or lit < MIN_LIT_PIXELS:
            raise cc.fail(f"{name}: state changed during capture or nothing drew ({lit} lit pixels)")
        boxes = lambda ns: [(label, b["box"], b["enabled"]) for label in (TEXT["accept"], TEXT["reject"])
                            if (b := button(ns, label))]
        if boxes(nodes) != boxes(after):
            raise cc.fail(f"{name}: control bounds or enabled state changed across the screenshot")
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
        """Read the whole body (swipe, or D-pad Down on TV) until Accept is enabled, accumulating rows in order.

        The title must be on the first screenful. The reading order must then be exactly APPROVAL_SEQUENCE, and the
        Reject/Accept controls must be on screen, enabled and unmoved across two dumps, after reading finished.
        """
        width, height = self.size()
        first = self.wait(component, lambda n: button(n, TEXT["accept"]) is not None, "approval screen")
        if TEXT["approve_title"] not in body_texts(first):
            raise cc.fail("approval title not on the first screenful")
        before = button(first, TEXT["accept"])["enabled"]
        order: list[str] = []
        steps = 0
        for steps in range(SCROLL_STEPS + 1):
            nodes = self.dump()
            self.foreground(component)
            order = merge_ordered(order, body_texts(nodes))
            accept = button(nodes, TEXT["accept"])
            if accept and accept["enabled"]:
                if sequence_problem(order):
                    raise cc.fail("Accept enabled before the rows were observed: " + sequence_problem(order))
                break
            if self.form == "tv":
                self.device.shell("input", "keyevent", "KEYCODE_DPAD_DOWN")
            else:
                self.swipe_up(width, height)
            time.sleep(1)
        else:
            raise cc.fail(f"Accept never became enabled after the expected rows were observed: {sequence_problem(order) or 'rows complete'}")
        controls = []
        for _ in range(2):
            time.sleep(1)
            nodes = self.dump()
            self.foreground(component)
            accept, reject = button(nodes, TEXT["accept"]), button(nodes, TEXT["reject"])
            if not (accept and reject and accept["enabled"] and reject["enabled"] and on_screen(accept, width, height)
                    and on_screen(reject, width, height)):
                raise cc.fail("approval controls not stable, enabled and on screen after reading")
            controls.append((accept["box"], reject["box"]))
        if controls[0] != controls[1]:
            raise cc.fail("approval controls moved between final dumps")
        return {"accept_enabled_before_reading": before, "read_steps": steps, "rows_in_order": order,
                "controls_stable": True,
                "coverage_proof": "limited: uiautomator text dump with clipped bounds, not the app's own view bounds; "
                                  "not a certification of full rights exposure"}


def approval_ok(width: int, height: int):
    def check(nodes: list[dict]) -> bool:
        accept, reject = button(nodes, TEXT["accept"]), button(nodes, TEXT["reject"])
        return bool(accept and reject and accept["enabled"] and reject["enabled"] and on_screen(accept, width, height)
                    and on_screen(reject, width, height) and not is_linked(nodes))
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
                 APPROVAL_CAPTION.format(scale=scale),
                 approve, reading | {"font_scale": scale, "expected_rows": list(APPROVAL_SEQUENCE)})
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
    # Ownership: this must be a fresh runner. Any existing adb server, device or emulator console port is a failure and
    # is never killed. The run then uses a private adb server port, so it can only ever stop its own server.
    for key in [k for k in os.environ if k.startswith(INHERITED_ROUTE_PREFIXES)]:
        log(f"scrubbed inherited {key}")
    if not port_free(5037) or not all(port_free(p) for p in (ADB_PORT, *CONSOLE_PORTS)):
        raise cc.fail("an adb server or emulator already exists on this runner; refusing to touch it")
    device = OwnedDevice(sdk)
    emulator = server = None
    try:
        server = start_adb_server(device.adb, work / "adb-server.log")
        with (work / "emulator.log").open("wb") as emulator_log:
            emulator = subprocess.Popen(
                [str(sdk / "emulator/emulator"), "-avd", f"conspect-{form}-ci", "-port", str(cc.PORT), "-accel", "on",
                 "-no-window", "-no-audio", "-no-boot-anim", "-no-snapshot", "-no-metrics", "-gpu", "swiftshader_indirect"],
                stdout=emulator_log, stderr=subprocess.STDOUT, start_new_session=True, env=owned_env())
            cc.wait_for_boot(device, emulator)
            prepare_screen(device)
            drv = Driver(device, staged, form)

            # 1. RELEASE: the launcher shell is unlinked, says it is unconfigured, and has no fixture.
            install(device, signed, release["signed_apk_sha256"])
            if "FixtureShellActivity" in device.shell("dumpsys", "package", es.APP_ID):
                raise cc.fail("release package registers the fixture activity")
            observed = parse_ui_mode(device.shell("am", "get-config"))
            if not form_matches(form, observed):
                raise cc.fail(f"device reports {observed}, which is not a {form} by the app's own rule")
            category = "android.intent.category.LEANBACK_LAUNCHER" if form == "tv" else "android.intent.category.LAUNCHER"
            wanted = es.APP_ID + ("/.MainActivity" if form == "tv" else "/.link.ShellActivity")
            resolved = device.shell("cmd", "package", "resolve-activity", "--brief", "-a", es.MAIN_ACTION, "-c", category, es.APP_ID)
            if not resolved.endswith(wanted):
                raise cc.fail(f"release launcher resolves to {resolved!r}, expected {wanted}")
            launcher = {"explicit_start": f"am start -n {SHELL}", "resolved_launcher_category": category,
                        "resolved_launcher_component": wanted}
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
                "observed_device": observed | {"form_matches_app_rule": True}, "launcher": launcher,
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
        if (work / "adb-server.log").exists():
            (logs / "adb-server.log").write_bytes((work / "adb-server.log").read_bytes()[-65536:])
        raise
    finally:
        stop_owned(emulator, server)


def stop_owned(emulator: subprocess.Popen | None, server: subprocess.Popen | None) -> None:
    """Stop only the emulator and adb server processes started here, emulator first. Bounded; no broad cleanup."""
    terminate_owned(emulator)
    terminate_owned(server)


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
    got = [s["file"] for s in record["screenshots"]]
    if got != expected_shots(record["form_factor"]):
        raise cc.fail(f"screenshot set {got} is not the expected {expected_shots(record['form_factor'])}")
    if not form_matches(record["form_factor"], record["observed_device"]):
        raise cc.fail("observed device does not match the form factor")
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
