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
import re
import secrets
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time
import xml.etree.ElementTree as ElementTree
import zlib

import emulator_smoke as es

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


def sign_release(sdk: pathlib.Path, work: pathlib.Path) -> tuple[pathlib.Path, dict]:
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
    finally:
        keystore.unlink(missing_ok=True)
    certs = tool(str(tools / "apksigner"), "verify", "--print-certs", str(signed))
    cert = re.search(r"certificate SHA-256 digest: ([0-9a-f]{64})", certs)
    if not cert:
        raise fail("apksigner reported no signer certificate")
    return signed, identity | {
        "variant": "release", "debuggable": False,
        "signer": "ephemeral test-only key generated for this run; NOT the Play upload or app signing key",
        "play_build": False, "test_certificate_sha256": cert.group(1),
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
    paths = device.shell("pm", "path", es.APP_ID).splitlines()
    if len(paths) != 1 or not paths[0].startswith("package:"):
        raise fail(f"unexpected installed package paths {paths}")
    installed = device.shell("sha256sum", paths[0].removeprefix("package:")).split()
    if installed[:1] != [expected_sha256]:
        raise fail("installed APK is not the signed release APK")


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
    shots = record["screenshots"]
    if [shot["file"] for shot in shots] != [f"{name}.png" for name in SHOTS]:
        raise fail("screenshot set is incomplete")
    for shot in shots:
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
    signed, release = sign_release(sdk, work)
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
            (logs / "smoke.log").write_text(smoke.stdout + smoke.stderr)
            print(smoke.stdout + smoke.stderr, flush=True)
            if smoke.returncode != 0:
                raise fail("emulator_smoke.py failed (see smoke.log)")
            install_release(device, signed, release["signed_apk_sha256"])
            return {
                "head_sha": head, "run_url": os.environ.get("RUN_URL", ""),
                "captured_build": release,
                "system_image": {"package": IMAGE, "revision": image.get("Pkg.Revision", "")},
                "emulator_revision": properties(sdk / "emulator" / "source.properties").get("Pkg.Revision", ""),
                "device": device_record(device),
                "smoke": {"result": "passed", "variant": "debug (not the captured build)",
                          "apk_sha256": (apks / es.CHECKSUMS).read_text().splitlines(),
                          "tests": es.EXPECTED_TESTS, "log": "smoke.log"},
                "screenshots": captures(device, staged),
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
