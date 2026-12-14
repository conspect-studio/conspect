#!/usr/bin/env bash
# Focused fake-tool tests for scripts/emulator-smoke.sh (#830). No SDK, emulator, device or network is used.
# Each case builds a fake ANDROID_HOME with stub emulator/adb/avdmanager/uname/ps scripts that record their
# arguments, then asserts the harness's exact error and the commands it sent.
set -uo pipefail

HERE="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
HARNESS="$HERE/emulator-smoke.sh"
PASS=0; FAIL=0
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

ok() { PASS=$((PASS+1)); printf 'ok   %s\n' "$1"; }
bad() { FAIL=$((FAIL+1)); printf 'FAIL %s: %s\n' "$1" "$2"; }

# make_fakes <case> : creates $TMP/<case>/{bin,sdk,log}. Stubs read FAKE_* env to choose behaviour.
make_fakes() {
  local c="$1" root="$TMP/$1"
  mkdir -p "$root/bin" "$root/sdk/platform-tools" "$root/sdk/emulator" "$root/sdk/cmdline-tools/latest/bin" "$root/jdk/bin" "$root/log"
  : > "$root/log/adb.log"; : > "$root/log/avd.log"; : > "$root/log/emu.log"

  # Uniform Unix tools needed by the harness; `uname` is controlled per case.
  cat > "$root/bin/uname" <<EOF
#!/usr/bin/env bash
case "\$1" in
  -s) echo "\${FAKE_UNAME_S:-Darwin}" ;;
  -m) echo "\${FAKE_UNAME_M:-arm64}" ;;
  *) echo "\${FAKE_UNAME_S:-Darwin}" ;;
esac
EOF

  # Fake emulator: -accel-check, and a foreground process that records its args.
  cat > "$root/sdk/emulator/emulator" <<'EOF'
#!/usr/bin/env bash
echo "emulator $*" >> "$FAKE_LOG/emu.log"
if [ "${1:-}" = "-accel-check" ]; then
  [ "${FAKE_ACCEL:-ok}" = ok ] && { echo "accel ok"; exit 0; }
  echo "accel: no hypervisor"; exit 1
fi
if [ "${FAKE_EMU_DIES:-0}" = 1 ]; then exit 3; fi
# Stay alive until killed, as a real emulator does.
trap 'exit 0' TERM INT
while :; do sleep 1; done
EOF

  # Fake avdmanager: records the create call and captures stdin so we see it is finite.
  cat > "$root/sdk/cmdline-tools/latest/bin/avdmanager" <<'EOF'
#!/usr/bin/env bash
echo "avdmanager $*" >> "$FAKE_LOG/avd.log"
if [ -t 0 ]; then echo "stdin-is-tty" >> "$FAKE_LOG/avd.log"; fi
cat >> "$FAKE_LOG/avd.log" || true
[ "${FAKE_AVD_FAIL:-0}" = 1 ] && { echo "avd create failed" >&2; exit 1; }
exit 0
EOF

  # Fake adb: records every call with its env-derived server and serial, and answers props/states.
  cat > "$root/sdk/platform-tools/adb" <<'EOF'
#!/usr/bin/env bash
echo "adb server=${ADB_SERVER_SOCKET:-unset} args=$*" >> "$FAKE_LOG/adb.log"
case "$*" in
  "start-server") exit 0 ;;
  *"get-state"*) echo "${FAKE_STATE:-device}"; exit 0 ;;
  *"sys.boot_completed"*) echo "${FAKE_BOOT:-1}"; exit 0 ;;
  *"ro.product.cpu.abi"*) echo "${FAKE_ABI:-arm64-v8a}"; exit 0 ;;
  *"ro.build.version.sdk"*) echo "36"; exit 0 ;;
  *"emu kill"*) exit 0 ;;
  *"install -r"*) exit 0 ;;
  *"am start -W"*)
    echo "Starting: Intent { act=android.intent.action.MAIN cmp=studio.conspect.cast.tv/.MainActivity }"
    echo "Status: ok"
    echo "Activity: studio.conspect.cast.tv/.MainActivity"
    exit 0 ;;
  *"dumpsys activity activities"*)
    echo "  mResumedActivity: ActivityRecord{1 u0 studio.conspect.cast.tv/.MainActivity t1}"
    exit 0 ;;
  *"am instrument"*)
    cat "${FAKE_INST_OUT:-/dev/null}"
    exit "${FAKE_INST_RC:-0}" ;;
esac
exit 0
EOF

  # Fake ps: reports the state of the fake emulator pid (alive, or zombie when FAKE_ZOMBIE=1).
  # Mirror real ps: an exited pid prints nothing; FAKE_ZOMBIE=1 reports a zombie instead.
  cat > "$root/bin/ps" <<'EOF'
#!/usr/bin/env bash
pid=""; for a in "$@"; do pid="$a"; done
if ! kill -0 "$pid" 2>/dev/null; then exit 0; fi
if [ "${FAKE_ZOMBIE:-0}" = 1 ]; then echo Z; else echo S; fi
EOF

  # Fake JDK so JAVA_HOME resolves.
  printf '#!/usr/bin/env bash\necho openjdk 17\n' > "$root/jdk/bin/java"
  chmod +x "$root"/bin/* "$root"/sdk/emulator/emulator "$root"/sdk/cmdline-tools/latest/bin/avdmanager \
    "$root"/sdk/platform-tools/adb "$root"/jdk/bin/java
}

# run_harness <case> <args...> : runs the harness under the fakes with clean inherited ADB routing.
run_harness() {
  local c="$1"; shift
  local root="$TMP/$c"
  (
    cd "$root"
    export PATH="$root/bin:$PATH"
    export FAKE_LOG="$root/log"
    export ANDROID_HOME="$root/sdk" JAVA_HOME="$root/jdk"
    # Inherited routing that must be ignored by the harness:
    export ADB_SERVER_SOCKET="tcp:203.0.113.9:5037" ANDROID_SERIAL="emulator-9999" ANDROID_ADB_SERVER_PORT=5037
    export CONSPECT_BOOT_TIMEOUT="${CONSPECT_BOOT_TIMEOUT:-4}"
    bash "$HARNESS" "$@"
  )
}

# Build a fake APK pair under the case root for pack/unpack/run.
make_apks() {
  local root="$1/app"
  mkdir -p "$root/build/outputs/apk/debug" "$root/build/outputs/apk/androidTest/debug"
  printf 'app-apk' > "$root/build/outputs/apk/debug/app-debug.apk"
  printf 'test-apk' > "$root/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk"
}

# The harness resolves ROOT from its own location; copy it into the case so ROOT/app points at the fakes.
stage_harness() {
  local c="$1" root="$TMP/$1"
  mkdir -p "$root/scripts"
  cp "$HARNESS" "$root/scripts/emulator-smoke.sh"
  make_apks "$root"
  HARNESS="$root/scripts/emulator-smoke.sh"
}

INST_OK="$TMP/inst-ok.txt"
printf 'INSTRUMENTATION_STATUS: numtests=2\nINSTRUMENTATION_STATUS_CODE: 0\nINSTRUMENTATION_STATUS: numtests=2\nINSTRUMENTATION_STATUS_CODE: 1\n\nOK (2 tests)\n\nINSTRUMENTATION_CODE: -1\n' > "$INST_OK"
INST_ZERO="$TMP/inst-zero.txt"
printf 'OK (0 tests)\n\nINSTRUMENTATION_CODE: -1\n' > "$INST_ZERO"
INST_FAIL="$TMP/inst-fail.txt"
printf 'INSTRUMENTATION_STATUS: stack=java.lang.AssertionError\nFAILURES!!!\nTests run: 2,  Failures: 1\n' > "$INST_FAIL"

# -- case: good path (fake Darwin-arm64) -------------------------------------------------------------
c=good; make_fakes $c; stage_harness $c
run_harness $c pack "$TMP/$c/transfer" >/dev/null 2>&1 || bad good "pack failed"
[ -f "$TMP/$c/transfer/SHA256SUMS" ] && ok "pack writes SHA256SUMS" || bad "pack writes SHA256SUMS" "missing"
out="$(FAKE_INST_OUT="$INST_OK" run_harness $c run "$TMP/$c/transfer" 2>&1)"; rc=$?
[ "$rc" -eq 0 ] && ok "good path exits 0" || bad "good path exits 0" "rc=$rc: $out"
grep -q "smoke OK" <<<"$out" && ok "good path reports smoke OK" || bad "good path reports smoke OK" "$out"
grep -q "instrumentation OK" <<<"$out" && ok "good path reports instrumentation OK (count >= 2)" || bad "instrumentation OK" "$out"
grep -q "sys.boot_completed\|booted: serial=emulator-" <<<"$out" && ok "good path boots on owned serial" || bad "owned serial" "$out"
grep -q "avdmanager create avd" "$TMP/$c/log/avd.log" && ok "avdmanager create ran" || bad "avdmanager create" "not logged"
if grep -q "stdin-is-tty" "$TMP/$c/log/avd.log"; then bad "finite stdin for avdmanager" "stdin is a tty"; else ok "avdmanager stdin is finite (not a tty)"; fi
grep -q 'emulator -avd' "$TMP/$c/log/emu.log" && ok "emulator started with -avd" || bad "emulator started" "no -avd"
grep -qv 'server=tcp:203.0.113.9' "$TMP/$c/log/adb.log" && ok "inherited ADB_SERVER_SOCKET ignored" || bad "ignore inherited ADB route" "leaked"
grep -q "args=-s emulator-" "$TMP/$c/log/adb.log" && ok "adb calls use -s owned serial" || bad "adb -s owned serial" "missing"
grep -q "emu kill" "$TMP/$c/log/adb.log" && ok "teardown kills owned emulator via emu kill" || bad "teardown emu kill" "missing"
grep -q "am start -W -a android.intent.action.MAIN -c android.intent.category.LEANBACK_LAUNCHER -n studio.conspect.cast.tv/.MainActivity" "$TMP/$c/log/adb.log" && ok "Leanback intent sent with LEANBACK_LAUNCHER" || bad "Leanback intent" "not logged"
grep -q "am instrument -w -r -e class studio.conspect.cast.tv.TsExtractorInstrumentedTest" "$TMP/$c/log/adb.log" && ok "exact instrumentation class targeted" || bad "instrument class" "not logged"
[ -e "$TMP/$c/.emu-run-"* ] 2>/dev/null && bad "private run dir removed" "still present" || ok "private run dir removed on success"

# -- case: wrong serial/image (ABI mismatch) ------------------------------------------------------
c=wrongimage; make_fakes $c; stage_harness $c; run_harness $c pack "$TMP/$c/transfer" >/dev/null 2>&1
out="$(FAKE_ABI=x86 run_harness $c run "$TMP/$c/transfer" 2>&1)"; rc=$?
[ "$rc" -ne 0 ] && grep -q "wrong image" <<<"$out" && ok "wrong image/ABI is refused" || bad "wrong image refused" "rc=$rc $out"
grep -q "am start" "$TMP/$c/log/adb.log" && bad "no install/launch on wrong image" "launch happened" || ok "no install/launch on wrong image"

# -- case: failed emulator startup (process death) -----------------------------------------------
c=startdeath; make_fakes $c; stage_harness $c; run_harness $c pack "$TMP/$c/transfer" >/dev/null 2>&1
out="$(FAKE_EMU_DIES=1 FAKE_BOOT=0 CONSPECT_BOOT_TIMEOUT=6 run_harness $c run "$TMP/$c/transfer" 2>&1)"; rc=$?
[ "$rc" -ne 0 ] && grep -q "emulator process exited during startup" <<<"$out" && ok "startup death reported distinctly" || bad "startup death" "rc=$rc $out"

# -- case: zombie is treated as dead, not alive --------------------------------------------------
c=zombie; make_fakes $c; stage_harness $c; run_harness $c pack "$TMP/$c/transfer" >/dev/null 2>&1
out="$(FAKE_ZOMBIE=1 FAKE_EMU_DIES=1 run_harness $c run "$TMP/$c/transfer" 2>&1)"; rc=$?
grep -q "emulator process exited during startup" <<<"$out" && ok "zombie emulator is reported dead" || bad "zombie handling" "$out"

# -- case: boot timeout (never reaches sys.boot_completed=1) --------------------------------------
c=bootto; make_fakes $c; stage_harness $c; run_harness $c pack "$TMP/$c/transfer" >/dev/null 2>&1
out="$(FAKE_BOOT=0 CONSPECT_BOOT_TIMEOUT=3 run_harness $c run "$TMP/$c/transfer" 2>&1)"; rc=$?
[ "$rc" -ne 0 ] && grep -q "sys.boot_completed did not reach 1" <<<"$out" && ok "boot timeout is bounded and reported" || bad "boot timeout" "rc=$rc $out"

# -- case: accelerator missing (no KVM / hypervisor) ---------------------------------------------
c=noaccel; make_fakes $c; stage_harness $c; run_harness $c pack "$TMP/$c/transfer" >/dev/null 2>&1
out="$(FAKE_ACCEL=fail run_harness $c run "$TMP/$c/transfer" 2>&1)"; rc=$?
[ "$rc" -ne 0 ] && grep -q "accel: emulator -accel-check FAILED" <<<"$out" && ok "accel failure reported distinctly" || bad "accel failure" "rc=$rc $out"

# -- case: unsupported host (Linux arm64 has no official emulator) --------------------------------
c=linuxarm; make_fakes $c; stage_harness $c; run_harness $c pack "$TMP/$c/transfer" >/dev/null 2>&1
out="$(FAKE_UNAME_S=Linux FAKE_UNAME_M=aarch64 run_harness $c doctor 2>&1)"; rc=$?
[ "$rc" -ne 0 ] && grep -q "unsupported host" <<<"$out" && ok "Linux arm64 reported unsupported, not attempted" || bad "linux arm64" "rc=$rc $out"

# -- case: failed launch (am start not Status ok) ------------------------------------------------
c=launchfail; make_fakes $c; stage_harness $c; run_harness $c pack "$TMP/$c/transfer" >/dev/null 2>&1
# Override am start to report a failure.
sed -i 's/echo "Status: ok"/echo "Error: Activity class does not exist."/' "$TMP/$c/sdk/platform-tools/adb"
out="$(FAKE_INST_OUT="$INST_OK" run_harness $c run "$TMP/$c/transfer" 2>&1)"; rc=$?
[ "$rc" -ne 0 ] && grep -q "am start did not report Status: ok" <<<"$out" && ok "failed launch is reported" || bad "failed launch" "rc=$rc $out"

# -- case: test failure ---------------------------------------------------------------------------
c=testfail; make_fakes $c; stage_harness $c; run_harness $c pack "$TMP/$c/transfer" >/dev/null 2>&1
out="$(FAKE_INST_OUT="$INST_FAIL" FAKE_INST_RC=0 run_harness $c run "$TMP/$c/transfer" 2>&1)"; rc=$?
[ "$rc" -ne 0 ] && grep -q "instrumentation" <<<"$out" && ok "instrumentation failure is reported" || bad "test failure" "rc=$rc $out"

# -- case: zero tests (positive count required) --------------------------------------------------
c=zero; make_fakes $c; stage_harness $c; run_harness $c pack "$TMP/$c/transfer" >/dev/null 2>&1
out="$(FAKE_INST_OUT="$INST_ZERO" run_harness $c run "$TMP/$c/transfer" 2>&1)"; rc=$?
[ "$rc" -ne 0 ] && grep -q "test count" <<<"$out" && ok "zero tests is refused" || bad "zero tests" "rc=$rc $out"

# -- case: checksum mismatch (tampered APK) ------------------------------------------------------
c=tamper; make_fakes $c; stage_harness $c; run_harness $c pack "$TMP/$c/transfer" >/dev/null 2>&1
printf 'tampered' > "$TMP/$c/transfer/app-debug.apk"
out="$(run_harness $c run "$TMP/$c/transfer" 2>&1)"; rc=$?
[ "$rc" -ne 0 ] && grep -q "checksum verification failed" <<<"$out" && ok "tampered APK is refused before install" || bad "checksum" "rc=$rc $out"

echo
echo "emulator-smoke tests: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
