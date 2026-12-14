#!/usr/bin/env bash
# Opt-in local Android TV emulator smoke for the Conspect Cast TV receiver (#830).
#
# Run by hand from clients/androidtv. Nothing here runs in CI or at gradle sync.
#   scripts/emulator-smoke.sh doctor    # report prerequisites only (safe on any host)
#   scripts/emulator-smoke.sh build     # assembleDebug + assembleDebugAndroidTest
#   scripts/emulator-smoke.sh boot      # create/start AVD, wait for sys.boot_completed
#   scripts/emulator-smoke.sh smoke     # install APK + test APK, launch, run connected tests
#   scripts/emulator-smoke.sh all       # build, boot, smoke
#
# Needs: /dev/kvm (hardware acceleration), the Android emulator package for this host, a
# matching system image, and adb. The SDK laid out by the README (.sdk/, .jdk/, .gradle-home/)
# is used. Every process is local: ADB stays bound to 127.0.0.1 and no port is exposed.
# POSIX-ish bash; no sudo, no privileged container, no host changes.
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

export JAVA_HOME="${JAVA_HOME:-$ROOT/.jdk}"
export ANDROID_HOME="${ANDROID_HOME:-$ROOT/.sdk}"
export ANDROID_SDK_ROOT="$ANDROID_HOME"
export GRADLE_USER_HOME="${GRADLE_USER_HOME:-$ROOT/.gradle-home}"
export PATH="$ANDROID_HOME/platform-tools:$ANDROID_HOME/emulator:$JAVA_HOME/bin:$PATH"

AVD_NAME="${CONSPECT_AVD:-conspect_tv_api35}"
# Google TV x86_64 image is the only supported target for the emulator on Linux x86_64 hosts.
SYSTEM_IMAGE="${CONSPECT_SYSIMG:-system-images;android-35;google_apis;x86_64}"
APP_ID="studio.conspect.cast.tv"
TEST_APP_ID="studio.conspect.cast.tv.test"
APK="app/build/outputs/apk/debug/app-debug.apk"
TEST_APK="app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk"

log() { printf '[emulator-smoke] %s\n' "$*"; }
die() { printf '[emulator-smoke] FAIL: %s\n' "$*" >&2; exit 1; }

doctor() {
  local ok=1 arch kvm
  arch="$(uname -m)"
  log "host arch: $arch"
  if [ -e /dev/kvm ] && [ -r /dev/kvm ] && [ -w /dev/kvm ]; then kvm=yes; else kvm=no; ok=0; fi
  log "/dev/kvm usable: $kvm"
  if [ -x "$ANDROID_HOME/emulator/emulator" ]; then log "emulator: $ANDROID_HOME/emulator/emulator"; else log "emulator: MISSING (sdkmanager 'emulator')"; ok=0; fi
  if [ -x "$ANDROID_HOME/platform-tools/adb" ] && "$ANDROID_HOME/platform-tools/adb" version >/dev/null 2>&1; then
    log "adb: runs ($("$ANDROID_HOME/platform-tools/adb" version | head -1))"
  else
    log "adb: NOT RUNNABLE on this host"; ok=0
  fi
  if [ -x "$JAVA_HOME/bin/java" ]; then log "java: $("$JAVA_HOME/bin/java" -version 2>&1 | head -1)"; else log "java: MISSING ($JAVA_HOME)"; ok=0; fi
  if [ "$ok" -eq 1 ]; then log "doctor: ready for boot"; return 0; fi
  log "doctor: NOT ready for an emulator boot on this host; build/APK steps may still work"
  return 1
}

need_emulator() {
  doctor >/dev/null 2>&1 || { doctor || true; die "emulator prerequisites missing (see doctor output above)"; }
}

build() {
  log "gradle assembleDebug assembleDebugAndroidTest"
  ./gradlew --no-daemon assembleDebug assembleDebugAndroidTest
  [ -f "$APK" ] && [ -f "$TEST_APK" ] || die "APK outputs not found"
  log "built $APK and $TEST_APK"
}

boot() {
  need_emulator
  local adb="$ANDROID_HOME/platform-tools/adb"
  if ! "$ANDROID_HOME/cmdline-tools/latest/bin/avdmanager" list avd -c | grep -qx "$AVD_NAME"; then
    log "creating AVD $AVD_NAME ($SYSTEM_IMAGE)"
    yes no | "$ANDROID_HOME/cmdline-tools/latest/bin/avdmanager" create avd -n "$AVD_NAME" -k "$SYSTEM_IMAGE" -d tv_1080p --force
  fi
  # Bind the console and ADB to loopback only.
  log "starting emulator (headless, no snapshot, loopback only)"
  nohup "$ANDROID_HOME/emulator/emulator" -avd "$AVD_NAME" -no-window -no-snapshot -no-audio \
    -gpu swiftshader_indirect -port 5554 >"$ROOT/.emulator.log" 2>&1 &
  "$adb" wait-for-device
  local i
  for i in $(seq 1 240); do
    if [ "$("$adb" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = "1" ]; then
      log "sys.boot_completed=1"
      return 0
    fi
    sleep 2
  done
  die "sys.boot_completed never reached 1 (see .emulator.log)"
}

smoke() {
  local adb="$ANDROID_HOME/platform-tools/adb"
  [ -f "$APK" ] && [ -f "$TEST_APK" ] || die "run 'build' first"
  "$adb" wait-for-device
  "$adb" install -r "$APK"
  "$adb" install -r "$TEST_APK"
  log "launching LEANBACK launcher activity"
  "$adb" shell am start -n "$APP_ID/.MainActivity" | tr -d '\r'
  log "running connected tests"
  ./gradlew --no-daemon connectedDebugAndroidTest
  log "smoke OK"
}

case "${1:-doctor}" in
  doctor) doctor ;;
  build) build ;;
  boot) boot ;;
  smoke) smoke ;;
  all) build; boot; smoke ;;
  *) die "unknown command: $1" ;;
esac
