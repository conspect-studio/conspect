# Conspect Cast TV (Android TV receiver app)

Cast Connect receiver for Android TV and Google TV, `studio.conspect.cast.tv`. ADR-0114 slice 6 (app half),
decision 7. Two rungs: SRT (AES-256, MPEG-TS) and HLS. Not a Cargo workspace member.

Opened by hand it shows "Cast from Conspect to this TV" and the app version. Launched by a cast, it validates
the LOAD URL (https, `/cast/<token>/master.m3u8`, 43-char token, no credentials, query or fragment), asks
`POST /cast/<token>/ladder`, tries SRT (5 s to the first frame, two automatic retries with 1 s / 3 s backoff on a fresh
negotiation), else plays HLS and remembers the SRT failure for that engine origin for 60 seconds (cleared at
once when SRT next renders a frame); the memory only feeds the ladder `skip` and never declines a Cast launch.
A stock Chromecast (Web Receiver) can never do SRT: it has no libsrt and no raw sockets. The token is held in memory only. The SRT passphrase is derived from the token and the one-time
`sid` (ADR decision 5.7) and set as a socket option, never in a URL.

## Build

JDK 17 or 21 and the Android SDK (platform android-37.0, build-tools 36.0.0; Gradle 9.6.0, AGP 9.5.1 and srtdroid 1.10.1 need compileSdk 37) are needed. Nothing is installed system-wide
by the repo; a local setup uses `.jdk/`, `.sdk/` and `.gradle-home/` (all gitignored):

```sh
export JAVA_HOME=$PWD/.jdk ANDROID_HOME=$PWD/.sdk GRADLE_USER_HOME=$PWD/.gradle-home
./gradlew --no-daemon assembleDebug testDebugUnitTest lint
# APK: app/build/outputs/apk/debug/app-debug.apk (debug-signed)
```

CI job `android-tv` runs the same command, the release-tool tests and a two-build reproducibility check, and
uploads `conspect-cast-tv-debug.apk` (14 days). Release builds, upload signing and the Google Play internal-track
publisher (ADR-0115 slice 0) live in `release/` and `.github/workflows/android-release.yml`; see
[the runbook](../../docs/runbooks/android-play-release.md).

## Install

```sh
adb connect <tv-ip>:5555        # or USB debugging
adb install -r app-debug.apk
```

## Operator steps (device-only, ADR-0114 section 9)

1. Cast SDK Developer Console, application `8E05190C`: add the Android TV package `studio.conspect.cast.tv`.
2. Same Console: register the Cast serial number of each test device (the software serial in the device's Cast
   settings), then reboot it. A sideloaded app is launched only on a registered device.
3. On the device: enable developer options and debugging; install the APK with `adb install`.
4. Firewall: confirm UDP 9010 reaches the engine from the TV's network.
6. Device tests: SRT photograph on the Android TV device, "app not installed" and "SRT port blocked".
8. Release signing key: done (Play upload key, 1Password and GitHub environment `play-internal`; see the runbook).
10. Licence notices (libsrt MPL-2.0 source offer, Apache-2.0 notices) before the APK goes beyond test devices.
    Legal text is not written as engineering work.

## Device-only tests

- `app/src/androidTest/.../TsExtractorInstrumentedTest`: `TimestampAdjuster(MODE_NO_OFFSET)` keeps the wire PTS
  and unwraps the 33-bit cycle (needs an emulator or a TV; CI does not run it).
- Not written yet (device procedure): a synthetic TS through `TsExtractor` to the renderer's presentation time
  (`VideoFrameMetadataListener`), which gates the SRT `latency_ms` method; the reader stall; libsrt discarding
  rather than growing when the player stops reading; the launch, decline and fallback behaviour.

Until the first two pass on a device the SRT latency method stays `unavailable` and only `first_frame_ms`
is reported.

## Licences

| Component | Licence |
| --- | --- |
| libsrt 1.5.7 (shipped unmodified as a shared library; source: [Haivision/srt](https://github.com/Haivision/srt)) | MPL-2.0 |
| srtdroid (JNI binding) | Apache-2.0 |
| OpenSSL 3.5.1 (libsrt's crypto, built into srtdroid) | Apache-2.0 |
| AndroidX Media3 | Apache-2.0 |
| Google Play services Cast TV | Google's SDK terms (proprietary) |

No notice file is generated or edited here. The repo has no notice tooling for this app
(`tools/`, `scripts/`, `xtask/` have none); one that lists the dependency licences would need the Gradle
dependency list above as its input.

## Local emulator smoke (opt-in, #830)

`scripts/emulator-smoke.sh` runs an Android TV emulator smoke for the connected test and a Leanback launch. It is opt-in;
CI and Gradle sync never run it. The flow is two-sided and no ADB or emulator port crosses the host boundary:

1. **Container** builds the two debug APKs (`build`) and packs only them, with `SHA256SUMS`, into a transfer directory (`pack`).
2. **Transfer**: copy that directory to the native host over an authenticated, explicit channel. Do not expose ADB.
3. **Native host** verifies the checksums (`unpack`), checks acceleration and SDK prerequisites (`doctor`), then runs
   `run <dir>`: an isolated AVD, a fresh emulator home, a private port pair, install, a Leanback launch and the
   instrumented test, then teardown.

```sh
# container
scripts/emulator-smoke.sh build
scripts/emulator-smoke.sh pack /path/to/transfer
# native host (after authenticated copy of /path/to/transfer)
scripts/emulator-smoke.sh doctor
scripts/emulator-smoke.sh run /path/to/transfer
```

Images: the official Android TV arm64 image `system-images;android-36;android-tv;arm64-v8a` on an Apple Silicon host
(macOS) and `system-images;android-36;android-tv;x86_64` on an x86_64 Linux host with KVM. Linux arm64 has no official emulator
package for this harness and is reported unsupported, not attempted.

Isolation and safety: a fresh `ANDROID_AVD_HOME` and `ANDROID_EMULATOR_HOME` per run (never the shared AVD store); a
private console/ADB port pair chosen by a bind probe; every `adb` call uses `-s <owned serial>`; inherited ADB routing
variables (`ADB_SERVER_SOCKET`, `ANDROID_SERIAL`, `ANDROID_ADB_SERVER_PORT`) are ignored. Teardown stops only the emulator
the run started (SIGTERM, then SIGKILL after a bounded wait) and removes its private state. `avdmanager` gets a finite
stdin answer. SDK licences must be accepted by an account owner through the official `sdkmanager`; this harness never
accepts them.

Pass criteria: `sys.boot_completed=1` on the owned serial, ABI matching the image, `am start -W` reporting `Status: ok`
for `MAIN`+`LEANBACK_LAUNCHER`, the launched activity resumed, and `am instrument -w` reporting `OK` with at least two tests
from `TsExtractorInstrumentedTest`. Any other result fails with a specific message.

Fake-tool tests (no SDK, emulator or device): `scripts/emulator-smoke.test.sh` covers the good path and the wrong image,
startup death, a zombie emulator, boot timeout, missing acceleration, unsupported host, failed launch, test failure, zero
tests, tampered APK and teardown.

Status: the emulator boot, install and instrumented run are **not yet proven live** in this repository. The harness and its
fake-tool tests are verified; the live proof needs an Apple Silicon macOS host or an x86_64 Linux KVM host with an
account-owner accepted SDK licence.
