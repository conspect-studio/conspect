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

`scripts/emulator_smoke.py` (Python stdlib only) runs an Android TV emulator smoke: an isolated AVD, a Leanback
launch and the instrumented test. It is opt-in; CI and Gradle sync never run it. The flow is two-sided and no ADB or
emulator port crosses the host boundary.

1. **Container** builds the two debug APKs and packs exactly them, with `SHA256SUMS`, into a transfer directory.
2. **Transfer** that directory to the native host over an authenticated, explicit channel.
3. **Native host** verifies the transfer, checks acceleration and SDK prerequisites, then runs the smoke.

```sh
# container
python3 scripts/emulator_smoke.py build
python3 scripts/emulator_smoke.py pack /path/to/transfer
# native host, after the authenticated copy
python3 scripts/emulator_smoke.py verify /path/to/transfer
python3 scripts/emulator_smoke.py doctor
python3 scripts/emulator_smoke.py run /path/to/transfer
```

Images: `system-images;android-36;android-tv;arm64-v8a` on an Apple Silicon macOS host and
`system-images;android-36;android-tv;x86_64` on an x86_64 Linux host with KVM. Linux arm64 has no official emulator
package for this harness and is reported `unsupported`, never attempted.

Isolation and ownership: the run starts its own adb server on numeric loopback (`adb -L tcp:127.0.0.1:<port> nodaemon
server`) with `ADB_USB=0 ADB_MDNS=0 ADB_EMU=0`. Those are the exact-`0` switches in AOSP platform-tools-35.0.2
`client/main.cpp` (lines 135, 139, 149): mDNS, USB and the emulator scanner stay off, so the only registration path is the
emulator's own `emulator:<port>` notification (`ANDROID_ADB_SERVER_PORT`), which AOSP `adb.cpp` handles directly. The harness
reads back `adb server-status` and refuses a server whose `version` is not the qualified Platform-Tools `35.0.2` or whose
forced-backend flags are set. The client talks only to that numeric loopback server (`ADB_SERVER_SOCKET=tcp:127.0.0.1:<port>`).
Inherited routing and discovery variables (`ADBHOST`, `ADB_SERVER_SOCKET`, `ANDROID_SERIAL`, `ANDROID_ADB_SERVER_HOST`,
`ANDROID_ADB_SERVER_PORT`, `ANDROID_ADB_SERVER_ADDRESS`, `ADB_LIBUSB`, `ADB_MDNS_OPENSCREEN`, `ADB_LOCAL_TRANSPORT_MAX_PORT`,
`ADB_MDNS_AUTO_CONNECT`, `ADB_TRACE` and others) are dropped from every child. Port reservation is a bind probe: it reduces
collisions and never claims a reservation; if a child cannot bind, the run fails closed. This is a single-user dedicated
host requirement: another local process can still take a port between the probe and the bind, and the run then fails.

Staging: the transfer is copied into a private, owner-only run directory with `O_NOFOLLOW`, and the copies are checksum-verified
before install. Install reads only from that private directory.

Signals: an INT, TERM or HUP that arrives during spawn is recorded and raised once the owned children are registered, so
no child is orphaned. Teardown ignores signals while it stops both owned process groups.

Launch: `cmd package resolve-activity --brief -a MAIN -c LEANBACK_LAUNCHER -p studio.conspect.cast.tv` must resolve to
`studio.conspect.cast.tv/.MainActivity`; the harness then starts that component explicitly with `am start -W -n`, because the
manifest filter has no `CATEGORY_DEFAULT` and an implicit launch cannot match. Pass criteria: `am start -W` reports
`Status: ok` for that activity and the resumed activity matches it; `am instrument -w -r -e class ...TsExtractorInstrumentedTest` exits 0,
prints exactly `OK (2 tests)` with two passing status records, and ends with `INSTRUMENTATION_CODE: -1`. Any other result
fails with a stable code (for example `identity`, `launch-resolve`, `instrument-count`, `timeout`).

Negative tests (no SDK, emulator or device): `python3 -m unittest -q scripts/test_emulator_smoke.py` (42 cases) covers
transfer set and checksum rejection, symlink and FIFO refusal, port collision fail-closed, identity refusal, the adb routing
and discovery policy, the explicit component launch, the launch resolve and foreground checks, instrumentation transport,
count and failure rejection, teardown scope, a real cross-process SIGTERM during teardown, one-shot signal handling, and
timeout and child-death handling.

Status: the emulator boot, install, launch and instrumented run are **not yet proven live** in this repository. The harness
and its negative tests are verified. Live proof needs an Apple Silicon macOS host or an x86_64 Linux KVM host with an
account-owner accepted SDK licence; this harness never accepts a licence.
