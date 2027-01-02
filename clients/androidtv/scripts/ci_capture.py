#!/usr/bin/env python3
"""Screenshot evidence from the real app on a CI-owned Android TV emulator (#838).

For a disposable GitHub-hosted runner only. Unlike the attach-only `emulator_smoke.py`, this script OWNS the adb
server and the emulator it starts, and stops both when it exits. Never run it on an operator or shared host.

It installs no SDK package and accepts no licence. It creates an AVD from an already installed official image,
boots it within a deadline and runs `emulator_smoke.py` (install, launch, instrumentation) on the debug APKs.
It then removes them, installs the release-configuration APK signed with a throwaway key made for this run, and
captures that running app with `adb screencap`. Nothing is rendered, edited or mocked here. The throwaway
signature is a test signature: the captured APK is not the Play-signed or Play-delivered build.

`<out-dir>/evidence` (screenshots, provenance.json, smoke.log) exists only when every step succeeded and every
attestation is present. A failed run leaves only `<out-dir>/logs`. No APK or key is ever written under <out-dir>.

  ci_capture.py <out-dir>     needs ANDROID_HOME and HEAD_SHA, and built debug and unsigned release APKs
"""
from __future__ import annotations

import hashlib
import json
import os
import pathlib
import queue
import re
import secrets
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import threading
import time
import xml.etree.ElementTree as ElementTree
import zlib

import emulator_smoke as es
import playback_fixture as pf

IMAGE = "system-images;android-36;android-tv;x86_64"
AVD = "conspect-tv-ci"
DEVICE_PROFILE = "tv_1080p"
PORT = 5554
SERIAL = f"emulator-{PORT}"
BOOT_DEADLINE = 600
RENDER_DEADLINE = 90
IDLE_TEXT = "Cast to this TV"
# The idle screen (#844) by resource id, in reading order, with no-break spaces read as spaces. The version is a pattern.
IDLE_COPY = {
    "idle_wordmark": "Conspect",
    "idle_headline": IDLE_TEXT,
    "idle_sender": "Use a supported browser on the same network as this TV",
    "idle_step_1_number": "1",
    "idle_step_1": "Open Conspect in your browser",
    "idle_step_2_number": "2",
    "idle_step_2": "Select Cast, then choose what to show",
    "idle_step_3_number": "3",
    "idle_step_3": "Select Choose a TV\u2026 and pick this TV",
    "idle_version": r"Version \S+",
}
SAFE_AREA = (96, 54, 1824, 1026)  # TV overscan margin on the 1920x1080 profile
FONT_SCALES = ("1.0", "1.3")
CAST_LAUNCH = "com.google.android.gms.cast.tv.action.LAUNCH"
BUILD_TOOLS = "36.0.0"
RELEASE_APK = es.ROOT / "app/build/outputs/apk/release/app-release-unsigned.apk"
HOME_DEADLINE = 60
SHOTS = ("01-idle-cold-start", "02-idle-resumed", "03-idle-cast-launch", "04-idle-font-1.3")
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
MIN_LIT_PIXELS = 500
PLAYBACK_SHOTS = ("05-playback", "06-track-menu", "07-audio-switched", "08-track-menu-reopened-spanish",
                  "09-track-menu-font-1.3", "10-track-menu-font-1.3-last-row")
PLAYBACK_TEST_CLASS = "studio.conspect.cast.tv.PlaybackCaptureInstrumentedTest"
PLAYBACK_PHASE_DEADLINE = 240
SRT_LOG = "srt-messages.log"  # the SRT receive class of the smoke (#834), in logs and in the evidence
# Row selectors (#849): each row's content description is "<Group>: <label>, selected|not selected" (Audio rows, then
# Subtitles: Off and one per text group); the focus ring is the node's `focused` attribute, separate from "selected".
ROW_DESC = re.compile(r"(Audio|Subtitles): (.+), (selected|not selected)")
UNREACHED = [
    "Cast sender: no sender, no Cast LOAD callback or Play services. The 05-10 captures start the app's own "
    "HLS playback path through an instrumentation hand-off (PlaybackCaptureInstrumentedTest), so they are NOT end-to-end "
    "Cast sender proof.",
    "Conspect engine: the feed is scripts/playback_fixture.py serving scripts/fixtures/hls (synthetic ffmpeg test "
    "pattern and tones). The engine's ladder, SRT rung and its audio slot names are not exercised; the app falls to HLS "
    "on the fixture's 404 ladder answer.",
    "TLS: playback uses the instrumentation process's temporary loopback certificate trust, not production trust. "
    "The target APK is the non-debug release configuration, not Play signed.",
]


def log(message: str) -> None:
    print(f"[ci-capture] {message}", flush=True)


def fail(message: str) -> es.Fail:
    return es.Fail("capture", message)


# ------------------------------------------------------------------ pure checks
def png_stats(data: bytes) -> tuple[int, int, int]:
    """(width, height, lit pixels) of an 8-bit RGB/RGBA non-interlaced PNG; anything else is refused.

    A lit pixel has a colour channel above 127: the app draws white text on black, so zero means nothing drew.
    """
    width, height, bpp, rows = png_pixels(data)
    lit = sum(1 for row in rows for x in range(0, width * bpp, bpp) if max(row[x:x + 3]) > 127)
    return width, height, lit


def png_pixels(data: bytes) -> tuple[int, int, int, list[bytearray]]:
    """(width, height, bytes per pixel, unfiltered rows) of an 8-bit RGB/RGBA non-interlaced PNG; else refused."""
    if data[:8] != PNG_SIGNATURE:
        raise fail("not a PNG")
    offset, header, idat, ended = 8, None, b"", False
    while offset + 12 <= len(data):
        length, kind = struct.unpack(">I4s", data[offset:offset + 8])
        body = data[offset + 8:offset + 8 + length]
        crc = data[offset + 8 + length:offset + 12 + length]
        if len(body) != length or len(crc) != 4 or struct.unpack(">I", crc)[0] != zlib.crc32(kind + body):
            raise fail("truncated or corrupt PNG chunk")
        offset += 12 + length
        if kind == b"IHDR":
            header = struct.unpack(">IIBBBBB", body)
        elif kind == b"IDAT":
            idat += body
        elif kind == b"IEND":
            ended = True
            break
    if header is None or not ended:
        raise fail("PNG has no IHDR or IEND")
    width, height, depth, colour, _, _, interlace = header
    if depth != 8 or colour not in (2, 6) or interlace or not 0 < width <= 4096 or not 0 < height <= 4096:
        raise fail(f"unsupported PNG layout {header}")
    bpp = 3 if colour == 2 else 4
    stride = width * bpp
    raw = zlib.decompress(idat)
    if len(raw) != (stride + 1) * height:
        raise fail("PNG pixel data has the wrong length")
    previous, rows = bytearray(stride), []
    for y in range(height):
        start = y * (stride + 1)
        kind = raw[start]
        row = bytearray(raw[start + 1:start + 1 + stride])
        if kind > 4:
            raise fail("unknown PNG filter")
        if kind:
            for i in range(stride):
                left = row[i - bpp] if i >= bpp else 0
                up = previous[i]
                if kind == 1:
                    predictor = left
                elif kind == 2:
                    predictor = up
                elif kind == 3:
                    predictor = (left + up) // 2
                else:
                    corner = previous[i - bpp] if i >= bpp else 0
                    estimate = left + up - corner
                    pa, pb, pc = abs(estimate - left), abs(estimate - up), abs(estimate - corner)
                    predictor = left if pa <= pb and pa <= pc else up if pb <= pc else corner
                row[i] = (row[i] + predictor) & 0xFF
        rows.append(row)
        previous = row
    return width, height, bpp, rows


def resumed_component(dump: str) -> str:
    """The resumed activity component in `dumpsys activity activities`, or ''."""
    match = re.search(r"(?:topResumedActivity|mResumedActivity)\b.*?\s([\w.]+/[\w.$]+)", dump)
    return match.group(1) if match else ""


def shows_idle_screen(hierarchy: str) -> bool:
    """A uiautomator dump in which this app, not another package or a system dialog, draws its idle text."""
    return any(IDLE_TEXT in node and f'package="{es.APP_ID}"' in node
               for node in re.findall(r"<node\b[^>]*>", hierarchy))


def idle_layout(hierarchy: str) -> tuple[str, int]:
    """("", sender line height) for a complete idle screen inside the safe area, else (the first problem, 0).

    Bounds come from uiautomator, which does not see ellipsis or overlap: those stay with the image review.
    The sender line is the height that shows the font scale: Android 14+ barely scales the large headline.
    """
    try:
        root = ElementTree.fromstring(hierarchy)
    except ElementTree.ParseError:
        return "hierarchy is not XML", 0
    nodes = {node.get("resource-id"): node for node in root.iter("node") if node.get("package") == es.APP_ID}
    heights = {}
    for name, expected in IDLE_COPY.items():
        node = nodes.get(f"{es.APP_ID}:id/{name}")
        if node is None:
            return f"{name} missing", 0
        text = re.sub(" +", " ", node.get("text", "").replace("\u00a0", " "))
        if not (re.fullmatch(expected, text) if name == "idle_version" else text == expected):
            return f"{name} text {text!r}", 0
        box = re.fullmatch(r"\[(\d+),(\d+)\]\[(\d+),(\d+)\]", node.get("bounds", ""))
        left, top, right, bottom = map(int, box.groups()) if box else (0, 0, 0, 0)
        if not (SAFE_AREA[0] <= left < right <= SAFE_AREA[2] and SAFE_AREA[1] <= top < bottom <= SAFE_AREA[3]):
            return f"{name} outside the safe area: {node.get('bounds')}", 0
        heights[name] = bottom - top
    return "", heights["idle_sender"]


# ------------------------------------------------------------------ owned device
class Device:
    def __init__(self, sdk: pathlib.Path) -> None:
        self.adb = sdk / "platform-tools" / "adb"

    def raw(self, *args: str, timeout: int = 60) -> subprocess.CompletedProcess:
        try:
            return subprocess.run([str(self.adb), "-s", SERIAL, *args], capture_output=True,
                                  timeout=timeout, check=False)
        except subprocess.TimeoutExpired as exc:
            raise fail(f"adb {' '.join(args[:3])} exceeded {timeout}s") from exc

    def checked(self, *args: str, timeout: int = 60) -> bytes:
        """stdout of an adb call that exited 0; any other exit is a failure, whatever it printed."""
        result = self.raw(*args, timeout=timeout)
        if result.returncode != 0:
            raise fail(f"adb {' '.join(args[:4])} exited {result.returncode}")
        return result.stdout

    def shell(self, *args: str, timeout: int = 60) -> str:
        return self.checked("shell", *args, timeout=timeout).decode("utf-8", "replace").strip()

    def start(self, *args: str) -> None:
        """`am start -W` exits 0 for some refused launches, so its own status line is required too."""
        out = self.shell("am", "start", "-W", *args)
        if not re.search(r"^Status: ok\r?$", out, re.M) or re.search(r"^Error", out, re.M):
            raise fail(f"am start {' '.join(args)} did not report Status: ok")

    def foreground(self) -> str:
        return resumed_component(self.shell("dumpsys", "activity", "activities"))


def wait_for_boot(device: Device, emulator: subprocess.Popen) -> None:
    deadline = time.monotonic() + BOOT_DEADLINE
    while time.monotonic() < deadline:
        if emulator.poll() is not None:
            raise fail(f"emulator exited {emulator.returncode} before boot completed")
        try:
            if (device.shell("getprop", "sys.boot_completed", timeout=15) == "1"
                    and device.shell("pm", "path", "android", timeout=15).startswith("package:")):
                return
        except es.Fail:
            pass  # adbd not ready yet; the deadline bounds this
        time.sleep(5)
    raise fail(f"no boot within {BOOT_DEADLINE}s")


def screencap(device: Device) -> bytes:
    # Not `exec-out`: it exits 0 whatever screencap did. `shell -T` (no PTY, binary stdout) returns the remote status.
    return device.checked("shell", "-T", "screencap", "-p")


def capture_app(device: Device, out: pathlib.Path, name: str, how: str) -> dict:
    """Wait until this app draws its idle screen, then take one screencap with the foreground checked around it."""
    deadline, why = time.monotonic() + RENDER_DEADLINE, "never checked"
    while time.monotonic() < deadline:
        time.sleep(3)
        try:
            before = device.foreground()
            device.shell("rm", "-f", "/sdcard/ui.xml")
            device.shell("uiautomator", "dump", "/sdcard/ui.xml")
            hierarchy = device.shell("cat", "/sdcard/ui.xml")
            if before != es.ACTIVITY or not shows_idle_screen(hierarchy):
                why = f"foreground {before!r}, idle text not on screen"
                continue
            problem, sender_height = idle_layout(hierarchy)
            if problem:
                why = problem
                continue
            data = screencap(device)
            width, height, lit = png_stats(data)
            after = device.foreground()
        except es.Fail as exc:
            why = str(exc)  # a failed call is retried within the deadline, never accepted
            continue
        if after != es.ACTIVITY or lit < MIN_LIT_PIXELS or width <= height:
            why = f"foreground {after!r}, {width}x{height}, {lit} lit pixels"
            continue
        (out / f"{name}.png").write_bytes(data)
        log(f"captured {name}.png {width}x{height}")
        return {"file": f"{name}.png", "state": how, "foreground": after, "width": width, "height": height,
                "lit_pixels": lit, "sender_height_px": sender_height,
                "sha256": hashlib.sha256(data).hexdigest()}
    raise fail(f"{name}: {why}")


def leave_to_home(device: Device) -> str:
    """Press HOME and return the other app's resumed component, seen twice. An unreadable foreground is not 'away'."""
    device.shell("input", "keyevent", "KEYCODE_HOME")
    deadline, previous = time.monotonic() + HOME_DEADLINE, ""
    while time.monotonic() < deadline:
        time.sleep(3)
        current = device.foreground()
        away = bool(current) and current.split("/")[0] != es.APP_ID
        if away and current == previous:
            return current
        previous = current if away else ""
    raise fail(f"HOME was not confirmed: no other app stayed resumed within {HOME_DEADLINE}s")


def set_font_scale(device: Device, scale: str) -> None:
    device.shell("settings", "put", "system", "font_scale", scale)
    actual = device.shell("settings", "get", "system", "font_scale")
    if actual != scale:
        raise fail(f"font_scale is {actual!r}, expected {scale}")


def captures(device: Device, out: pathlib.Path) -> list[dict]:
    normal, large = FONT_SCALES
    set_font_scale(device, normal)
    device.shell("am", "force-stop", es.APP_ID)
    device.start("-n", es.ACTIVITY)
    shots = [capture_app(device, out, SHOTS[0], "cold start of the Leanback launcher activity")]

    away = leave_to_home(device)
    device.start("-n", es.ACTIVITY)
    resumed = capture_app(device, out, SHOTS[1], "returned to the app from system home")
    shots.append(resumed | {"left_to": away})

    device.shell("am", "force-stop", es.APP_ID)
    device.start("-a", CAST_LAUNCH, "-c", "android.intent.category.DEFAULT", "-n", es.ACTIVITY)
    shots.append(capture_app(device, out, SHOTS[2], "cold start by the Cast TV LAUNCH intent (no sender, no LOAD)"))
    shots = [shot | {"font_scale": normal} for shot in shots]

    set_font_scale(device, large)
    device.shell("am", "force-stop", es.APP_ID)
    device.start("-n", es.ACTIVITY)
    scaled = capture_app(device, out, SHOTS[3], f"cold start at font scale {large}")
    if scaled["sender_height_px"] <= shots[0]["sender_height_px"]:
        raise fail(f"{SHOTS[3]}: text is not larger than at font scale {normal}")
    return shots + [scaled | {"font_scale": large}]


# ------------------------------------------------------------------ playback and track menu (#848)
def instrument_statuses(lines: list[str]) -> list[dict[str, str]]:
    """The `conspect_*` keys of each INSTRUMENTATION_STATUS block that ends in a status code, in order."""
    blocks, current = [], {}
    for line in (raw.rstrip("\r") for raw in lines):
        match = re.match(r"INSTRUMENTATION_STATUS: (conspect_\w+)=(.*)$", line)
        if match:
            current[match.group(1).removeprefix("conspect_")] = match.group(2)
        elif line.startswith("INSTRUMENTATION_STATUS_CODE:"):
            blocks.append(current)
            current = {}
    return blocks


def phase_of(lines: list[str], phase: str) -> dict[str, str] | None:
    return next((block for block in instrument_statuses(lines) if block.get("phase") == phase), None)


def _nodes(hierarchy: str) -> list:
    try:
        root = ElementTree.fromstring(hierarchy)
    except ElementTree.ParseError:
        return []
    return [node for node in root.iter("node") if node.get("package") == es.APP_ID]


def menu_rows(hierarchy: str) -> list[str]:
    """Content descriptions of this app's track rows, in screen order."""
    return [node.get("content-desc", "") for node in _nodes(hierarchy) if ROW_DESC.fullmatch(node.get("content-desc", ""))]


def menu_problem(hierarchy: str, audio_selected: int = 0, subtitle_selected: int = 0) -> str:
    """"" when the dialog shows the title, both group headers, two audio rows, Off and two subtitle rows, with exactly
    the expected row of each group marked selected (subtitle index 0 is Off)."""
    nodes = _nodes(hierarchy)
    texts = {node.get("text") for node in nodes}
    if "Tracks" not in texts:
        return "no 'Tracks' title"
    if not {"AUDIO", "SUBTITLES"} <= texts:
        return "no AUDIO / SUBTITLES group headers"
    rows = menu_rows(hierarchy)
    parsed = [ROW_DESC.fullmatch(row).groups() for row in rows]
    if [g[0] for g in parsed] != ["Audio", "Audio", "Subtitles", "Subtitles", "Subtitles"]:
        return f"unexpected rows {rows}"
    if parsed[2][1] != "Off":
        return f"subtitle group does not start with Off: {rows}"
    if any(re.fullmatch(r"[a-z]{2,3}", g[1]) for g in parsed):
        return f"raw language codes as row names: {rows}"
    chosen = [i for i, g in enumerate(parsed) if g[2] == "selected"]
    if chosen != [audio_selected, 2 + subtitle_selected]:
        return f"unexpected selected rows {chosen} in {rows}"
    return ""


def ring_rows(hierarchy: str) -> list[str]:
    """Track rows that hold the D-pad focus (the focus ring), which is not the same as selected."""
    return [node.get("content-desc", "") for node in _nodes(hierarchy)
            if node.get("focused") == "true" and ROW_DESC.fullmatch(node.get("content-desc", ""))]


def _bounds(node) -> tuple[int, int, int, int]:
    return tuple(int(v) for v in re.findall(r"\d+", node.get("bounds", "[0,0][0,0]")))


def enlarged_menu_problem(hierarchy: str) -> str:
    """Enlarged text may genuinely overflow, so rows below the viewport may be absent: only the frame is required."""
    nodes = _nodes(hierarchy)
    texts = {node.get("text") for node in nodes}
    if "Tracks" not in texts or "AUDIO" not in texts:
        return "no 'Tracks' title or AUDIO header"
    if not menu_rows(hierarchy):
        return "no track rows"
    return ""


def footer_problem(state: dict[str, str], *, overflowing: bool) -> str:
    """"" when the footer (found by view id, so independent of its copy) matches the measured geometry. The production rule
    counts every row whose bottom is below the viewport (partly or fully hidden): the footer must be shown with exactly
    "\u25bc N more below" for that N when rows overflow, and really not shown (and no row below) at the end."""
    partly, fully = int(state["rows_hidden_partly"]), int(state["rows_hidden_fully"])
    hidden = partly + fully
    if overflowing:
        if hidden < 1:
            return "the list does not overflow the viewport (no row below it)"
        if state["footer_visible"] != "true":
            return "rows are below the viewport but the footer is not shown"
        expected = f"\u25bc {hidden} more below"
        if state["footer_text"] != expected:
            return f"footer says {state['footer_text']!r}, expected {expected!r} ({partly} partly and {fully} fully hidden)"
        if hidden >= int(state["rows"]):
            return "every row is below the viewport"
        return ""
    if hidden:
        return f"{hidden} rows are still below the viewport at the end"
    if state["footer_visible"] != "false":
        return f"the footer is still shown at the end: {state['footer_text']!r}"
    return ""


def row_fit_problem(fit: dict[str, str]) -> str:
    """"" when the final Spanish subtitle row (exact, not the last visible one) is focused and wholly inside the scroll
    viewport and above the footer, by the instrumentation's own view bounds."""
    if not fit["row"].startswith("Subtitles: Spanish"):
        return f"measured row is {fit['row']!r}, not the final Spanish subtitle row"
    if fit["row_focused"] != "true":
        return "the final Spanish subtitle row does not hold the focus"
    top, bottom, v_top, v_bottom, footer = (int(fit[k]) for k in
                                            ("row_top", "row_bottom", "viewport_top", "viewport_bottom", "footer_top"))
    if top < v_top or bottom > v_bottom:
        return f"row {top}-{bottom} is outside the viewport {v_top}-{v_bottom}"
    if bottom > footer:
        return f"row bottom {bottom} overlaps the footer at {footer}"
    return ""


def layout_problem(hierarchy: str, *, last_row: bool = False) -> str:
    """"" when the focused row is fully inside the dialog's scroll area (below the title, above any footer) and, for
    the terminal case, is the last row with no 'more below' footer left. Works on a uiautomator dump only."""
    nodes = _nodes(hierarchy)
    rows = [n for n in nodes if ROW_DESC.fullmatch(n.get("content-desc", ""))]
    focused = [n for n in rows if n.get("focused") == "true"]
    if len(focused) != 1:
        return f"expected exactly one focused row, found {len(focused)}"
    row = focused[0]
    left, top, right, bottom = _bounds(row)
    title = next((n for n in nodes if n.get("text") == "Tracks"), None)
    if title is None:
        return "no 'Tracks' title"
    if top < _bounds(title)[3]:
        return "focused row overlaps the title"
    footer = next((n for n in nodes if "more below" in n.get("text", "")), None)
    if footer is not None and bottom > _bounds(footer)[1]:
        return "focused row overlaps the footer"
    if last_row:
        if row is not rows[-1]:
            return f"focus is on {row.get('content-desc')!r}, not the last row"
        if footer is not None:
            return "footer still says more below at the last row"
    width, height = 1920, 1080
    if left < 0 or top < 0 or right > width or bottom > height:
        return "focused row is outside the screen"
    return ""


def dump_ui(device: Device) -> str:
    device.shell("rm", "-f", "/sdcard/ui.xml")
    device.shell("uiautomator", "dump", "/sdcard/ui.xml")
    return device.shell("cat", "/sdcard/ui.xml")


def wait_ui(device: Device, what: str, accept) -> str:
    """The first uiautomator dump of this app in the foreground for which accept(dump) is true, within the deadline."""
    deadline, why = time.monotonic() + RENDER_DEADLINE, "never checked"
    while time.monotonic() < deadline:
        time.sleep(2)
        try:
            if device.foreground() != es.ACTIVITY:
                why = "app not in the foreground"
                continue
            dump = dump_ui(device)
        except es.Fail as exc:
            why = str(exc)
            continue
        why = accept(dump)
        if not why:
            return dump
    raise fail(f"{what}: {why}")


def capture_player(device: Device, out: pathlib.Path, name: str, how: str, hierarchy: str, **extra) -> dict:
    data = screencap(device)
    width, height, lit = png_stats(data)
    if device.foreground() != es.ACTIVITY or lit < MIN_LIT_PIXELS or width <= height:
        raise fail(f"{name}: foreground or image not usable ({width}x{height}, {lit} lit pixels)")
    if shows_idle_screen(hierarchy):
        raise fail(f"{name}: the idle screen is showing")
    (out / f"{name}.png").write_bytes(data)
    log(f"captured {name}.png {width}x{height}")
    return {"file": f"{name}.png", "state": how, "width": width, "height": height, "lit_pixels": lit,
            "sha256": hashlib.sha256(data).hexdigest()} | extra


class Instrument:
    """`am instrument` streamed line by line, so the host can act between the test's phases."""

    def __init__(self, device: Device, port: int, token: str, certificate: str) -> None:
        # The token of the local synthetic feed is on this command line only; no log or artifact records the command.
        self.lines: list[str] = []
        self.queue: queue.Queue = queue.Queue()
        self.proc = subprocess.Popen(
            [str(device.adb), "-s", SERIAL, "shell", "am", "instrument", "-w", "-r",
             "-e", "class", PLAYBACK_TEST_CLASS, "-e", "feedPort", str(port), "-e", "feedToken", token,
             "-e", "feedCertificate", certificate,
             f"{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner"],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        threading.Thread(target=self._pump, daemon=True).start()

    def _pump(self) -> None:
        for line in self.proc.stdout:
            self.lines.append(line)
            self.queue.put(line)
        self.queue.put(None)

    def wait_phase(self, phase: str, seconds: int = PLAYBACK_PHASE_DEADLINE) -> dict[str, str]:
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            block = phase_of(self.lines, phase)
            if block is not None:
                return block
            try:
                if self.queue.get(timeout=2) is None and phase_of(self.lines, phase) is None:
                    raise fail(f"instrumentation ended before phase {phase!r}")
            except queue.Empty:
                pass
        raise fail(f"no phase {phase!r} within {seconds}s")

    def finish(self) -> None:
        try:
            self.proc.wait(timeout=120)
        except subprocess.TimeoutExpired as exc:
            self.proc.kill()
            raise fail("instrumentation did not finish") from exc
        out = [line.rstrip("\r\n") for line in self.lines]
        tail = [line.strip() for line in out if line.strip()]
        if (self.proc.returncode != 0 or not tail or tail[-1] != "INSTRUMENTATION_CODE: -1"
                or not any(re.fullmatch(r"OK \(1 test\)", line.strip()) for line in out)):
            raise fail("PlaybackCaptureInstrumentedTest did not finish with OK (1 test)")

    def kill(self) -> None:
        if self.proc.poll() is None:
            self.proc.kill()


def playback_diagnostics(lines: list[str], token: str, certificate: str) -> str:
    # Redact before truncation, so a fragment of a credential never reaches the artifact.
    content = "".join(lines[-100:])
    for secret in (token, certificate):
        if secret:
            content = content.replace(secret, "<redacted>")
    return content[-16_384:]


def settled_focus(sequence: list[str], rows: int) -> str:
    """"" when a D-pad DOWN walk ended on the last row and stayed there after one more DOWN: the ring visited rows in
    order without repeating until it stopped, then the final two observations are the same row, and the walk covered
    every row (headings are not focusable, so each press moves to the next row)."""
    if not all(ROW_DESC.fullmatch(row) for row in sequence):
        return f"an observation is not a real track row: {sequence}"
    if len(sequence) < 2 or sequence[-1] != sequence[-2]:
        return f"the ring never settled: {sequence}"
    visited = sequence[:-1]
    if len(set(visited)) != len(visited):
        return f"the ring revisited a row before settling: {sequence}"
    if len(visited) != rows:
        return f"the ring settled after {len(visited)} rows of {rows}: {sequence}"
    if not visited[-1].startswith("Subtitles: Spanish"):
        return f"the ring settled on {visited[-1]!r}, not the final Spanish subtitle row"
    return ""


def traverse_down(device: Device, rows: int) -> list[str]:
    """Press DOWN until the ring stops moving (at most rows + 2 presses), then once more to show it keeps the last row.

    Returns the observed ring rows: the starting row, then the row after each press. Fails with that sequence otherwise."""
    def ring() -> str:
        """The one ringed track row. Zero or several is a transient dump (or a real defect): re-dump a bounded number of
        times, and only a dump with exactly one ringed row is an observation; otherwise fail, never a sentinel."""
        found: list[str] = []
        for _ in range(4):
            found = ring_rows(dump_ui(device))
            if len(found) == 1:
                return found[0]
            time.sleep(0.7)
        raise fail(f"font scale {FONT_SCALES[1]} D-pad walk: expected exactly one ringed track row, saw {found}")

    sequence = [ring()]
    for _ in range(rows + 2):
        device.shell("input", "keyevent", "KEYCODE_DPAD_DOWN")
        time.sleep(0.7)
        sequence.append(ring())
        if sequence[-1] == sequence[-2]:
            break
    problem = settled_focus(sequence, rows)
    if problem:
        raise fail(f"font scale {FONT_SCALES[1]} D-pad walk: {problem}")
    return sequence


def playback_captures(device: Device, out: pathlib.Path, test_apk: pathlib.Path,
                      target_sha256: str, tls_dir: pathlib.Path, logs: pathlib.Path) -> dict:
    """Capture playback without replacing the verified non-debug release app."""
    tls_dir.mkdir(mode=0o700)
    feed = pf.Feed(tls_dir=tls_dir).start()
    certificate = feed.certificate_der_b64
    instrument = None
    try:
        verify_installed_apk(device, es.APP_ID, target_sha256)
        test_sha256 = hashlib.sha256(test_apk.read_bytes()).hexdigest()
        if b"Success" not in device.checked("install", "-t", str(test_apk), timeout=es.INSTALL_TIMEOUT):
            raise fail("install of the release companion test APK did not report Success")
        verify_installed_apk(device, es.TEST_APP_ID, test_sha256)
        device.checked("reverse", f"tcp:{feed.port}", f"tcp:{feed.port}")
        set_font_scale(device, FONT_SCALES[0])  # the idle captures leave 1.3 set: reset before the first playback
        if not certificate:
            raise fail("fixture did not produce a TLS certificate")
        instrument = Instrument(device, feed.port, feed.token, certificate)
        playing = instrument.wait_phase("playing")
        if float(playing["font_scale"]) != float(FONT_SCALES[0]):
            raise fail(f"activity effective font scale is {playing['font_scale']}, expected {FONT_SCALES[0]}")
        if not (int(playing["position_ms_2"]) - int(playing["position_ms_1"]) >= 2000
                and int(playing["frames_2"]) > int(playing["frames_1"])
                and (playing["audio_tracks"], playing["text_tracks"], playing["selected_audio"]) == ("2", "2", "0")):
            raise fail(f"player did not report advancing playback with 2 audio and 2 text tracks: {playing}")
        view = wait_ui(device, "playback view", lambda d: "idle screen showing" if shows_idle_screen(d) else "")
        first = screencap(device)
        time.sleep(2)
        second = screencap(device)
        if hashlib.sha256(first).digest() == hashlib.sha256(second).digest():
            raise fail("two playback screencaps 2 s apart are identical: the picture is not advancing")
        shots = [capture_player(device, out, PLAYBACK_SHOTS[0], "feed playing; position and rendered frames advance",
                                view, frames_seen=[int(playing["frames_1"]), int(playing["frames_2"])],
                                position_ms=[int(playing["position_ms_1"]), int(playing["position_ms_2"])],
                                screencaps_differ_2s_apart=True)]

        device.shell("input", "keyevent", "KEYCODE_MENU")
        instrument.wait_phase("menu-open", 60)
        menu = wait_ui(device, "track menu", menu_problem)
        shots.append(capture_player(device, out, PLAYBACK_SHOTS[1],
                                    "KEYCODE_MENU sent by adb: track dialog open, first (default) audio row selected "
                                    "and ringed, subtitles Off selected", menu,
                                    rows=menu_rows(menu), ring=ring_rows(menu)))

        # The dialog opens with the D-pad ring on the selected audio row; one DOWN moves the ring (not the
        # selection) to the second audio row, then CENTER picks it. The gate is the player's own report below.
        device.shell("input", "keyevent", "KEYCODE_DPAD_DOWN")
        time.sleep(1)
        before_pick = ring_rows(dump_ui(device))
        if before_pick != ["Audio: Spanish, not selected"]:
            raise fail(f"after one DOWN the ring is on {before_pick}, expected the unselected Spanish audio row")
        device.shell("input", "keyevent", "KEYCODE_DPAD_CENTER")
        switched = instrument.wait_phase("switched", 120)
        if switched["selected_audio"] != "1":
            raise fail(f"selected audio after the switch is {switched['selected_audio']!r}, expected '1'")
        if not (int(switched["position_ms"]) - int(switched["position_ms_at_switch"]) >= 2000
                and int(switched["frames"]) > int(switched["frames_at_switch"])):
            raise fail(f"position or frames did not advance after the switch: {switched}")
        after = wait_ui(device, "playback after the switch",
                        lambda d: "the track dialog is still showing" if "Tracks" in d or shows_idle_screen(d) else "")
        shots.append(capture_player(device, out, PLAYBACK_SHOTS[2],
                                    "one D-pad DOWN and CENTER sent by adb: second audio rendition selected, playing",
                                    after, selected_audio_index=1, position_ms=int(switched["position_ms"]),
                                    position_ms_at_switch=int(switched["position_ms_at_switch"]),
                                    frames=[int(switched["frames_at_switch"]), int(switched["frames"])],
                                    ring_observed_before_pick=before_pick))
        feed.acknowledge(1)  # the test goes on to wait for the reopened menu

        device.shell("input", "keyevent", "KEYCODE_MENU")
        instrument.wait_phase("menu-reopened", 60)
        reopened = wait_ui(device, "reopened track menu", lambda d: menu_problem(d, audio_selected=1))
        if ring_rows(reopened) != ["Audio: Spanish, selected"]:
            raise fail(f"reopened menu ring is on {ring_rows(reopened)}, expected the selected Spanish row")
        shots.append(capture_player(device, out, PLAYBACK_SHOTS[3],
                                    "KEYCODE_MENU again after the Spanish switch: Spanish selected and ringed", reopened,
                                    rows=menu_rows(reopened), ring=ring_rows(reopened)))
        device.shell("input", "keyevent", "KEYCODE_BACK")
        instrument.wait_phase("menu-closed", 60)
        set_font_scale(device, FONT_SCALES[1])
        feed.long_subtitles = True  # test-only controlled data: more subtitle renditions, Spanish still last (see playback_fixture)
        feed.acknowledge(2)  # the test restarts the activity (the font change recreates it) and plays again
        enlarged = instrument.wait_phase("playing-enlarged", PLAYBACK_PHASE_DEADLINE)
        if not (int(enlarged["position_ms_2"]) - int(enlarged["position_ms_1"]) >= 2000
                and int(enlarged["frames_2"]) > int(enlarged["frames_1"])):
            raise fail(f"playback after the enlarged-text restart did not advance: {enlarged}")
        if (enlarged["audio_tracks"], enlarged["text_tracks"], enlarged["selected_audio"]) != (
                "2", str(2 + len(pf.EXTRA_SUBTITLES)), "0"):
            raise fail(f"enlarged stage track counts are not the controlled long list: {enlarged}")
        if float(enlarged["font_scale"]) != float(FONT_SCALES[1]):
            raise fail(f"activity effective font scale is {enlarged['font_scale']}, expected {FONT_SCALES[1]}")
        device.shell("input", "keyevent", "KEYCODE_MENU")
        opened = instrument.wait_phase("menu-open-enlarged", 60)
        before = footer_problem(opened, overflowing=True)
        if before:
            raise fail(f"before scroll: {before}")
        big = wait_ui(device, "track menu at font scale 1.3", lambda d: enlarged_menu_problem(d) or layout_problem(d))
        shots.append(capture_player(device, out, PLAYBACK_SHOTS[4],
                                    f"track menu at font scale {FONT_SCALES[1]}, ringed row inside the scroll area", big,
                                    rows=menu_rows(big), ring=ring_rows(big), font_scale=FONT_SCALES[1],
                                    footer_before_scroll={k: opened[k] for k in ("footer_visible", "footer_text", "rows", "rows_hidden_partly", "rows_hidden_fully")}))
        sequence = traverse_down(device, int(opened["rows"]))
        feed.acknowledge(3)  # the test now measures the exact final Spanish subtitle row
        fit = instrument.wait_phase("last-row", 60)
        problem = row_fit_problem(fit) or footer_problem(fit, overflowing=False)
        if problem:
            raise fail(f"font scale {FONT_SCALES[1]} last row: {problem}")
        last = wait_ui(device, "last row at font scale 1.3", lambda d: "" if "Subtitles: Spanish" in d else "not shown")
        shots.append(capture_player(device, out, PLAYBACK_SHOTS[5],
                                    f"font scale {FONT_SCALES[1]}: D-pad DOWN to the final Spanish subtitle row, inside the "
                                    "scroll viewport and clear of the footer (view bounds from instrumentation)",
                                    last, rows=menu_rows(last), ring=ring_rows(last), font_scale=FONT_SCALES[1],
                                    focus_sequence=sequence,
                                    row_fit={k: fit[k] for k in ("row", "row_top", "row_bottom", "viewport_top",
                                                                 "viewport_bottom", "footer_top", "footer_visible",
                                                                 "footer_text", "rows", "rows_hidden_partly",
                                                                 "rows_hidden_fully")}))
        device.shell("input", "keyevent", "KEYCODE_BACK")
        feed.acknowledge(4)  # lets the test, and the activity, finish
        instrument.finish()
        verify_installed_apk(device, es.APP_ID, target_sha256)
        return {
            "kind": "Android-local controlled input; NOT end-to-end Cast sender proof",
            "build": "non-debug release target; same APK as idle captures",
            "target_sha256": target_sha256,
            "test_apk_sha256": test_sha256,
            "input": "adb shell input keyevent KEYCODE_MENU, KEYCODE_DPAD_DOWN, KEYCODE_DPAD_CENTER, KEYCODE_BACK on the emulator",
            "feed": "scripts/fixtures/hls: ffmpeg lavfi test pattern and tones, 1 video, 2 audio (eng, spa), 2 WebVTT; the "
                    "enlarged-text stage adds 5 test-only copies of the English subtitle playlist (playback_fixture.EXTRA_SUBTITLES) "
                    "to overflow the menu, Spanish staying last; "
                    "served over TLS through adb reverse; token random per run, never recorded. "
                    "Playlist request counts include the instrumentation master.m3u8 health check.",
            "feed_file_sha256": feed.digests(),
            "feed_requests": dict(sorted(feed.counts.items())),
            "screenshots": shots,
        }
    except Exception:
        if instrument is not None:
            (logs / "playback-instrumentation.log").write_text(
                playback_diagnostics(instrument.lines, feed.token, certificate or ""))
        raise
    finally:
        if instrument is not None:
            instrument.kill()
        device.raw("reverse", "--remove", f"tcp:{feed.port}")
        feed.stop()


# ------------------------------------------------------------------ release-configuration APK
def tool(*args: str, env: dict[str, str] | None = None) -> str:
    result = subprocess.run(list(args), capture_output=True, text=True, timeout=120, check=False, env=env)
    if result.returncode != 0:
        raise fail(f"{pathlib.Path(args[0]).name} exited {result.returncode}: {result.stderr.strip()[-500:]}")
    return result.stdout


def release_identity(badging: str) -> dict:
    """versionCode and versionName of `aapt2 dump badging` output for this app, refused if debuggable."""
    match = re.search(r"^package: name='([^']+)' versionCode='(\d+)' versionName='([^']+)'", badging, re.M)
    if not match or match.group(1) != es.APP_ID:
        raise fail("release APK has no readable identity for this app")
    if re.search(r"^application-debuggable", badging, re.M):
        raise fail("release APK is debuggable")
    return {"version_code": match.group(2), "version_name": match.group(3)}


def single_signer(output: str) -> str:
    signers = re.findall(r"^Signer #\d+ certificate SHA-256 digest: ([0-9a-f]{64})$", output, re.M)
    if len(signers) != 1:
        raise fail("expected exactly one verified APK signer certificate")
    return signers[0]


def sign_release(sdk: pathlib.Path, work: pathlib.Path,
                 companion: pathlib.Path | None = None) -> tuple[pathlib.Path, dict]:
    """Sign the unsigned release APK with a key generated here and deleted before returning. No Play key."""
    tools = sdk / "build-tools" / BUILD_TOOLS
    if not RELEASE_APK.is_file():
        raise fail(f"{RELEASE_APK} is not built (run gradlew assembleRelease)")
    identity = release_identity(tool(str(tools / "aapt2"), "dump", "badging", str(RELEASE_APK)))
    keystore, signed = work / "test-only.p12", work / "app-release-testsigned.apk"
    env = os.environ | {"CI_CAPTURE_PASS": secrets.token_hex(24)}
    keytool = pathlib.Path(os.environ["JAVA_HOME"]) / "bin" / "keytool"
    try:
        tool(str(keytool), "-genkeypair", "-keystore", str(keystore), "-storetype", "PKCS12", "-alias", "test",
             "-keyalg", "RSA", "-keysize", "2048", "-validity", "2", "-dname", "CN=Conspect CI test only",
             "-storepass:env", "CI_CAPTURE_PASS", env=env)
        tool(str(tools / "apksigner"), "sign", "--ks", str(keystore), "--ks-pass", "env:CI_CAPTURE_PASS",
             "--out", str(signed), str(RELEASE_APK), env=env)
        if companion is not None:
            tool(str(tools / "apksigner"), "sign", "--ks", str(keystore), "--ks-pass", "env:CI_CAPTURE_PASS",
                 "--out", str(work / "androidTest-testsigned.apk"), str(companion), env=env)
    finally:
        keystore.unlink(missing_ok=True)
    certs = tool(str(tools / "apksigner"), "verify", "--print-certs", str(signed))
    cert = single_signer(certs)
    if companion is not None and single_signer(tool(str(tools / "apksigner"), "verify", "--print-certs",
                                                    str(work / "androidTest-testsigned.apk"))) != cert:
        raise fail("companion APK signer does not match the release target")
    return signed, identity | {
        "variant": "release", "debuggable": False,
        "signer": "ephemeral test-only key generated for this run; NOT the Play upload or app signing key",
        "play_build": False, "test_certificate_sha256": cert,
        "unsigned_apk_sha256": hashlib.sha256(RELEASE_APK.read_bytes()).hexdigest(),
        "signed_apk_sha256": hashlib.sha256(signed.read_bytes()).hexdigest(),
    }


def install_release(device: Device, signed: pathlib.Path, expected_sha256: str) -> None:
    """Replace the debug pair with the release APK and prove that the installed file is that APK."""
    for package in (es.TEST_APP_ID, es.APP_ID):
        if b"Success" not in device.checked("uninstall", package):
            raise fail(f"uninstall of {package} did not report Success")
    if b"Success" not in device.checked("install", str(signed), timeout=es.INSTALL_TIMEOUT):
        raise fail("install of the release APK did not report Success")
    verify_installed_apk(device, es.APP_ID, expected_sha256)


def verify_installed_apk(device: Device, package: str, expected_sha256: str) -> None:
    paths = device.shell("pm", "path", package).splitlines()
    if len(paths) != 1 or not paths[0].startswith("package:"):
        raise fail(f"unexpected installed package paths {paths}")
    installed = device.shell("sha256sum", paths[0].removeprefix("package:")).split()
    if installed[:1] != [expected_sha256]:
        raise fail(f"installed APK for {package} differs from its verified input")


def properties(path: pathlib.Path) -> dict[str, str]:
    return dict(line.split("=", 1) for line in path.read_text().splitlines() if "=" in line)


def device_record(device: Device) -> dict:
    prop = lambda key: device.shell("getprop", key)
    return {
        "serial": SERIAL, "avd": AVD, "profile": DEVICE_PROFILE,
        "api": prop("ro.build.version.sdk"), "abi": prop("ro.product.cpu.abi"),
        "model": prop("ro.product.model"), "fingerprint": prop("ro.build.fingerprint"),
        "locale": prop("persist.sys.locale") or prop("ro.product.locale"),
        "theme": {"app": "@android:style/Theme.NoTitleBar.Fullscreen",
                  "system": device.shell("cmd", "uimode", "night")},
        "size": device.shell("wm", "size"), "density": device.shell("wm", "density"),
        "leanback": device.shell("pm", "has-feature", "android.software.leanback"),
        # `pm path` exits non-zero when the package is absent, which is a valid answer here.
        "play_services_installed": device.raw("shell", "pm", "path", "com.google.android.gms")
                                         .stdout.startswith(b"package:"),
    }


def srt_attestation(log_path: pathlib.Path, head: str) -> dict:
    """The SRT receive run as its own log proves it. Its APK is the debug one, not the captured release."""
    data = log_path.read_bytes()
    return es.srt_record(data.decode("utf-8"), head) | {
        "variant": "debug (not the captured build)", "log": SRT_LOG, "log_sha256": hashlib.sha256(data).hexdigest()}


def require_srt(record: dict, staged: pathlib.Path) -> None:
    """All required tests passed at this head, on this ABI, with the smoke's APKs and matching runner log."""
    srt = record.get("srt_messages") or {}
    smoke_apks = record["smoke"]["apk_sha256"]
    if (srt.get("result") != "passed" or srt.get("test_class") != es.SRT_TEST_CLASS
            or srt.get("tests") != sorted(es.SRT_METHODS)
            or srt.get("head_sha") != record["head_sha"] or srt.get("app_abi") != record["device"]["abi"]
            or sorted(smoke_apks) != sorted([f"{srt.get('app_apk_sha256')}  {es.APP_APK}",
                                             f"{srt.get('test_apk_sha256')}  {es.TEST_APK}"])
            or srt_attestation(staged / SRT_LOG, record["head_sha"]) != srt):
        raise fail("SRT receive qualification is not attested for this head, ABI and APK pair")


def require_attested(record: dict, staged: pathlib.Path) -> None:
    """Refuse to publish unless every provenance field is present and the staged images are the ones recorded."""
    empty: list[str] = []

    def walk(value, path: str) -> None:
        if isinstance(value, dict):
            for key, item in value.items():
                walk(item, f"{path}.{key}")
        elif value is None or value == "" or value == [] or value == {}:
            empty.append(path)

    walk(record, "provenance")
    if empty:
        raise fail(f"missing attestations: {empty}")
    if record["device"]["leanback"] != "true" or record["smoke"]["result"] != "passed":
        raise fail("leanback or smoke result not attested")
    require_srt(record, staged)
    shots = record["screenshots"]
    if [shot["file"] for shot in shots] != [f"{name}.png" for name in SHOTS]:
        raise fail("screenshot set is incomplete")
    release, playback = record["captured_build"], record["playback"]
    if (release["variant"] != "release" or release["debuggable"] is not False
            or release["signed_apk_sha256"] != playback["target_sha256"]
            or not all(re.fullmatch(r"[0-9a-f]{64}", playback[k]) for k in ("target_sha256", "test_apk_sha256"))):
        raise fail("playback target identity does not match the non-debug release build")
    playback = playback["screenshots"]
    if [shot["file"] for shot in playback] != [f"{name}.png" for name in PLAYBACK_SHOTS]:
        raise fail("playback screenshot set is incomplete")
    for shot in shots + playback:
        if hashlib.sha256((staged / shot["file"]).read_bytes()).hexdigest() != shot["sha256"]:
            raise fail(f"{shot['file']} changed after capture")


def run(out: pathlib.Path) -> None:
    if os.environ.get("GITHUB_ACTIONS") != "true":
        raise fail("this script owns and kills the adb server and emulator; it runs only on a CI runner")
    head = os.environ.get("HEAD_SHA", "")
    if not re.fullmatch(r"[0-9a-f]{40}", head):
        raise fail("HEAD_SHA must be the 40-hex commit under test")
    checkout = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=es.ROOT, text=True).strip()
    if checkout != head:
        raise fail(f"checkout {checkout} is not HEAD_SHA {head}")
    logs, evidence = out / "logs", out / "evidence"
    if evidence.exists():
        raise fail(f"{evidence} already exists")
    logs.mkdir(parents=True, exist_ok=True)
    work = pathlib.Path(tempfile.mkdtemp(prefix="conspect-tv-ci-"))
    try:
        staged = work / "evidence"
        staged.mkdir()
        record = collect(head, work, staged, logs)
        shutil.copy(logs / SRT_LOG, staged / SRT_LOG)
        require_attested(record, staged)
        (staged / "provenance.json").write_text(json.dumps(record, indent=2) + "\n")
        shutil.copy(logs / "smoke.log", staged / "smoke.log")
        shutil.move(staged, evidence)
    finally:
        shutil.rmtree(work, ignore_errors=True)  # APKs, AVD and unpublished screenshots


def collect(head: str, work: pathlib.Path, staged: pathlib.Path, logs: pathlib.Path) -> dict:
    """Own the emulator for one smoke and capture run; screenshots go to `staged`, diagnostics to `logs`."""
    sdk = pathlib.Path(os.environ["ANDROID_HOME"])
    image = properties(sdk.joinpath(*IMAGE.split(";")) / "source.properties")
    apks = work / "apks"
    es.pack(apks)
    signed, release = sign_release(sdk, work, apks / es.TEST_APK)
    os.environ["ANDROID_AVD_HOME"] = str(work / "avd")
    (work / "avd").mkdir()
    avdmanager = sdk / "cmdline-tools" / "latest" / "bin" / "avdmanager"
    # "no" answers the custom hardware profile question only.
    subprocess.run([str(avdmanager), "create", "avd", "-n", AVD, "-k", IMAGE, "-d", DEVICE_PROFILE],
                   input="no\n", text=True, timeout=120, check=True)
    device = Device(sdk)
    subprocess.run([str(device.adb), "start-server"], timeout=60, check=True)
    emulator = None
    try:
        with (work / "emulator.log").open("wb") as emulator_log:
            emulator = subprocess.Popen(
                [str(sdk / "emulator" / "emulator"), "-avd", AVD, "-port", str(PORT), "-accel", "on",
                 "-no-window", "-no-audio", "-no-boot-anim", "-no-snapshot", "-no-metrics",
                 "-gpu", "swiftshader_indirect"],
                stdout=emulator_log, stderr=subprocess.STDOUT, start_new_session=True)
            wait_for_boot(device, emulator)
            log("boot completed")
            smoke = subprocess.run(
                [sys.executable, str(es.ROOT / "scripts/emulator_smoke.py"), "smoke", str(apks),
                 "--serial", SERIAL, "--avd", AVD, "--srt-log", str(logs / SRT_LOG), "--head", head],
                capture_output=True, text=True, timeout=1500, check=False)
            (logs / "smoke.log").write_text(smoke.stdout + smoke.stderr)
            print(smoke.stdout + smoke.stderr, flush=True)
            if smoke.returncode != 0:
                raise fail("emulator_smoke.py failed (see smoke.log)")
            srt = srt_attestation(logs / SRT_LOG, head)
            install_release(device, signed, release["signed_apk_sha256"])
            idle_shots = captures(device, staged)
            playback = playback_captures(device, staged, work / "androidTest-testsigned.apk",
                                         release["signed_apk_sha256"], work / "fixture-tls", logs)
            return {
                "head_sha": head, "run_url": os.environ.get("RUN_URL", ""),
                "captured_build": release,
                "system_image": {"package": IMAGE, "revision": image.get("Pkg.Revision", "")},
                "emulator_revision": properties(sdk / "emulator" / "source.properties").get("Pkg.Revision", ""),
                "device": device_record(device),
                "smoke": {"result": "passed", "variant": "debug (not the captured build)",
                          "apk_sha256": (apks / es.CHECKSUMS).read_text().splitlines(),
                          "tests": es.EXPECTED_TESTS, "log": "smoke.log"},
                "srt_messages": srt,
                "screenshots": idle_shots,
                "playback": playback,
                "unreached_states": UNREACHED,
            }
    except BaseException:
        # Diagnostics on failure only: crash records (no general logcat) and the emulator's own output.
        if (work / "emulator.log").exists():
            (logs / "emulator.log").write_bytes((work / "emulator.log").read_bytes()[-65536:])
        if emulator is not None and emulator.poll() is None:
            try:
                (logs / "crash.log").write_bytes(
                    device.checked("logcat", "-d", "-s", "AndroidRuntime:E", timeout=30)[-65536:])
            except es.Fail as exc:
                log(f"no crash log: {exc}")
        raise
    finally:
        stop(device, emulator)


def stop(device: Device, emulator: subprocess.Popen | None) -> None:
    """Stop only what run() started."""
    if emulator is not None:
        try:
            device.raw("emu", "kill", timeout=30)
            emulator.wait(timeout=30)
        except (es.Fail, subprocess.TimeoutExpired):
            pass
        if emulator.poll() is None:
            os.killpg(emulator.pid, signal.SIGKILL)
            emulator.wait(timeout=30)
    subprocess.run([str(device.adb), "kill-server"], timeout=30, check=False)


def main(argv: list[str]) -> int:
    if len(argv) != 1:
        print("usage: ci_capture.py <out-dir>", file=sys.stderr)
        return 2
    out = pathlib.Path(argv[0])
    try:
        run(out)
    except (OSError, subprocess.SubprocessError) as exc:
        print(f"[ci-capture] FAIL[system]: {exc}", file=sys.stderr)
        return 1
    except es.Fail as exc:
        print(f"[ci-capture] FAIL[{exc.code}]: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
