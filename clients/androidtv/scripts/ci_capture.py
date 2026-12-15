#!/usr/bin/env python3
"""Screenshot evidence from the real app on a CI-owned Android TV emulator (#838).

For a disposable GitHub-hosted runner only. Unlike the attach-only `emulator_smoke.py`, this script OWNS the adb
server and the emulator it starts, and stops both when it exits. Never run it on an operator or shared host.

It installs no SDK package and accepts no licence. It creates an AVD from an already installed official image,
boots it within a deadline, runs `emulator_smoke.py` (install, launch, instrumentation) against it, then captures
the running app with `adb screencap`. Nothing is rendered, edited or mocked here.

  ci_capture.py <out-dir>     needs ANDROID_HOME and HEAD_SHA, and built debug APKs
"""
from __future__ import annotations

import hashlib
import json
import os
import pathlib
import re
import signal
import struct
import subprocess
import sys
import tempfile
import time
import zlib

import emulator_smoke as es

IMAGE = "system-images;android-36;android-tv;x86_64"
AVD = "conspect-tv-ci"
DEVICE_PROFILE = "tv_1080p"
PORT = 5554
SERIAL = f"emulator-{PORT}"
BOOT_DEADLINE = 600
RENDER_DEADLINE = 90
IDLE_TEXT = "Cast from Conspect to this TV"
CAST_LAUNCH = "com.google.android.gms.cast.tv.action.LAUNCH"
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
MIN_LIT_PIXELS = 500
UNREACHED = [
    "Player surface (SRT and HLS): needs a real Cast sender's LOAD and a running Conspect engine.",
    "Track menu: opens only while a player with selectable tracks exists.",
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
    previous, lit = bytearray(stride), 0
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
        lit += sum(1 for x in range(0, stride, bpp) if max(row[x:x + 3]) > 127)
        previous = row
    return width, height, lit


def resumed_component(dump: str) -> str:
    """The resumed activity component in `dumpsys activity activities`, or ''."""
    match = re.search(r"(?:topResumedActivity|mResumedActivity)\b.*?\s([\w.]+/[\w.$]+)", dump)
    return match.group(1) if match else ""


def shows_idle_screen(hierarchy: str) -> bool:
    """A uiautomator dump in which this app, not another package or a system dialog, draws its idle text."""
    return any(IDLE_TEXT in node and f'package="{es.APP_ID}"' in node
               for node in re.findall(r"<node\b[^>]*>", hierarchy))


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

    def shell(self, *args: str, timeout: int = 60) -> str:
        return self.raw("shell", *args, timeout=timeout).stdout.decode("utf-8", "replace").strip()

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


def capture_app(device: Device, out: pathlib.Path, name: str, how: str) -> dict:
    """Wait until this app draws its idle screen, then take one screencap with the foreground checked around it."""
    deadline, why = time.monotonic() + RENDER_DEADLINE, "never checked"
    while time.monotonic() < deadline:
        time.sleep(3)
        before = device.foreground()
        device.shell("uiautomator", "dump", "/sdcard/ui.xml")
        hierarchy = device.shell("cat", "/sdcard/ui.xml")
        device.shell("rm", "-f", "/sdcard/ui.xml")
        if before != es.ACTIVITY or not shows_idle_screen(hierarchy):
            why = f"foreground {before!r}, idle text not on screen"
            continue
        data = device.raw("exec-out", "screencap", "-p").stdout
        width, height, lit = png_stats(data)
        after = device.foreground()
        if after != es.ACTIVITY or lit < MIN_LIT_PIXELS or width <= height:
            why = f"foreground {after!r}, {width}x{height}, {lit} lit pixels"
            continue
        (out / f"{name}.png").write_bytes(data)
        log(f"captured {name}.png {width}x{height}")
        return {"file": f"{name}.png", "state": how, "foreground": after, "width": width, "height": height,
                "lit_pixels": lit, "sha256": hashlib.sha256(data).hexdigest()}
    raise fail(f"{name}: {why}")


def captures(device: Device, out: pathlib.Path) -> list[dict]:
    shots = []
    device.shell("am", "force-stop", es.APP_ID)
    device.shell("am", "start", "-W", "-n", es.ACTIVITY)
    shots.append(capture_app(device, out, "01-idle-cold-start", "cold start of the Leanback launcher activity"))

    device.shell("input", "keyevent", "KEYCODE_HOME")
    time.sleep(8)
    if device.foreground() == es.ACTIVITY:
        log("HOME did not leave the app; the resumed state is not captured")
    else:
        device.shell("am", "start", "-W", "-n", es.ACTIVITY)
        shots.append(capture_app(device, out, "02-idle-resumed", "returned to the app from system home"))

    device.shell("am", "force-stop", es.APP_ID)
    device.shell("am", "start", "-W", "-a", CAST_LAUNCH, "-c", "android.intent.category.DEFAULT", "-n", es.ACTIVITY)
    shots.append(capture_app(device, out, "03-idle-cast-launch",
                             "cold start by the Cast TV LAUNCH intent (no sender, no LOAD)"))
    return shots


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
        "play_services_installed": device.shell("pm", "path", "com.google.android.gms").startswith("package:"),
    }


def run(out: pathlib.Path) -> None:
    if os.environ.get("GITHUB_ACTIONS") != "true":
        raise fail("this script owns and kills the adb server and emulator; it runs only on a CI runner")
    head = os.environ.get("HEAD_SHA", "")
    if not re.fullmatch(r"[0-9a-f]{40}", head):
        raise fail("HEAD_SHA must be the 40-hex commit under test")
    checkout = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=es.ROOT, text=True).strip()
    if checkout != head:
        raise fail(f"checkout {checkout} is not HEAD_SHA {head}")
    sdk = pathlib.Path(os.environ["ANDROID_HOME"])
    image_dir = sdk.joinpath(*IMAGE.split(";"))
    image = properties(image_dir / "source.properties")
    out.mkdir(parents=True, exist_ok=True)
    work = pathlib.Path(tempfile.mkdtemp(prefix="conspect-tv-ci-"))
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
            apks = work / "apks"
            es.pack(apks)
            smoke = subprocess.run(
                [sys.executable, str(es.ROOT / "scripts/emulator_smoke.py"), "smoke", str(apks),
                 "--serial", SERIAL, "--avd", AVD],
                capture_output=True, text=True, timeout=1500, check=False)
            (out / "smoke.log").write_text(smoke.stdout + smoke.stderr)
            print(smoke.stdout + smoke.stderr, flush=True)
            record = {
                "head_sha": head, "run_url": os.environ.get("RUN_URL", ""),
                "apk_sha256": (apks / es.CHECKSUMS).read_text().split("\n")[:2],
                "system_image": {"package": IMAGE, "revision": image.get("Pkg.Revision", "")},
                "emulator_revision": properties(sdk / "emulator" / "source.properties").get("Pkg.Revision", ""),
                "device": device_record(device),
                # A failed smoke still records what the app shows; the job fails after the capture.
                "smoke": {"result": "passed" if smoke.returncode == 0 else "failed",
                          "expected_tests": es.EXPECTED_TESTS, "log": "smoke.log"},
                "screenshots": captures(device, out),
                "unreached_states": UNREACHED,
            }
            (out / "provenance.json").write_text(json.dumps(record, indent=2) + "\n")
            if smoke.returncode != 0:
                raise fail("emulator_smoke.py failed (see smoke.log)")
    except BaseException:
        # Diagnostics on failure only: crash records (no general logcat) and the emulator's own output.
        if (work / "emulator.log").exists():
            (out / "emulator.log").write_bytes((work / "emulator.log").read_bytes()[-65536:])
        if emulator is not None and emulator.poll() is None:
            try:
                crash = device.raw("logcat", "-d", "-s", "AndroidRuntime:E", timeout=30).stdout
                (out / "crash.log").write_bytes(crash[-65536:])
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
    try:
        run(pathlib.Path(argv[0]))
    except es.Fail as exc:
        print(f"[ci-capture] FAIL[{exc.code}]: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
