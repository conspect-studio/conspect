#!/usr/bin/env python3
"""Opt-in local Android TV emulator smoke for the Conspect Cast TV receiver (#830).

Python stdlib only. Two sides; no ADB or emulator port crosses the host boundary:
  container: build, then pack <dir>        copies exactly the two debug APKs plus SHA256SUMS
  native:    doctor, then run <dir>        verifies the transfer, boots an owned emulator, installs, launches,
                                           runs the instrumented test, then tears down only what it started
Not run by CI or Gradle sync.
"""
from __future__ import annotations

import argparse
import hashlib
import os
import pathlib
import platform
import re
import shutil
import signal
import socket
import stat
import subprocess
import sys
import time
import uuid

ROOT = pathlib.Path(__file__).resolve().parent.parent
RUN_BASE = ROOT / ".emu-run"

APP_APK = "app-debug.apk"
TEST_APK = "app-debug-androidTest.apk"
APKS = {
    APP_APK: ROOT / "app/build/outputs/apk/debug/app-debug.apk",
    TEST_APK: ROOT / "app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk",
}
CHECKSUMS = "SHA256SUMS"

APP_ID = "studio.conspect.cast.tv"
TEST_APP_ID = APP_ID + ".test"
ACTIVITY = APP_ID + "/.MainActivity"
MAIN_ACTION = "android.intent.action.MAIN"
LEANBACK = "android.intent.category.LEANBACK_LAUNCHER"
TEST_CLASS = "studio.conspect.cast.tv.TsExtractorInstrumentedTest"
EXPECTED_TESTS = 2
API_LEVEL = "36"

# Official Android TV images (catalog sys-img2-3.xml). ABI must match the image.
HOST_IMAGES = {
    "darwin-arm64": ("system-images;android-36;android-tv;arm64-v8a", "arm64-v8a"),
    "linux-x86_64": ("system-images;android-36;android-tv;x86_64", "x86_64"),
}

# Inherited routing that must never reach the owned adb server, client or emulator.
# Inherited variables that could redirect or widen adb routing. Dropped from every child.
ROUTING_VARS = (
    "ADB_SERVER_SOCKET", "ANDROID_SERIAL", "ANDROID_ADB_SERVER_PORT", "ANDROID_ADB_SERVER_ADDRESS",
    "ANDROID_ADB_SERVER_HOST", "ADBHOST", "ADB_TRACE", "ADB_VENDOR_KEYS", "ADB_LIBUSB", "ADB_MDNS_OPENSCREEN",
    "ADB_LOCAL_TRANSPORT_MAX_PORT", "ADB_MDNS_AUTO_CONNECT", "ANDROID_LOG_TAGS",
)
# Owned-server policy. platform-tools-35.0.2 client/main.cpp gates USB (line 139), mDNS (135) and the emulator
# scanner (149) on the exact value "0"; setting all three off leaves the emulator's own `emulator:<port>`
# notification (adb.cpp) as the only registration path. ADB_LIBUSB is NOT a disable switch; it selects a backend.
SERVER_ENV = {"ADB_USB": "0", "ADB_MDNS": "0", "ADB_EMU": "0"}
QUALIFIED_PLATFORM_TOOLS = "35.0.2"

BOOT_TIMEOUT = 240.0
FOREGROUND_TIMEOUT = 30.0
INSTRUMENT_TIMEOUT = 900.0
TOOL_TIMEOUT = 60.0
AVD_TIMEOUT = 600.0
INSTALL_TIMEOUT = 300.0


class Fail(Exception):
    """A harness failure with a stable code, so each finding maps to one distinct cause."""

    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code


def log(message: str) -> None:
    print(f"[emulator-smoke] {message}", flush=True)


def clean_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if k not in ROUTING_VARS}
    env.update(extra or {})
    return env


def host_kind() -> str:
    system, machine = platform.system(), platform.machine()
    if system == "Darwin" and machine == "arm64":
        return "darwin-arm64"
    if system == "Linux" and machine == "x86_64":
        return "linux-x86_64"
    if system == "Linux" and machine in ("aarch64", "arm64"):
        return "linux-arm64"
    return "unsupported"


def sdk_tools() -> dict[str, pathlib.Path]:
    sdk = pathlib.Path(os.environ.get("ANDROID_HOME") or ROOT / ".sdk")
    return {
        "emulator": sdk / "emulator" / "emulator",
        "adb": sdk / "platform-tools" / "adb",
        "avdmanager": sdk / "cmdline-tools" / "latest" / "bin" / "avdmanager",
    }


def run(cmd, *, env, timeout, input_text=None, cwd=None) -> subprocess.CompletedProcess:
    """Run one bounded subprocess. A timeout kills it and fails closed with code 'timeout'."""
    name = pathlib.Path(cmd[0]).name
    try:
        return subprocess.run(
            [str(c) for c in cmd], env=env, input=input_text, capture_output=True, text=True,
            timeout=timeout, start_new_session=True, cwd=cwd,
        )
    except subprocess.TimeoutExpired as exc:
        raise Fail("timeout", f"{name} {' '.join(map(str, cmd[1:3]))} exceeded {timeout:.0f}s") from exc
    except OSError as exc:
        raise Fail("tool", f"cannot run {name}: {exc.strerror}") from exc


class Owned:
    """A child this run started. Stop() signals only its own process group, then reaps it."""

    def __init__(self, cmd, *, env, log_path: pathlib.Path) -> None:
        self.log_path = log_path
        self._log = open(log_path, "w")
        self.proc = subprocess.Popen(
            [str(c) for c in cmd], env=env, stdout=self._log, stderr=subprocess.STDOUT, start_new_session=True,
        )
        self.pid = self.proc.pid

    def alive(self) -> bool:
        return self.proc.poll() is None

    def stop(self, grace: float = 10.0) -> int | None:
        if self.proc.poll() is None:
            _signal_group(self.pid, signal.SIGTERM)
            try:
                self.proc.wait(grace)
            except subprocess.TimeoutExpired:
                _signal_group(self.pid, signal.SIGKILL)
                self.proc.wait(10)
        self._log.close()
        return self.proc.returncode


def _signal_group(pid: int, sig: int) -> None:
    try:
        os.killpg(pid, sig)
    except ProcessLookupError:
        pass


class Adb:
    """adb client pinned to the owned server socket. Mutating calls need an identity-verified serial."""

    def __init__(self, binary: str, server_port: int, serial: str) -> None:
        self.binary = binary
        self.server_port = server_port
        self.serial = serial
        self.verified = False

    def env(self) -> dict[str, str]:
        # Client: never auto-start or discover; talk only to the owned numeric loopback server.
        return clean_env({"ADB_SERVER_SOCKET": f"tcp:127.0.0.1:{self.server_port}"})

    def call(self, *args: str, timeout: float = TOOL_TIMEOUT, input_text=None):
        return run([self.binary, *args], env=self.env(), timeout=timeout, input_text=input_text)

    def dev(self, *args: str, timeout: float = TOOL_TIMEOUT):
        """Read-only or console query scoped to the owned serial."""
        return self.call("-s", self.serial, *args, timeout=timeout)

    def mutate(self, *args: str, timeout: float = TOOL_TIMEOUT):
        """Device-mutating call. Refused until the owned AVD identity has been verified."""
        if not self.verified:
            raise Fail("identity", "refusing a device-mutating command before identity verification")
        return self.dev(*args, timeout=timeout)


def _hold(port: int) -> socket.socket | None:
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        sock.bind(("127.0.0.1", port))
    except OSError:
        sock.close()
        return None
    return sock


def reserve_ports(bases=range(5554, 5680, 2), servers=range(37037, 37137)) -> tuple[int, int]:
    """Find a free console/adb pair (console, console+1) and a free adb server port, all on loopback.

    The probes are released before the children bind, so a rare race remains; a lost race then fails
    closed when the emulator or adb server exits (emulator-exit / adb-server), never by reusing a port.
    """
    server_socket, server_port = None, None
    for port in servers:
        server_socket = _hold(port)
        if server_socket is not None:
            server_port = port
            break
    if server_socket is None:
        raise Fail("ports", "no free adb server port in the candidate range")
    try:
        for base in bases:
            held = []
            for port in (base, base + 1):
                sock = _hold(port)
                if sock is None:
                    break
                held.append(sock)
            try:
                if len(held) == 2:
                    return base, server_port
            finally:
                for sock in held:
                    sock.close()
        raise Fail("ports", "no free console/adb port pair in the candidate range")
    finally:
        server_socket.close()


def wait_for(deadline: float, check, code: str, what: str, step: float = 2.0):
    """Poll `check` until it returns a truthy value or the monotonic deadline passes."""
    while True:
        result = check()
        if result:
            return result
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise Fail(code, f"{what} not reached before the deadline")
        time.sleep(min(step, remaining))


def parse_server_status_text(text: str) -> dict[str, str]:
    """Read `adb server-status` output. The AOSP client prints the AdbServerStatus proto in protobuf TEXT format
    (commandline.cpp AdbServerStateStreamsCallback: TextFormat::PrintToString), one `field: value` per line."""
    fields: dict[str, str] = {}
    for line in text.splitlines():
        match = re.fullmatch(r'(\w+):\s*(.*?)\s*', line)
        if match:
            fields[match.group(1)] = match.group(2).strip('"')
    return fields


def verify_server_policy(adb: Adb) -> dict[str, str]:
    """Read back the owned server's own report. `version` must be the qualified Platform-Tools; the forced-backend
    flags must be false, because this harness never sets ADB_LIBUSB or ADB_MDNS_OPENSCREEN."""
    raw = adb.call("server-status", timeout=10)
    if raw.returncode != 0:
        raise Fail("adb-server", "server-status failed on the owned server")
    fields = parse_server_status_text(raw.stdout)
    if fields.get("version") != QUALIFIED_PLATFORM_TOOLS:
        raise Fail("adb-version", f"owned server reports version {fields.get('version')!r}, expected {QUALIFIED_PLATFORM_TOOLS}")
    for forced in ("usb_backend_forced", "mdns_backend_forced"):
        if fields.get(forced, "false") != "false":
            raise Fail("adb-policy", f"owned server reports {forced}: {fields.get(forced)}")
    return fields


def server_answers(server: Owned, adb: Adb) -> bool:
    if not server.alive():
        raise Fail("adb-server", f"owned adb server exited (rc={server.proc.returncode}); see {server.log_path}")
    return adb.call("devices", timeout=10).returncode == 0


def booted(emu: Owned, adb: Adb) -> bool:
    if not emu.alive():
        raise Fail("emulator-exit", f"emulator exited during startup (rc={emu.proc.returncode}); see {emu.log_path}")
    if adb.dev("get-state", timeout=10).stdout.strip() != "device":
        return False
    return adb.dev("shell", "getprop", "sys.boot_completed", timeout=10).stdout.strip() == "1"


def identity(adb: Adb, avd: str, abi: str) -> None:
    """Verify the owned serial is this run's AVD, with the expected ABI and API level, before any mutation."""
    reply = adb.dev("emu", "avd", "name", timeout=10)
    names = [line.strip() for line in reply.stdout.splitlines() if line.strip() not in ("", "OK")]
    if reply.returncode != 0 or not names or names[0] != avd:
        raise Fail("identity", f"console AVD {names[:1]!r} is not this run's AVD {avd!r}")
    got_abi = adb.dev("shell", "getprop", "ro.product.cpu.abi", timeout=10).stdout.strip()
    if got_abi != abi:
        raise Fail("identity", f"device ABI {got_abi!r} is not the expected {abi!r} (wrong image)")
    got_api = adb.dev("shell", "getprop", "ro.build.version.sdk", timeout=10).stdout.strip()
    if got_api != API_LEVEL:
        raise Fail("identity", f"device API {got_api!r} is not {API_LEVEL}")
    adb.verified = True


def stage_private(transfer: pathlib.Path, dest: pathlib.Path) -> None:
    """Copy the two APKs and SHA256SUMS into a private run directory and verify the copies before use."""
    dest.mkdir(mode=0o700)
    for name in (APP_APK, TEST_APK, CHECKSUMS):
        data = read_regular(transfer / name, MAX_APK_BYTES if name != CHECKSUMS else MAX_CHECKSUM_BYTES)
        target = dest / name
        fd = os.open(target, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
    verify_dir(dest)


def install(adb: Adb, staged: pathlib.Path) -> None:
    for name in (APP_APK, TEST_APK):
        reply = adb.mutate("install", "-r", str(staged / name), timeout=INSTALL_TIMEOUT)
        if reply.returncode != 0 or "Success" not in (reply.stdout + reply.stderr):
            raise Fail("install", f"install of {name} failed on the owned serial")


def launch(adb: Adb) -> None:
    """MAIN + LEANBACK_LAUNCHER must resolve to the app's activity, start there, and become foreground."""
    # The manifest has no CATEGORY_DEFAULT on this filter, so an implicit launch cannot match. Resolve the
    # component for MAIN + LEANBACK_LAUNCHER scoped to the app, then start that component explicitly.
    resolved = adb.dev("shell", "cmd", "package", "resolve-activity", "--brief",
                       "-a", MAIN_ACTION, "-c", LEANBACK, "-p", APP_ID)
    lines = [line.strip() for line in resolved.stdout.splitlines() if line.strip()]
    if resolved.returncode != 0 or not lines or lines[-1] != ACTIVITY:
        raise Fail("launch-resolve", f"LEANBACK launcher resolved to {lines[-1:] or 'nothing'}, expected {ACTIVITY}")

    started = adb.mutate("shell", "am", "start", "-W", "-n", ACTIVITY)
    out = started.stdout
    if (started.returncode != 0 or not re.search(r"^Status: ok$", out, re.M)
            or re.search(r"^Error", out, re.M) or f"Activity: {ACTIVITY}" not in out):
        raise Fail("launch-start", f"am start did not report Status: ok for {ACTIVITY}")

    resumed = re.compile(r"(mResumedActivity|topResumedActivity).*" + re.escape(ACTIVITY) + r"\b")

    def foreground() -> bool:
        dump = adb.dev("shell", "dumpsys", "activity", "activities", timeout=TOOL_TIMEOUT).stdout
        return any(resumed.search(line) for line in dump.splitlines())

    wait_for(time.monotonic() + FOREGROUND_TIMEOUT, foreground, "launch-foreground", f"{ACTIVITY} resumed")


def parse_instrument(out: str, rc: int) -> int:
    """Accept only a clean run: transport exit 0, final INSTRUMENTATION_CODE: -1, no failures, exact count."""
    if rc != 0:
        raise Fail("instrument-transport", f"adb shell exited {rc} during instrumentation")
    lines = [line.rstrip("\r") for line in out.splitlines()]
    non_empty = [line.strip() for line in lines if line.strip()]
    if not non_empty or non_empty[-1] != "INSTRUMENTATION_CODE: -1":
        raise Fail("instrument-no-final", "final INSTRUMENTATION_CODE: -1 is missing")
    if any(line.startswith(("INSTRUMENTATION_FAILED", "FAILURES!!!")) or line.strip() == "INSTRUMENTATION_STATUS_CODE: -2"
           for line in lines):
        raise Fail("instrument-failure", "instrumentation reported a test or runner failure")
    counts = []
    for line in lines:
        match = re.fullmatch(r"OK \((\d+) tests?\)", line.strip())
        if match:
            counts.append(int(match.group(1)))
    if counts != [EXPECTED_TESTS]:
        raise Fail("instrument-count", f"expected exactly OK ({EXPECTED_TESTS} tests), got {counts}")
    passed = sum(1 for line in lines if line.strip() == "INSTRUMENTATION_STATUS_CODE: 0")
    if passed != EXPECTED_TESTS:
        raise Fail("instrument-count", f"{passed} passing status records, expected {EXPECTED_TESTS}")
    return counts[0]


def instrument(adb: Adb) -> int:
    reply = adb.mutate("shell", "am", "instrument", "-w", "-r", "-e", "class", TEST_CLASS,
                       f"{TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner", timeout=INSTRUMENT_TIMEOUT)
    return parse_instrument(reply.stdout, reply.returncode)


MAX_APK_BYTES = 512 * 1024 * 1024
MAX_CHECKSUM_BYTES = 64 * 1024


def read_regular(path: pathlib.Path, limit: int) -> bytes:
    """Read a regular file without following a symlink or blocking on a FIFO. Enforces a size limit."""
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


def sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    digest.update(read_regular(path, MAX_APK_BYTES))
    return digest.hexdigest()


def verify_dir(directory: pathlib.Path) -> None:
    """Exactly the two named APKs and SHA256SUMS; no subdirectories, extras, or missing entries."""
    if not directory.is_dir():
        raise Fail("transfer-set", f"{directory} is not a directory")
    entries = list(directory.iterdir())
    if any(entry.is_symlink() or (not entry.is_file() and not entry.is_dir()) for entry in entries):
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
    for line in read_regular(directory / CHECKSUMS, MAX_CHECKSUM_BYTES).decode("utf-8", "strict").splitlines():
        match = re.fullmatch(r"([0-9a-f]{64})  (\S+)", line)
        if not match or match.group(2) in listed:
            raise Fail("checksum", "malformed or duplicate SHA256SUMS line")
        listed[match.group(2)] = match.group(1)
    if set(listed) != set(APKS):
        raise Fail("checksum", f"SHA256SUMS lists {sorted(listed)}, expected {sorted(APKS)}")
    for name in APKS:
        if sha256_file(directory / name) != listed[name]:
            raise Fail("checksum", f"checksum mismatch for {name}")


def pack(destination: pathlib.Path) -> None:
    for name, source in APKS.items():
        if not source.exists():
            raise Fail("pack-source", f"{name} is not built at {source} (run build)")
        read_regular(source, MAX_APK_BYTES)  # rejects symlinks, FIFOs and oversize sources before any copy
    if destination.exists() and any(destination.iterdir()):
        raise Fail("pack-dest", f"{destination} is not empty; pack needs an empty directory")
    destination.mkdir(parents=True, exist_ok=True)
    lines = []
    for name, source in APKS.items():
        shutil.copyfile(source, destination / name)
        lines.append(f"{sha256_file(destination / name)}  {name}\n")
    (destination / CHECKSUMS).write_text("".join(lines))
    verify_dir(destination)
    log(f"packed {destination.name}: {', '.join(sorted(APKS))} and {CHECKSUMS}")


class SignalGate:
    """Record the first INT/TERM/HUP instead of raising mid-spawn, so no owned child is orphaned.

    While `armed` is False (before both children are registered) a signal is only recorded. Once armed, a
    recorded or new signal raises a single Fail; later signals are ignored so cleanup always completes.
    """

    def __init__(self) -> None:
        self.armed = False
        self.pending: int | None = None
        self.raised = False

    def handler(self, signum, _frame) -> None:
        if self.pending is None:
            self.pending = signum
        if self.armed and not self.raised:
            self.raised = True
            raise Fail("signal", f"received signal {signum}; cleaning up owned processes")

    def arm(self) -> None:
        self.armed = True
        if self.pending is not None and not self.raised:
            self.raised = True
            raise Fail("signal", f"received signal {self.pending} during spawn; cleaning up owned processes")


def install_handlers(gate: SignalGate) -> dict:
    return {sig: signal.signal(sig, gate.handler) for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)}


def restore_handlers(previous: dict) -> None:
    for sig, handler in previous.items():
        signal.signal(sig, handler)


def teardown(state: dict) -> None:
    """Stop only what this run started: the emulator, then the owned adb server. Never adb emu kill.

    Both stops are attempted even if one raises; signals are ignored during this block.
    """
    previous = {sig: signal.signal(sig, signal.SIG_IGN) for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)}
    errors = []
    try:
        for name in ("emu", "server"):
            owned = state.get(name)
            if owned is None:
                continue
            try:
                returncode = owned.stop()
                log(f"teardown: owned {name} pid {owned.pid} stopped (rc={returncode})")
            except Exception as exc:  # noqa: BLE001 - record and continue to the next owned stop
                errors.append(f"{name}: {exc}")
    finally:
        for sig, handler in previous.items():
            signal.signal(sig, handler)
    if errors:
        raise Fail("teardown", "; ".join(errors))


def doctor() -> None:
    kind = host_kind()
    log(f"host: {kind}")
    if kind not in HOST_IMAGES:
        raise Fail("unsupported", f"no supported official Android TV emulator for host '{kind}'")
    tools = sdk_tools()
    absent = [name for name, path in tools.items() if not path.is_file()]
    if absent:
        raise Fail("prereq", f"SDK tools missing: {', '.join(absent)}")
    if run([tools["emulator"], "-accel-check"], env=clean_env(), timeout=TOOL_TIMEOUT).returncode != 0:
        raise Fail("accel", "emulator -accel-check failed: no hardware acceleration on this host")
    log(f"doctor: ready for image {HOST_IMAGES[kind][0]}")


def build() -> None:
    result = run([ROOT / "gradlew", "--no-daemon", "assembleDebug", "assembleDebugAndroidTest"],
                 env=clean_env(), timeout=3600, cwd=ROOT)
    if result.returncode != 0:
        raise Fail("build", "gradle assembleDebug assembleDebugAndroidTest failed")
    for name, source in APKS.items():
        if not source.exists():
            raise Fail("build", f"{name} missing after build")
    log("built both debug APKs")


def cmd_run(transfer: pathlib.Path) -> None:
    verify_dir(transfer)
    kind = host_kind()
    if kind not in HOST_IMAGES:
        raise Fail("unsupported", f"no supported official Android TV emulator for host '{kind}'")
    image, abi = HOST_IMAGES[kind]
    tools = sdk_tools()
    absent = [name for name, path in tools.items() if not path.is_file()]
    if absent:
        raise Fail("prereq", f"SDK tools missing: {', '.join(absent)}")
    if run([tools["emulator"], "-accel-check"], env=clean_env(), timeout=TOOL_TIMEOUT).returncode != 0:
        raise Fail("accel", "emulator -accel-check failed: no hardware acceleration on this host")

    run_id = uuid.uuid4().hex[:8]
    avd = f"conspect-tv-{run_id}"
    RUN_BASE.mkdir(parents=True, exist_ok=True)
    base = RUN_BASE / run_id
    base.mkdir(mode=0o700)
    state: dict = {"server": None, "emu": None}
    gate = SignalGate()
    previous = install_handlers(gate)
    try:
        console, server_port = reserve_ports()
        serial = f"emulator-{console}"
        adb = Adb(str(tools["adb"]), server_port, serial)
        state["server"] = Owned(
            [tools["adb"], "-L", f"tcp:127.0.0.1:{server_port}", "nodaemon", "server"],
            env=clean_env(SERVER_ENV), log_path=base / "adb-server.log",
        )
        wait_for(time.monotonic() + TOOL_TIMEOUT, lambda: server_answers(state["server"], adb),
                 "adb-server", "owned adb server answers")
        verify_server_policy(adb)
        log(f"owned adb server on localhost:{server_port}; console {console}; serial {serial}")

        emu_env = clean_env({
            "ANDROID_AVD_HOME": str(base / "avd"),
            "ANDROID_EMULATOR_HOME": str(base / "emu"),
            "ANDROID_USER_HOME": str(base / "emu"),
            "ANDROID_ADB_SERVER_PORT": str(server_port),
            "ADB_SERVER_SOCKET": f"tcp:127.0.0.1:{server_port}",
        })
        (base / "avd").mkdir()
        (base / "emu").mkdir()
        created = run([tools["avdmanager"], "create", "avd", "-n", avd, "-k", image, "-d", "tv_1080p", "--force"],
                      env=emu_env, timeout=AVD_TIMEOUT, input_text="no\n")
        if created.returncode != 0:
            raise Fail("avd-create", f"avdmanager create failed for {image}")

        state["emu"] = Owned(
            [tools["emulator"], "-avd", avd, "-port", console, "-no-window", "-no-snapshot", "-no-audio",
             "-no-boot-anim", "-gpu", "swiftshader_indirect"],
            env=emu_env, log_path=base / "emulator.log",
        )
        gate.arm()
        wait_for(time.monotonic() + BOOT_TIMEOUT, lambda: booted(state["emu"], adb), "boot-timeout",
                 "sys.boot_completed=1 on the owned serial")
        log(f"booted {serial}: sys.boot_completed=1")

        identity(adb, avd, abi)
        log(f"identity verified: AVD {avd}, ABI {abi}, API {API_LEVEL}")
        staged = base / "apks"
        stage_private(transfer, staged)
        install(adb, staged)
        log("installed both APKs on the owned serial")
        launch(adb)
        log(f"resumed {ACTIVITY} via MAIN + LEANBACK_LAUNCHER")
        count = instrument(adb)
        log(f"instrumentation OK: {count} tests in {TEST_CLASS}")
        log(f"smoke OK on owned serial {serial}")
    finally:
        teardown(state)
        restore_handlers(previous)
        shutil.rmtree(base, ignore_errors=True)


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Conspect Cast TV emulator smoke (#830)")
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("build")
    sub.add_parser("doctor")
    for name in ("pack", "verify", "run"):
        sub.add_parser(name).add_argument("dir")
    args = parser.parse_args(argv)
    try:
        if args.command == "build":
            build()
        elif args.command == "doctor":
            doctor()
        elif args.command == "pack":
            pack(pathlib.Path(args.dir))
        elif args.command == "verify":
            verify_dir(pathlib.Path(args.dir))
            log("transfer verified")
        else:
            cmd_run(pathlib.Path(args.dir))
    except Fail as exc:
        print(f"[emulator-smoke] FAIL[{exc.code}]: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
