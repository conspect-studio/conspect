# Android offline key lab check (#850)

**Scope:** local AndroidKeyStore signing primitive on an owner-confirmed physical device, using synthetic Web `b721d8a924f3929852c938f63a99a1a02b0d79e6` proposal and decision bytes. The fixture thumbprint is not the generated key. This is not attestation, an installation binding, approved consent, a revocation test, or permission to enable pairing. Do not send the test data to a service.

## Operator prerequisites

- Use a dedicated disposable ARM64 API 36 lab device and an authorized USB host. Confirm physical custody, model and OS version independently; emulator indicators are only exclusion checks. Never use a customer's device or a personal profile. Do not clear, uninstall or replace an existing app. The debug APK has the **same package name** as production.
- Start with neither `studio.conspect.cast.tv` nor `studio.conspect.cast.tv.test` installed. If either is present, stop. Use a reviewed source SHA and matching debug and debug-instrumentation APKs built together (`:app:assembleDebug :app:assembleDebugAndroidTest` under `clients/androidtv`). Record SHA-256 of both APKs. Do not use a release key.
- Put the device in airplane mode, disable Wi-Fi, Bluetooth and tethering, disconnect Ethernet, and keep it isolated for the entire test. The test checks network state before and after, not continuously. No account, camera or microphone access. Do not grant runtime permissions. Use only the two test APKs on that device, and only the class below. Never run the camera suite on the physical device.

From `clients/androidtv`, set `ANDROID_SERIAL` locally to the operator-selected USB serial. Check both package names before either install, including packages retained for other users. Use `-R` on **each** install: [Android 16 permits replacement by default](https://android.googlesource.com/platform/frameworks/base/+/android16-release/services/core/java/com/android/server/pm/PackageManagerShellCommand.java#3429). Omitting `-r` is not a safeguard. Never add `-g`.

Run in Bash with Python 3.11+; require the entire subshell to exit zero. The local
parser consumes raw instrumentation stdout without saving it. A broken pipe,
nonzero adb exit, unfamiliar runner output or missing aggregate is not evidence.

```bash
(
set -euo pipefail
packages=$(adb -s "${ANDROID_SERIAL:?}" shell pm list packages -u studio.conspect.cast.tv)
if [ -n "$packages" ]; then
  echo 'Stop: existing package or unexpected package query output.' >&2
  exit 1
fi
adb -s "$ANDROID_SERIAL" install -R -t app/build/outputs/apk/debug/app-debug.apk
adb -s "$ANDROID_SERIAL" install -R -t app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk
result=$(adb -s "${ANDROID_SERIAL:?}" shell am instrument -w -r \
  -e class studio.conspect.cast.tv.link.LabKeyProof \
  -e labKey disposable-offline-b721d8a9 \
  studio.conspect.cast.tv.test/androidx.test.runner.AndroidJUnitRunner | python3 -B scripts/inspect_iso_lab_key.py) || exit 1
printf '%s\n' "$result"
)
```

Stop on any install failure. No retry with broader permissions. Afterward follow the lab owner's disposal procedure for this dedicated device. If the process was interrupted, assume a test alias may remain until the lab profile is retired.

## Record the result

Require one `INSTRUMENTATION_STATUS: lab_key=b721d8a9,tee,opaque,verified,changed-rejected,deleted,stale-rejected` row (`strongbox` also acceptable in place of `tee`), exactly one successful test, `OK (1 test)` and final `INSTRUMENTATION_CODE: -1`. A row alone is not success. Software or unknown security level, missing row, skip, abort, disconnection, lost isolation or any failure is **not hardware evidence**. StrongBox is not explicitly requested. The AVD's separate `offline_key` row is never a substitute.

Report only the reviewed source SHA, both APK digests, generic model/OS, operator-confirmed physical isolation, aggregate level and result to #850 and Web #580. Do not post serials, device fingerprints, logs, aliases, keys, signatures or receipt contents. Web/engine acceptance of hardware identity and authoritative in-flight revocation remains independent.
