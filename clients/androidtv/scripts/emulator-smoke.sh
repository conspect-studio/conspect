#!/usr/bin/env bash
# Opt-in local Android TV emulator smoke for the Conspect Cast TV receiver (#830).
#
# Two-sided flow. The container builds the APKs; a native Apple Silicon macOS host or x86_64 Linux
# host with KVM runs the emulator. No ADB or emulator port is exposed across the boundary.
#
#   container:  scripts/emulator-smoke.sh build
#               scripts/emulator-smoke.sh pack <dir>     # copies just the two APKs + SHA256SUMS
#   transfer:   copy <dir> to the native host with an authenticated transfer (see README)
#   native:     scripts/emulator-smoke.sh unpack <dir>   # verifies SHA256SUMS
#               scripts/emulator-smoke.sh doctor         # accel check and SDK prerequisites
#               scripts/emulator-smoke.sh run <dir>      # boot -> install -> launch -> instrument -> teardown
#
# Native host only: `boot`/`run` need `emulator -accel-check` to pass. On Linux that is /dev/kvm; on
# Apple Silicon it is the Hypervisor framework. Linux arm64 has no official emulator package here and is
# reported as unsupported, not attempted.
#
# Isolation: a fresh ANDROID_AVD_HOME and ANDROID_EMULATOR_HOME per run (never the shared AVD store), a
# private port pair chosen by a bind probe, ADB pinned to the owned server socket, and every adb call uses
# `-s <owned serial>`. Inherited ADB routing vars are cleared. The emulator this script starts is the only
# process killed on teardown (by its own PID).
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

APP_ID="studio.conspect.cast.tv"
TEST_APP_ID="studio.conspect.cast.tv.test"
ACTIVITY="$APP_ID/.MainActivity"
APK_NAME="app-debug.apk"
TEST_APK_NAME="app-debug-androidTest.apk"
APK_SRC="app/build/outputs/apk/debug/$APK_NAME"
TEST_APK_SRC="app/build/outputs/apk/androidTest/debug/$TEST_APK_NAME"
# Exact instrumented test class the connected proof must run (the device-only TS extractor tests).
TEST_CLASS="studio.conspect.cast.tv.TsExtractorInstrumentedTest"
MIN_TESTS=2

# Official Android TV arm64 image (catalog: sys-img2-3.xml, verified by lead); first choice API 36.
# x86_64 Linux hosts use the x86_64 Android TV image instead.
TV_IMAGE_ARM64="system-images;android-36;android-tv;arm64-v8a"
TV_IMAGE_X86_64="system-images;android-36;android-tv;x86_64"

BOOT_TIMEOUT="${CONSPECT_BOOT_TIMEOUT:-240}"
ADB_TIMEOUT="${CONSPECT_ADB_TIMEOUT:-60}"

log() { printf '[emulator-smoke] %s\n' "$*"; }
die() { printf '[emulator-smoke] FAIL: %s\n' "$*" >&2; exit 1; }

# Tool locations come from ANDROID_HOME (the SDK root). Inherited ADB routing/server env is not honoured.
sdk_env() {
  export JAVA_HOME="${JAVA_HOME:-$ROOT/.jdk}"
  export ANDROID_HOME="${ANDROID_HOME:-$ROOT/.sdk}"
  export ANDROID_SDK_ROOT="$ANDROID_HOME"
  export GRADLE_USER_HOME="${GRADLE_USER_HOME:-$ROOT/.gradle-home}"
  export PATH="$ANDROID_HOME/platform-tools:$ANDROID_HOME/emulator:$JAVA_HOME/bin:$PATH"
}

# Clear inherited ADB routing variables so the owned server and serial are the only route.
adb_clean() {
  env -u ADB_SERVER_SOCKET -u ANDROID_ADB_SERVER_PORT -u ADB_TRACE -u ANDROID_SERIAL -u ANDROID_ADB_SERVER_ADDRESS \
    ADB_SERVER_SOCKET="tcp:127.0.0.1:$ADB_PORT" "$ANDROID_HOME/platform-tools/adb" "$@"
}

# ---------------------------------------------------------------------------------------------- transfer
# SHA-256 via sha256sum (Linux) or shasum (macOS); both are standard on their platforms.
sha256_tool() {
  if command -v sha256sum >/dev/null 2>&1; then echo "sha256sum"; else echo "shasum -a 256"; fi
}

pack() {
  local dest="${1:-}"
  [ -n "$dest" ] || die "usage: pack <dir>"
  [ -f "$APK_SRC" ] && [ -f "$TEST_APK_SRC" ] || die "run 'build' first (APKs missing)"
  mkdir -p "$dest"
  cp "$APK_SRC" "$dest/$APK_NAME"
  cp "$TEST_APK_SRC" "$dest/$TEST_APK_NAME"
  ( cd "$dest" && $(sha256_tool) "$APK_NAME" "$TEST_APK_NAME" > SHA256SUMS )
  log "packed $(basename "$dest") (2 APKs + SHA256SUMS only)"
}

unpack() {
  local dir="${1:-}"
  [ -n "$dir" ] || die "usage: unpack <dir>"
  [ -f "$dir/SHA256SUMS" ] || die "SHA256SUMS missing in $dir"
  ( cd "$dir" && $(sha256_tool) -c SHA256SUMS ) >/dev/null 2>&1 || die "APK checksum verification failed"
  log "verified checksums in $dir"
}

# A process is alive only if it exists and is not a zombie. `kill -0` alone reports an unreaped zombie as
# alive, which would turn an immediate emulator death into a timeout.
alive() {
  local s
  s="$(ps -o stat= -p "$1" 2>/dev/null | tr -d ' ')"
  [ -n "$s" ] && [ "${s#Z}" = "$s" ]
}

# ---------------------------------------------------------------------------------------- accel and tools
host_kind() {
  case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) echo darwin-arm64 ;;
    Linux-x86_64) echo linux-x86_64 ;;
    Linux-aarch64) echo linux-arm64 ;;
    *) echo unsupported ;;
  esac
}

image_for_host() {
  case "$1" in
    darwin-arm64) echo "$TV_IMAGE_ARM64" ;;
    linux-x86_64) echo "$TV_IMAGE_X86_64" ;;
    *) die "no supported official Android TV emulator for host $1 (Linux arm64 has no official emulator package)" ;;
  esac
}

doctor() {
  sdk_env
  local kind ok=1
  kind="$(host_kind)"
  log "host: $kind"
  [ "$kind" != unsupported ] && [ "$kind" != linux-arm64 ] || { log "doctor: unsupported host for an emulator boot"; return 2; }
  [ -x "$ANDROID_HOME/emulator/emulator" ] || { log "emulator: MISSING ($ANDROID_HOME/emulator)"; ok=0; }
  [ -x "$ANDROID_HOME/platform-tools/adb" ] || { log "adb: MISSING"; ok=0; }
  if [ -x "$ANDROID_HOME/emulator/emulator" ]; then
    if "$ANDROID_HOME/emulator/emulator" -accel-check >/dev/null 2>&1; then
      log "accel: emulator -accel-check passed"
    else
      log "accel: emulator -accel-check FAILED (no hardware acceleration for this host)"; ok=0
    fi
  fi
  [ -x "$JAVA_HOME/bin/java" ] || { log "java: MISSING ($JAVA_HOME)"; ok=0; }
  log "image: $(image_for_host "$kind")"
  [ "$ok" -eq 1 ] && { log "doctor: ready"; return 0; }
  log "doctor: NOT ready"; return 1
}

# ---------------------------------------------------------------------------------------- boot (owned)
pick_port() {
  # Emulator console and adb ports must be an even pair. Probe with a bind; never assume a free port.
  local p python
  python="$(command -v python3 || command -v python || true)"
  [ -n "$python" ] || die "python3 needed for the port probe"
  for p in $(seq 5554 2 5680); do
    if "$python" - "$p" <<'PY' 2>/dev/null
import socket, sys
p = int(sys.argv[1])
for port in (p, p + 1):
    s = socket.socket()
    try:
        s.bind(("127.0.0.1", port))
    except OSError:
        sys.exit(1)
    finally:
        s.close()
PY
    then echo "$p"; return 0; fi
  done
  die "no free emulator port pair in 5554-5680"
}

boot() {
  sdk_env
  local kind image avd_name run_dir port
  kind="$(host_kind)"
  doctor >/dev/null || { doctor || true; die "boot prerequisites missing (see doctor output)"; }
  image="$(image_for_host "$kind")"
  port="$(pick_port)"
  ADB_PORT="$((port + 100))"
  EMULATOR_CONSOLE_PORT="$port"
  AVD_NAME="conspect-tv-$$"
  run_dir="$ROOT/.emu-run-$$"
  mkdir -p "$run_dir/avd-home" "$run_dir/emu-home"
  chmod 700 "$run_dir" "$run_dir/avd-home" "$run_dir/emu-home"
  export ANDROID_AVD_HOME="$run_dir/avd-home" ANDROID_EMULATOR_HOME="$run_dir/emu-home"
  export ANDROID_USER_HOME="$run_dir/emu-home"
  EMU_LOG="$run_dir/emulator.log"
  EMU_RUN_DIR="$run_dir"

  # Teardown kills only the emulator PID this run started, and removes its private state.
  trap 'teardown' EXIT INT TERM

  log "creating isolated AVD $AVD_NAME ($image) in $run_dir"
  # Finite, non-interactive: answer "no" to the custom-hardware prompt, nothing else.
  printf 'no\n' | "$ANDROID_HOME/cmdline-tools/latest/bin/avdmanager" create avd -n "$AVD_NAME" -k "$image" -d tv_1080p --force >"$run_dir/avdmanager.log" 2>&1 \
    || die "avdmanager create failed (see $run_dir/avdmanager.log)"

  log "starting emulator on console port $EMULATOR_CONSOLE_PORT (ADB $ADB_PORT), headless, no snapshot"
  "$ANDROID_HOME/emulator/emulator" -avd "$AVD_NAME" -port "$EMULATOR_CONSOLE_PORT" \
    -no-window -no-snapshot -no-audio -no-boot-anim -gpu swiftshader_indirect >"$EMU_LOG" 2>&1 &
  EMU_PID=$!
  SERIAL="emulator-$EMULATOR_CONSOLE_PORT"
  adb_clean start-server >/dev/null 2>&1 || true

  # Bounded wait for our own serial. Death of the emulator process is a distinct failure.
  local i state boot=""
  for i in $(seq 1 "$BOOT_TIMEOUT"); do
    if ! alive "$EMU_PID"; then
      die "emulator process exited during startup (see $EMU_LOG)"
    fi
    state="$(adb_clean -s "$SERIAL" get-state 2>/dev/null || true)"
    if [ "$state" = "device" ]; then
      boot="$(adb_clean -s "$SERIAL" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r' || true)"
      if [ "$boot" = "1" ]; then
        break
      fi
    fi
    sleep 2
  done
  [ "$boot" = "1" ] || die "sys.boot_completed did not reach 1 on $SERIAL within ${BOOT_TIMEOUT}s (see $EMU_LOG)"
  # The owned emulator must still be alive after it reports booted; a dead process is not a booted device.
  alive "$EMU_PID" || die "emulator process exited during startup (see $EMU_LOG)"

  # Identity: the serial must be the owned emulator and report the expected image.
  local img
  img="$(adb_clean -s "$SERIAL" shell getprop ro.build.version.sdk 2>/dev/null | tr -d '\r')"
  local abi
  abi="$(adb_clean -s "$SERIAL" shell getprop ro.product.cpu.abi 2>/dev/null | tr -d '\r')"
  local want_abi="arm64-v8a"
  [ "$kind" = linux-x86_64 ] && want_abi="x86_64"
  [ "$abi" = "$want_abi" ] || die "serial $SERIAL reports ABI '$abi', expected '$want_abi' (wrong image)"
  log "booted: serial=$SERIAL sdk=$img abi=$abi sys.boot_completed=1"
  EMU_SERIAL="$SERIAL"
  export EMU_SERIAL
}

teardown() {
  set +e
  if [ -n "${EMU_SERIAL:-}" ]; then
    adb_clean -s "$EMU_SERIAL" emu kill >/dev/null 2>&1
  fi
  if [ -n "${EMU_PID:-}" ]; then
    kill "$EMU_PID" 2>/dev/null
    local n
    for n in 1 2 3 4 5; do alive "$EMU_PID" || break; sleep 1; done
    if alive "$EMU_PID"; then
      kill -9 "$EMU_PID" 2>/dev/null
      sleep 1
    fi
    wait "$EMU_PID" 2>/dev/null
    if alive "$EMU_PID"; then
      log "WARN: owned emulator pid $EMU_PID still alive after kill"
    else
      log "teardown: owned emulator pid $EMU_PID stopped"
    fi
  fi
  if [ -n "${EMU_RUN_DIR:-}" ] && [ -d "$EMU_RUN_DIR" ]; then
    rm -rf "$EMU_RUN_DIR"
    log "teardown: removed private AVD/state $EMU_RUN_DIR"
  fi
}

# ----------------------------------------------------------------------------------- install and test
run_smoke() {
  local dir="$1" serial="$EMU_SERIAL"
  unpack "$dir"
  log "install APKs on $serial only"
  adb_clean -s "$serial" install -r "$dir/$APK_NAME" >/dev/null || die "install of app APK failed on $serial"
  adb_clean -s "$serial" install -r "$dir/$TEST_APK_NAME" >/dev/null || die "install of test APK failed on $serial"

  # Actual Leanback intent, then assert the activity resumed.
  log "launching Leanback intent (MAIN + LEANBACK_LAUNCHER)"
  local out
  out="$(adb_clean -s "$serial" shell am start -W -a android.intent.action.MAIN -c android.intent.category.LEANBACK_LAUNCHER -n "$ACTIVITY" | tr -d '\r')"
  printf '%s\n' "$out" | sed 's/^/  /'
  printf '%s' "$out" | grep -q "Status: ok" || die "am start did not report Status: ok"
  printf '%s' "$out" | grep -q "$ACTIVITY" || die "am start did not resolve $ACTIVITY"
  sleep 3
  local focus
  focus="$(adb_clean -s "$serial" shell dumpsys activity activities | tr -d '\r' | grep -E 'mResumedActivity|topResumedActivity' || true)"
  printf '%s\n' "$focus" | sed 's/^/  /'
  printf '%s' "$focus" | grep -q "$ACTIVITY" || die "launched activity is not the resumed activity on $serial"

  # Instrumentation: exact class, parse failures and a positive test count.
  log "running instrumentation $TEST_CLASS on $serial"
  local inst rc=0
  inst="$(adb_clean -s "$serial" shell am instrument -w -r -e class "$TEST_CLASS" "$TEST_APP_ID/androidx.test.runner.AndroidJUnitRunner" | tr -d '\r')" || rc=$?
  printf '%s\n' "$inst" | tail -20 | sed 's/^/  /'
  local ok_line count
  ok_line="$(printf '%s\n' "$inst" | grep -E '^OK \(' || true)"
  count="$(printf '%s\n' "$inst" | grep -Eo '^(OK \(|INSTRUMENTATION_STATUS: numtests=)[0-9]+' | grep -Eo '[0-9]+$' | tail -1 || true)"
  if printf '%s\n' "$inst" | grep -q 'INSTRUMENTATION_FAILED\|INSTRUMENTATION_CODE: 0'; then die "instrumentation reported a failure"; fi
  if printf '%s\n' "$inst" | grep -q '^FAILURES!!!'; then die "instrumentation test failures"; fi
  [ -n "$ok_line" ] || die "instrumentation did not report OK (rc=$rc)"
  [ -n "$count" ] && [ "$count" -ge "$MIN_TESTS" ] || die "instrumentation test count '${count:-none}' below required $MIN_TESTS"
  log "instrumentation OK: $ok_line"
  log "smoke OK on $serial"
}

usage() {
  cat <<'EOF'
usage: emulator-smoke.sh {doctor|build|pack <dir>|unpack <dir>|run <dir>}
  build  container: assembleDebug + assembleDebugAndroidTest
  pack   container: copy the two APKs and SHA256SUMS into <dir> for transfer
  doctor native:    accel check and SDK prerequisites
  run    native:    unpack <dir>, boot an owned isolated emulator, install, launch, instrument, teardown
EOF
}

case "${1:-}" in
  doctor) doctor ;;
  build)
    sdk_env
    ./gradlew --no-daemon assembleDebug assembleDebugAndroidTest
    [ -f "$APK_SRC" ] && [ -f "$TEST_APK_SRC" ] || die "APK outputs not found"
    log "built $APK_SRC and $TEST_APK_SRC"
    ;;
  pack) pack "${2:-}" ;;
  unpack) unpack "${2:-}" ;;
  run)
    [ -n "${2:-}" ] || die "usage: run <dir>"
    boot
    run_smoke "$2"
    ;;
  ""|-h|--help) usage ;;
  *) usage; die "unknown command: $1" ;;
esac
