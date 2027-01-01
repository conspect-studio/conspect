#!/usr/bin/env python3
"""Attach-only Android TV smoke for the Conspect Cast TV receiver (#830).

The operator owns the lifecycle. This script never starts, reconfigures, or stops an adb server or an emulator,
and it never sends `kill-server`, `start-server`, `emu kill`, or `-L`/`nodaemon` to adb. Prerequisites and the
operator's setup and teardown are in clients/androidtv/README.md.

  container:  build                         assembleDebug + assembleDebugAndroidTest
              pack <dir>                    copies exactly the two debug APKs plus SHA256SUMS
  native:     verify <dir>                  checks the transfer set and checksums
              probe --serial emulator-<port> --avd <name>
                                            read-only preflight of the named running TV emulator
              smoke <dir> --serial emulator-<port> --avd <name>
                                            attaches to the operator's server and emulator, then installs,
                                            launches, and runs the instrumented test on that serial only
                    [--srt-log <file> --head <sha>]
                                            qualification only (#834): then also runs the SRT receive class by itself
                                            and keeps its output in <file>, whatever the result
"""
from __future__ import annotations

import argparse
import hashlib
import os
import pathlib
import re
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import typing

ROOT = pathlib.Path(__file__).resolve().parent.parent

APP_APK = "app-debug.apk"
TEST_APK = "app-debug-androidTest.apk"
APKS = {
    APP_APK: ROOT / "app/build/outputs/apk/debug/app-debug.apk",
    TEST_APK: ROOT / "app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk",
}
CHECKSUMS = "SHA256SUMS"
MAX_APK_BYTES = 512 * 1024 * 1024
MAX_CHECKSUM_BYTES = 64 * 1024

APP_ID = "studio.conspect.cast.tv"
TEST_APP_ID = APP_ID + ".test"
ACTIVITY = APP_ID + "/.MainActivity"
MAIN_ACTION = "android.intent.action.MAIN"
LEANBACK = "android.intent.category.LEANBACK_LAUNCHER"
TEST_CLASS = "studio.conspect.cast.tv.TsExtractorInstrumentedTest"
EXPECTED_TESTS = 2
SRT_TEST_CLASS = "studio.conspect.cast.tv.SrtMessagesInstrumentedTest"
SRT_METHODS = frozenset({
    "theProductionSourceUsesSequencesOnEveryConnection",
    "aRealGapThatTheCounterHidesRestartsAtTheNextKeyframeOnce",
    "aSilentPeerKeepsTheReadWaitingAndCloseEndsIt",
    "aTenSecondReaderStallRecoversAtAWholeKeyframe",
    "aRefusedSetupStillPlaysThroughSrtdroid",
    "sequencesAreConsecutiveAndATimeoutIsATimeout",
})
SRT_EXPECTED_TESTS = len(SRT_METHODS)
SRT_TIMEOUT = 300
API_LEVEL = "36"
EXPECTED_ABIS = ("arm64-v8a", "x86_64")
TIMEOUT = 120
INSTALL_TIMEOUT = 300
INSTRUMENT_TIMEOUT = 900

# The only adb client environment this harness passes: the endpoint it verified, nothing inherited.
ADB_ENV_KEYS = ("PATH", "HOME", "ANDROID_HOME", "ANDROID_SDK_ROOT", "LANG")


class Fail(Exception):
    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code


def log(message: str) -> None:
    print(f"[emulator-smoke] {message}", flush=True)


# ------------------------------------------------------------------ transfer (container and native)
def read_regular(path: pathlib.Path, limit: int) -> bytes:
    """Read a regular file without following a symlink or blocking on a FIFO, with a size limit."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError as exc:
        raise Fail("non-regular", f"{path.name} cannot be opened as a regular file ({exc.strerror})") from exc
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            raise Fail("non-regular", f"{path.name} is not a regular file")
        if info.st_size > limit:
            raise Fail("size", f"{path.name} exceeds {limit} bytes")
        chunks, total = [], 0
        while True:
            chunk = os.read(fd, 1 << 20)
            if not chunk:
                break
            total += len(chunk)
            if total > limit:
                raise Fail("size", f"{path.name} grew past {limit} bytes")
            chunks.append(chunk)
        return b"".join(chunks)
    finally:
        os.close(fd)


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def verify_dir(directory: pathlib.Path) -> None:
    """Exactly the two named APKs and SHA256SUMS, all regular files, with matching checksums."""
    if not directory.is_dir() or directory.is_symlink():
        raise Fail("transfer-set", f"{directory} is not a directory")
    entries = list(directory.iterdir())
    if any(entry.is_symlink() or not (entry.is_file() or entry.is_dir()) for entry in entries):
        raise Fail("non-regular", "transfer contains a symlink, FIFO or other non-regular entry")
    if any(entry.is_dir() for entry in entries):
        raise Fail("transfer-set", "transfer contains a subdirectory")
    names = {entry.name for entry in entries}
    expected = set(APKS) | {CHECKSUMS}
    if expected - names:
        raise Fail("transfer-set", f"missing entries: {sorted(expected - names)}")
    if names - expected:
        raise Fail("transfer-set", f"extra entries: {sorted(names - expected)}")
    listed: dict[str, str] = {}
    sums = read_regular(directory / CHECKSUMS, MAX_CHECKSUM_BYTES).decode("utf-8", "strict")
    for line in sums.splitlines():
        match = re.fullmatch(r"([0-9a-f]{64})  (\S+)", line)
        if not match or match.group(2) in listed:
            raise Fail("checksum", "malformed or duplicate SHA256SUMS line")
        listed[match.group(2)] = match.group(1)
    if set(listed) != set(APKS):
        raise Fail("checksum", f"SHA256SUMS lists {sorted(listed)}, expected {sorted(APKS)}")
    for name in APKS:
        if sha256_bytes(read_regular(directory / name, MAX_APK_BYTES)) != listed[name]:
            raise Fail("checksum", f"checksum mismatch for {name}")


def pack(destination: pathlib.Path) -> None:
    for name, source in APKS.items():
        if not source.exists():
            raise Fail("pack-source", f"{name} is not built at {source} (run build)")
    if destination.exists() and any(destination.iterdir()):
        raise Fail("pack-dest", f"{destination} is not empty; pack needs an empty directory")
    destination.mkdir(parents=True, exist_ok=True)
    lines = []
    for name, source in APKS.items():
        data = read_regular(source, MAX_APK_BYTES)
        (destination / name).write_bytes(data)
        lines.append(f"{sha256_bytes(data)}  {name}\n")
    (destination / CHECKSUMS).write_text("".join(lines))
    verify_dir(destination)
    log(f"packed {destination}: {', '.join(sorted(APKS))} and {CHECKSUMS}")


def stage_private(transfer: pathlib.Path, dest: pathlib.Path) -> None:
    """Copy into an owner-only private directory and verify the copies; install only from there."""
    dest.mkdir(mode=0o700)
    for name in (APP_APK, TEST_APK, CHECKSUMS):
        data = read_regular(transfer / name, MAX_CHECKSUM_BYTES if name == CHECKSUMS else MAX_APK_BYTES)
        fd = os.open(dest / name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
    verify_dir(dest)


# ------------------------------------------------------ operator-owned server (attach, never start)
def server_endpoint() -> tuple[str, int]:
    """The operator's adb server endpoint: ADB_SERVER_SOCKET (tcp:127.0.0.1:<port>) or the default 5037.

    The port must be 1-65535 and the host loopback; anything else is refused before a socket is opened.
    """
    raw = os.environ.get("ADB_SERVER_SOCKET", "")
    if not raw:
        return "127.0.0.1", 5037
    match = re.fullmatch(r"tcp:(127\.0\.0\.1|localhost):(\d{1,5})", raw)
    if not match or not 1 <= int(match.group(2)) <= 65535:
        raise Fail("endpoint", "ADB_SERVER_SOCKET must be tcp:127.0.0.1:<port> or tcp:localhost:<port>, port 1-65535")
    return "127.0.0.1", int(match.group(2))


def adb_protocol_from_version_text(text: str) -> str:
    """Local `adb version` text -> the 4-hex server protocol the server must report, e.g. 1.0.41 -> '0029'.

    The local client needs no server for `adb version`. ADB_SERVER_VERSION (adb.h, 41 in platform-tools 35.0.2)
    is what `host:version` answers, in %04x form.
    """
    match = re.search(r"version (\d+)\.(\d+)\.(\d+)", text)
    if not match:
        raise Fail("protocol", "local adb version output has no 'version X.Y.Z' line")
    major, minor, patch = (int(part) for part in match.groups())
    if (major, minor) != (1, 0):
        raise Fail("protocol", f"unsupported adb client {major}.{minor}.{patch}; expected 1.0.x")
    return f"{patch:04x}"


def local_protocol(adb_binary: pathlib.Path) -> str:
    """Run the local client's `adb version`. It starts no server and sends no host request."""
    try:
        result = subprocess.run([str(adb_binary), "version"], env={"PATH": os.environ.get("PATH", "")},
                                capture_output=True, text=True, timeout=15, check=False)
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise Fail("prereq", f"cannot run local adb version ({exc})") from exc
    if result.returncode != 0:
        raise Fail("prereq", "local adb version failed")
    return adb_protocol_from_version_text(result.stdout)


def _recv_exact(sock: socket.socket, count: int) -> bytes:
    """Read exactly `count` bytes, handling fragmentation. A premature EOF is a protocol failure."""
    data = b""
    while len(data) < count:
        chunk = sock.recv(count - len(data))
        if not chunk:
            raise Fail("protocol", f"premature EOF after {len(data)} of {count} bytes")
        data += chunk
    return data


def smart_request(host: str, port: int, payload: str, timeout: float = 5.0) -> bytes:
    """One smart-socket request with exact-size reads. Returns the OKAY body.

    Refuses on FAIL, on a malformed status, on a non-hex or oversize length, and on a premature EOF. It sends only the
    request it is given: no start-server and no kill-server, so a dead endpoint is refused, not started.
    """
    try:
        sock = socket.create_connection((host, port), timeout=timeout)
    except OSError as exc:
        raise Fail("no-server", f"no operator-owned adb server reachable at {host}:{port} ({exc})") from exc
    with sock:
        try:
            body = payload.encode("ascii")
            sock.sendall(b"%04x" % len(body) + body)
            status = _recv_exact(sock, 4)
            if status == b"FAIL":
                length = int(_recv_exact(sock, 4).decode("ascii"), 16)
                reason = _recv_exact(sock, length).decode("utf-8", "replace")
                raise Fail("no-server", f"adb endpoint {host}:{port} refused {payload}: {reason}")
            if status != b"OKAY":
                raise Fail("protocol", f"adb endpoint answered status {status!r} to {payload}")
            length = int(_recv_exact(sock, 4).decode("ascii"), 16)
            if length > 4096:
                raise Fail("protocol", f"oversize reply ({length} bytes) to {payload}")
            return _recv_exact(sock, length)
        except ValueError as exc:
            raise Fail("protocol", f"non-hex length in reply to {payload}") from exc
        except OSError as exc:
            raise Fail("no-server", f"adb endpoint {host}:{port} dropped the connection ({exc})") from exc


def require_server(host: str, port: int, expected_protocol: str) -> str:
    """Compare the server's `host:version` (exact 4 hex) with the local client's protocol before any device call."""
    raw = smart_request(host, port, "host:version")
    if len(raw) != 4 or not re.fullmatch(rb"[0-9a-f]{4}", raw):
        raise Fail("protocol", f"host:version reply {raw!r} is not exact 4-hex")
    server = raw.decode("ascii")
    if server != expected_protocol:
        raise Fail("protocol", f"server protocol {server} does not match local client {expected_protocol}")
    return server


# -------------------------------------------------------------------- attached device checks
class Adb:
    """adb client pinned to the verified endpoint. Every device call names its serial explicitly."""

    def __init__(self, binary: pathlib.Path, endpoint: tuple[str, int], serial: str, protocol: str) -> None:
        self.binary = binary
        self.endpoint = endpoint
        self.serial = serial
        self.protocol = protocol

    def env(self) -> dict[str, str]:
        # Windows needs SystemRoot for Winsock and the user's profile for emulator console authentication.
        keys = ADB_ENV_KEYS + (("SYSTEMROOT", "USERPROFILE") if sys.platform == "win32" else ())
        env = {key: os.environ[key] for key in keys if key in os.environ}
        env["ADB_SERVER_SOCKET"] = f"tcp:{self.endpoint[0]}:{self.endpoint[1]}"
        return env

    def run(self, *args: str, timeout: int = TIMEOUT, input_text: str | None = None):
        # Re-verify the endpoint's protocol before every client call, so a server replaced mid-run is caught
        # at the next call. This narrows the window; it does not prevent an endpoint swap between the check
        # and the call, which is why the harness requires a dedicated host and no server replacement.
        require_server(self.endpoint[0], self.endpoint[1], self.protocol)
        cmd = [str(self.binary), "-s", self.serial, *args]
        try:
            return subprocess.run(cmd, env=self.env(), capture_output=True, text=True, timeout=timeout,
                                  input=input_text, check=False)
        except subprocess.TimeoutExpired as exc:
            raise Fail("timeout", f"adb {' '.join(args[:3])} exceeded {timeout}s on {self.serial}") from exc


def check_identity(adb: Adb, avd: str) -> None:
    """The serial must be a live emulator whose console reports exactly the expected AVD name."""
    state_result = adb.run("get-state", timeout=15)
    state = state_result.stdout.strip()
    if state_result.returncode != 0:
        raise Fail("serial", f"cannot query state for {adb.serial}: {state_result.stderr.strip() or state!r}")
    if state != "device":
        raise Fail("serial", f"{adb.serial} is not an attached device (state {state!r})")
    console_result = adb.run("emu", "avd", "name", timeout=15)
    if console_result.returncode != 0:
        raise Fail("identity", f"cannot read AVD name from {adb.serial}: {console_result.stderr.strip() or 'adb failed'}")
    console = console_result.stdout.splitlines()
    names = [line.strip() for line in console if line.strip() not in ("", "OK")]
    if not names or names[0] != avd:
        raise Fail("identity", f"{adb.serial} reports AVD {names[:1]!r}, expected {avd!r}")


def check_device(adb: Adb) -> None:
    """Boot completed, Android TV features present (Leanback), and an expected ABI and API level."""
    boot_result = adb.run("shell", "getprop", "sys.boot_completed")
    boot = boot_result.stdout.strip()
    if boot_result.returncode != 0:
        raise Fail("boot", f"cannot query boot state on {adb.serial}: {boot_result.stderr.strip() or 'adb failed'}")
    if boot != "1":
        raise Fail("boot", f"sys.boot_completed is {boot!r} on {adb.serial}")
    api_result = adb.run("shell", "getprop", "ro.build.version.sdk")
    api = api_result.stdout.strip()
    if api_result.returncode != 0:
        raise Fail("identity", f"cannot query Android API on {adb.serial}: {api_result.stderr.strip() or 'adb failed'}")
    if api != API_LEVEL:
        raise Fail("identity", f"device API {api!r} is not {API_LEVEL}")
    abi_result = adb.run("shell", "getprop", "ro.product.cpu.abi")
    abi = abi_result.stdout.strip()
    if abi_result.returncode != 0:
        raise Fail("identity", f"cannot query ABI on {adb.serial}: {abi_result.stderr.strip() or 'adb failed'}")
    if abi not in EXPECTED_ABIS:
        raise Fail("identity", f"device ABI {abi!r} is not one of {EXPECTED_ABIS}")
    leanback_result = adb.run("shell", "pm", "has-feature", "android.software.leanback")
    leanback = leanback_result.stdout.strip()
    # Package Manager emits false and exits 1 when the feature is absent.
    if leanback == "false" and leanback_result.returncode in (0, 1):
        raise Fail("feature", f"{adb.serial} does not report android.software.leanback")
    if leanback_result.returncode != 0:
        raise Fail("feature", f"cannot query Leanback feature on {adb.serial}: {leanback_result.stderr.strip() or 'adb failed'}")
    if leanback != "true":
        raise Fail("feature", f"{adb.serial} does not report android.software.leanback")


def check_app_identity(adb: Adb) -> None:
    """Check installed app package and Leanback entry point without launching or modifying it."""
    result = adb.run("shell", "cmd", "package", "resolve-activity", "--brief",
                     "-a", MAIN_ACTION, "-c", LEANBACK, "-p", APP_ID)
    lines = [line.strip() for line in result.stdout.splitlines() if line.strip()]
    if result.returncode != 0 or not lines or lines[-1] != ACTIVITY:
        raise Fail("app-identity", f"Leanback launcher resolved to {lines[-1:] or 'nothing'}, expected {ACTIVITY}")


def attach(serial: str, avd: str, adb_binary: pathlib.Path) -> Adb:
    """Validate a local endpoint and explicitly selected emulator, preserving checks before each ADB call."""
    match = re.fullmatch(r"emulator-(\d{4,5})", serial)
    if not match or int(match.group(1)) % 2 != 0:
        raise Fail("serial", "serial must be emulator-<even console port>, e.g. emulator-5554")
    host, port = server_endpoint()
    if not adb_binary.is_file():
        raise Fail("prereq", f"adb not found at {adb_binary} (set ANDROID_HOME to the SDK root)")
    protocol = local_protocol(adb_binary)
    server = require_server(host, port, protocol)
    log(f"operator-owned adb server at {host}:{port} reports protocol {server}, matching the local client")
    adb = Adb(adb_binary, (host, port), serial, protocol)
    check_identity(adb, avd)
    check_device(adb)
    return adb


def probe(serial: str, avd: str, adb_binary: pathlib.Path) -> None:
    """Read-only validation of an explicitly selected, already-running Android TV emulator."""
    adb = attach(serial, avd, adb_binary)
    check_app_identity(adb)
    log(f"probe OK: {serial} is AVD {avd}, booted Android API {API_LEVEL}, Leanback present, {ACTIVITY} resolves")


def install(adb: Adb, staged: pathlib.Path) -> None:
    for name in (APP_APK, TEST_APK):
        result = adb.run("install", "-r", str(staged / name), timeout=INSTALL_TIMEOUT)
        if result.returncode != 0 or "Success" not in (result.stdout + result.stderr):
            raise Fail("install", f"install of {name} failed on {adb.serial}")


def launch(adb: Adb) -> None:
    """Resolve the Leanback launcher for this app, then start exactly that component and check it is resumed."""
    resolved = adb.run("shell", "cmd", "package", "resolve-activity", "--brief",
                       "-a", MAIN_ACTION, "-c", LEANBACK, "-p", APP_ID)
    lines = [line.strip() for line in resolved.stdout.splitlines() if line.strip()]
    if resolved.returncode != 0 or not lines or lines[-1] != ACTIVITY:
        raise Fail("launch-resolve", f"Leanback launcher resolved to {lines[-1:] or 'nothing'}, expected {ACTIVITY}")
    started = adb.run("shell", "am", "start", "-W", "-n", ACTIVITY)
    if started.returncode != 0 or not re.search(r"^Status: ok$", started.stdout, re.M):
        raise Fail("launch-start", f"am start did not report Status: ok for {ACTIVITY}")
    dump = adb.run("shell", "dumpsys", "activity", "activities").stdout
    if not any(re.search(r"(mResumedActivity|topResumedActivity).*" + re.escape(ACTIVITY) + r"\b", line)
               for line in dump.splitlines()):
        raise Fail("launch-foreground", f"{ACTIVITY} is not the resumed activity")


def parse_instrument(out: str, rc: int, expected: int = EXPECTED_TESTS) -> int:
    """Accept only a clean run: exit 0, final INSTRUMENTATION_CODE: -1, no failure records, exactly the expected count."""
    if rc != 0:
        raise Fail("instrument-transport", f"adb shell exited {rc} during instrumentation")
    lines = [line.rstrip("\r") for line in out.splitlines()]
    non_empty = [line.strip() for line in lines if line.strip()]
    if not non_empty or non_empty[-1] != "INSTRUMENTATION_CODE: -1":
        raise Fail("instrument-no-final", "final INSTRUMENTATION_CODE: -1 is missing")
    if any(line.startswith(("INSTRUMENTATION_FAILED", "FAILURES!!!")) or line.strip() == "INSTRUMENTATION_STATUS_CODE: -2"
           for line in lines):
        raise Fail("instrument-failure", "instrumentation reported a test or runner failure")
    counts = [int(m.group(1)) for line in lines
              if (m := re.fullmatch(r"OK \((\d+) tests?\)", line.strip()))]
    if counts != [expected]:
        raise Fail("instrument-count", f"expected exactly OK ({expected} tests), got {counts}")
    passed = sum(1 for line in lines if line.strip() == "INSTRUMENTATION_STATUS_CODE: 0")
    if passed != expected:
        raise Fail("instrument-count", f"{passed} passing status records, expected {expected}")
    return counts[0]


def instrument(adb: Adb) -> int:
    result = adb.run("shell", "am", "instrument", "-w", "-r", "-e", "class", TEST_CLASS,
                     f"{TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner", timeout=INSTRUMENT_TIMEOUT)
    return parse_instrument(result.stdout, result.returncode)


# ------------------------------------------------------ SRT receive qualification (#834), capture runs only
class SrtQualification(typing.NamedTuple):
    log: pathlib.Path  # written for every run of the class, passed or not
    head: str  # the commit the caller verified the APKs were built from


def parse_srt(out: str, rc: int) -> list[str]:
    """Every required test name, with exactly one start and pass per method of this class."""
    parse_instrument(out, rc, SRT_EXPECTED_TESTS)
    passed, fields = [], {}
    active = None
    finished = False
    measured = False
    pending_metric = False
    for line in (raw.rstrip("\r") for raw in out.splitlines()):
        if pending_metric:
            if line != "INSTRUMENTATION_STATUS_CODE: 2":
                raise Fail("instrument-status", "unterminated SRT stall measurement")
            pending_metric = False
            measured = True
            continue
        if line.startswith("INSTRUMENTATION_STATUS: srt_stall="):
            metric = re.fullmatch(r"INSTRUMENTATION_STATUS: srt_stall=(\d{1,10}),(\d{1,10}),(\d{1,12})", line)
            if measured or fields or active != "aTenSecondReaderStallRecoversAtAWholeKeyframe" or not metric:
                raise Fail("instrument-status", "unexpected SRT stall measurement")
            sent, restart, growth = map(int, metric.groups())
            if sent * 7 * 188 <= 2 * 1024 * 1024 or restart <= 11 or restart % 10 or growth > 16 * 1024 * 1024:
                raise Fail("instrument-status", "invalid SRT stall load, restart or heap growth")
            pending_metric = True
            continue
        if finished and line.strip():
            raise Fail("instrument-status", "unexpected output after the SRT runner finished")
        if line.startswith("INSTRUMENTATION_CODE:"):
            if line.strip() != "INSTRUMENTATION_CODE: -1":
                raise Fail("instrument-status", "unexpected SRT runner exit code")
            finished = True
            continue
        if line.startswith(("INSTRUMENTATION_RESULT: shortMsg=", "INSTRUMENTATION_RESULT: longMsg=")):
            raise Fail("instrument-status", "SRT runner reported an instrumentation error")
        if match := re.match(r"INSTRUMENTATION_STATUS: (class|test|numtests)=(.*)$", line):
            if match.group(1) in fields:
                raise Fail("instrument-status", f"duplicate SRT status field: {match.group(1)}")
            fields[match.group(1)] = match.group(2)
        elif match := re.match(r"INSTRUMENTATION_STATUS_CODE: (-?\d+)$", line):
            if match.group(1) not in ("0", "1") or fields.get("class") != SRT_TEST_CLASS or not fields.get("test"):
                raise Fail("instrument-status", f"status {match.group(1)} of {fields} is not a start or pass of {SRT_TEST_CLASS}")
            if fields.get("numtests") != str(SRT_EXPECTED_TESTS):
                raise Fail("instrument-count", "SRT runner reported an inconsistent test count")
            if match.group(1) == "1":
                if active is not None:
                    raise Fail("instrument-status", "SRT test started before the previous test finished")
                active = fields["test"]
            else:
                if active != fields["test"]:
                    raise Fail("instrument-status", "SRT pass does not match its start")
                passed.append(active)
                active = None
            fields = {}
        elif line.startswith("INSTRUMENTATION_STATUS_CODE:"):
            raise Fail("instrument-status", "malformed SRT status code")
    if not measured or not finished or active is not None or fields:
        raise Fail("instrument-status", "unfinished SRT status record")
    if set(passed) != SRT_METHODS:
        raise Fail("instrument-count", f"the passing tests are not {SRT_EXPECTED_TESTS} different ones: {passed}")
    return sorted(passed)


def installed_abi(adb: Adb) -> str:
    """The ABI whose native libraries the installed app runs with; it must be the device's own."""
    device = adb.run("shell", "getprop", "ro.product.cpu.abi").stdout.strip()
    dump = adb.run("shell", "dumpsys", "package", APP_ID)
    found = re.findall(r"^\s*primaryCpuAbi=(\S+)\s*$", dump.stdout, re.M)
    if dump.returncode != 0 or device not in EXPECTED_ABIS or found != [device]:
        raise Fail("app-abi", f"{APP_ID} is installed for {found or 'no ABI'}, expected [{device!r}]")
    return device


SRT_LOG_HEADER = ("test_class", "head_sha", "app_abi", "app_apk_sha256", "test_apk_sha256", "exit")


def srt_messages(adb: Adb, srt: SrtQualification, digests: dict[str, str]) -> list[str]:
    """Run the class by itself and keep its output before judging it."""
    abi = installed_abi(adb)
    try:
        result = adb.run("shell", "am", "instrument", "-w", "-r", "-e", "class", SRT_TEST_CLASS,
                         f"{TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner", timeout=SRT_TIMEOUT)
        out, status, late = result.stdout, str(result.returncode), None
    except Fail as exc:
        cause = exc.__cause__
        if not isinstance(cause, subprocess.TimeoutExpired):
            raise
        out, status, late = cause.output or "", "timeout", exc
        out = out.decode("utf-8", "replace") if isinstance(out, bytes) else out
    values = (SRT_TEST_CLASS, srt.head, abi, digests[APP_APK], digests[TEST_APK], status)
    header = "".join(f"{key}: {value}\n" for key, value in zip(SRT_LOG_HEADER, values))
    srt.log.write_text(header + "\n" + out)
    if late is not None:
        raise late
    return parse_srt(out, int(status))


def srt_record(text: str, head: str) -> dict:
    """What a kept log proves, judged again from the log alone; anything but a pass at [head] is refused."""
    header, _, out = text.partition("\n\n")
    pairs = [line.partition(": ") for line in header.splitlines()]
    fields = {key: value for key, _, value in pairs}
    if tuple(key for key, _, _ in pairs) != SRT_LOG_HEADER or fields["test_class"] != SRT_TEST_CLASS:
        raise Fail("srt-log", "not a log of the SRT receive class")
    if fields["head_sha"] != head or not re.fullmatch(r"[0-9a-f]{40}", head):
        raise Fail("srt-log", f"the log is of {fields['head_sha']}, not {head}")
    if not fields["exit"].isdigit():
        raise Fail("timeout", "the SRT receive class did not finish")
    tests = parse_srt(out, int(fields.pop("exit")))
    return {"result": "passed", "tests": tests} | fields


def smoke(transfer: pathlib.Path, serial: str, avd: str, adb_binary: pathlib.Path,
          srt: SrtQualification | None = None) -> None:
    verify_dir(transfer)
    adb = attach(serial, avd, adb_binary)
    log(f"attached {serial}: AVD {avd}, boot completed, Leanback present")
    with tempfile.TemporaryDirectory(prefix="conspect-tv-apks-") as tmp:
        staged = pathlib.Path(tmp) / "apks"
        stage_private(transfer, staged)
        digests = {name: sha256_bytes(read_regular(staged / name, MAX_APK_BYTES)) for name in APKS}
        install(adb, staged)
    log("installed the staged APKs on the named serial")
    launch(adb)
    log(f"resumed {ACTIVITY} via MAIN + LEANBACK_LAUNCHER")
    count = instrument(adb)
    log(f"instrumentation OK: {count} tests in {TEST_CLASS}; smoke OK on {serial}")
    if srt is not None:
        names = srt_messages(adb, srt, digests)
        log(f"SRT receive OK: {len(names)} tests in {SRT_TEST_CLASS} on {serial}")


def build() -> None:
    gradlew = ROOT / "gradlew"
    result = subprocess.run([sys.executable, "-B", str(ROOT / "scripts" / "gradle_retry.py"),
                             str(gradlew), "--no-daemon", "assembleDebug", "assembleDebugAndroidTest"],
                            cwd=ROOT, check=False)
    if result.returncode != 0:
        raise Fail("build", "gradle assembleDebug assembleDebugAndroidTest failed")
    for name, source in APKS.items():
        if not source.exists():
            raise Fail("build", f"{name} missing after build")
    log("built both debug APKs")


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Attach-only Conspect Cast TV emulator smoke (#830)")
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("build")
    sub.add_parser("pack").add_argument("dir")
    sub.add_parser("verify").add_argument("dir")
    probe_parser = sub.add_parser("probe", help="read-only preflight of an already-running local TV emulator")
    probe_parser.add_argument("--serial", required=True)
    probe_parser.add_argument("--avd", required=True)
    smoke_parser = sub.add_parser("smoke")
    smoke_parser.add_argument("dir")
    smoke_parser.add_argument("--serial", required=True)
    smoke_parser.add_argument("--avd", required=True)
    smoke_parser.add_argument("--srt-log", type=pathlib.Path, help="qualification only: run the SRT receive class, keep its output here")
    smoke_parser.add_argument("--head", default="", help="40-hex commit of the APKs, recorded in --srt-log")
    args = parser.parse_args(argv)
    srt = None
    if args.command == "smoke" and (args.srt_log or args.head):
        if not args.srt_log or not re.fullmatch(r"[0-9a-f]{40}", args.head):
            parser.error("--srt-log and --head <40-hex commit> go together")
        srt = SrtQualification(args.srt_log, args.head)
    try:
        if args.command == "build":
            build()
        elif args.command == "pack":
            pack(pathlib.Path(args.dir))
        elif args.command == "verify":
            verify_dir(pathlib.Path(args.dir))
            log("transfer verified")
        elif args.command == "probe":
            sdk = pathlib.Path(os.environ.get("ANDROID_HOME") or os.environ.get("ANDROID_SDK_ROOT") or "")
            probe(args.serial, args.avd, sdk / "platform-tools" / "adb")
        else:
            sdk = pathlib.Path(os.environ.get("ANDROID_HOME") or os.environ.get("ANDROID_SDK_ROOT") or "")
            smoke(pathlib.Path(args.dir), args.serial, args.avd, sdk / "platform-tools" / "adb", srt)
    except Fail as exc:
        print(f"[emulator-smoke] FAIL[{exc.code}]: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
