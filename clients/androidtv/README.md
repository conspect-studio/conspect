# Conspect Cast TV (Android TV receiver app)

Cast Connect receiver for Android TV and Google TV, `studio.conspect.cast.tv`. ADR-0114 slice 6 (app half),
decision 7. Two rungs: SRT (AES-256, MPEG-TS) and HLS. Not a Cargo workspace member.

Opened by hand it shows the idle screen: "Cast to this TV", the three steps in the sender's browser and the app
version (static, with no readiness or device state; `IdleScreenTest` lays it out at font scale 1.0 and 1.3 under
Robolectric). Launched by a cast, it validates
the LOAD URL (https, `/cast/<token>/master.m3u8`, 43-char token, no credentials, query or fragment), asks
`POST /cast/<token>/ladder`, tries SRT (5 s to the first frame, two automatic retries with 1 s / 3 s backoff on a fresh
negotiation), else plays HLS and remembers the SRT failure for that engine origin for 60 seconds (cleared at
once when SRT next renders a frame); the memory only feeds the ladder `skip` and never declines a Cast launch.
A stock Chromecast (Web Receiver) can never do SRT: it has no libsrt and no raw sockets. The token is held in memory only. The SRT passphrase is derived from the token and the one-time
`sid` (ADR decision 5.7) and set as a socket option, never in a URL.

## Build

**Live mobile sender limitation:** congestion-based bitrate adaptation is not enabled in the production rig.
Device-protection step-downs still apply. Before enabling the QUIC quality controller, coordinate its bitrate
limit with those step-downs, route resolution changes through encoder handover, and qualify recovery on a weak uplink.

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
- `app/src/androidTest/.../SrtMessagesInstrumentedTest`: the real `SrtDataSource` over loopback SRT: packet sequences in
  use, a real gap restarting at the next keyframe, receive timeout, close, the drop-counter fallback and a ten-second
  reader stall (`aTenSecondReaderStallRecoversAtAWholeKeyframe`). This checks the data source, not decoded playback
  or native memory use. Not run on any
  device yet; the TV capture run covers x86_64 only (see below), arm64-v8a and armeabi-v7a need their own run.
- Not written yet (device procedure): a synthetic TS through `TsExtractor` to the renderer's presentation time
  (`VideoFrameMetadataListener`), which gates the SRT `latency_ms` method; player recovery after a stall; libsrt discarding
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
| moq-android 0.5.3 and moq-ffi-android 0.4.27 (Kotlin bindings plus `libmoq_ffi.so`; source: [moq-dev/moq](https://github.com/moq-dev/moq)) | MIT OR Apache-2.0 |
| Rust crates compiled into `libmoq_ffi.so` | various permissive; list not yet audited (#1068) |
| JNA 5.19.1 (`libjnidispatch.so`) | Apache-2.0 OR LGPL-2.1-or-later |
| kotlinx-coroutines 1.11.0, kotlinx-serialization 1.11.0, Kotlin stdlib 2.4.20 | Apache-2.0 |
| AndroidX Browser (Custom Tabs) | Apache-2.0 |

No notice file is generated or edited here. The repo has no notice tooling for this app
(`tools/`, `scripts/`, `xtask/` have none); one that lists the dependency licences would need the Gradle
dependency list above as its input.

## Local emulator smoke (opt-in, #830)

`scripts/emulator_smoke.py` is attach-only. It does not start, reconfigure, replace or stop any adb server or emulator. It
connects to the operator's server and emulator, checks the named emulator, and runs the connected test. CI and Gradle sync
never run it.

### Prerequisites (operator-owned)

- A **dedicated local host**: an Apple Silicon macOS host or an x86_64 Linux host with KVM, used by one operator account.
  Not a shared or remote host. ADB and the emulator are reachable only on that host's loopback.
- An **adb server** the operator started and owns on numeric loopback. The harness uses `ADB_SERVER_SOCKET` if set (it must
  be `tcp:127.0.0.1:<port>` or `tcp:localhost:<port>`), otherwise the default `127.0.0.1:5037`. It does not start one.
- A **Google TV or Android TV AVD** that the operator started with the official SDK tools or Android Studio, using the
  arm64 image `system-images;android-36;android-tv;arm64-v8a` (Apple Silicon) or the x86_64 image (Linux with KVM).
  Install the SDK packages and accept the SDK licences yourself through `sdkmanager`; the harness never installs or accepts.

### Operator setup and teardown

```sh
# setup (operator): start the owned adb server and the dedicated AVD with the official tools
adb -L tcp:localhost:5037 nodaemon server   # or your usual adb server; keep it running
emulator -avd <your-tv-avd> -port 5554      # or start it from Android Studio's Device Manager
adb devices                                  # confirm the emulator-<port> serial is listed

# teardown (operator): stop only what you started
adb -s emulator-5554 emu kill               # stops that emulator
adb kill-server                             # only if you started this server and want it stopped
```

On macOS, a dedicated ADB server can use `adb -P 15039 nodaemon server` if the `-L` form is rejected.
Choose an unused port, verify that the new server listens only on loopback, and set
`ADB_SERVER_SOCKET=tcp:127.0.0.1:15039` for the emulator and every client command in this flow.
Stop only that dedicated server after the run. Do not expose ADB or emulator console ports to the network.

The harness requires the AVD name you pass with `--avd` to match what the emulator reports on its console
(`emu avd name`). It requires the serial to be `emulator-<even console port>`.

### Read-only local probe

For a quick preflight without a transfer directory, run this on the dedicated local host with the operator-owned ADB
server and selected Android TV AVD already running:

```sh
python3 scripts/emulator_smoke.py probe --serial emulator-5554 --avd <your-tv-avd>
```

`probe` uses the same protocol-pinned, explicitly serialized ADB checks as `smoke`. It checks the reported AVD name,
boot completion, API/ABI, Leanback feature, and that the installed `studio.conspect.cast.tv` app resolves to its
expected MAIN + LEANBACK_LAUNCHER activity. The app must already be installed; probe does not install, launch, or
otherwise mutate the app or emulator. A successful probe is only a host-side readiness/identity check: it is **not**
proof that the app launches, reaches foreground, or passes instrumentation on a real AVD. Use `smoke` for those checks.

### Two-sided flow

1. **Container** builds the two debug APKs and packs exactly them, with `SHA256SUMS`, into a transfer directory.
2. **Transfer** that directory to the dedicated host over an authenticated, explicit channel.
3. **Native host** verifies the transfer and runs the smoke against the operator's running emulator:

```sh
# container
python3 scripts/emulator_smoke.py build
python3 scripts/emulator_smoke.py pack /path/to/transfer
# dedicated host, after the authenticated copy
python3 scripts/emulator_smoke.py verify /path/to/transfer
python3 scripts/emulator_smoke.py smoke /path/to/transfer --serial emulator-5554 --avd <your-tv-avd>
```

For example, from the container, copy a newly packed directory with
`scp -o StrictHostKeyChecking=yes -r /path/to/transfer <host>:/path/to/new-parent/`, where the host key is already
trusted and the parent is a new, private directory on the host. Use the smoke script from the same source revision on
the host and record that revision and both APK digests. Keep emulator console authentication on the native host:
transfer the APK pair and checksum manifest, not console credentials. A tunnel to the ADB server alone does not
authenticate `adb emu avd name` from the container.

### Reuse a CI build instead of building in the container

Choose one successful Android job for the intended PR head. Record the run URL, attempt, PR head and **Built revision** from
the `Android smoke APKs` summary or the `Record APK build revision and digests` log step (normally a synthetic
merge commit on PRs). Extract `conspect-cast-tv-debug.apk` and `conspect-cast-tv-debug-androidTest.apk` from that
same job into an empty transfer directory. Keep just `app-debug.apk` and `app-debug-androidTest.apk`. Copy the two
checksum lines from the same build record into `SHA256SUMS`, without code fences or log timestamp prefixes.
Do not regenerate checksums from the downloads. Run `verify` and `smoke` as above; reject a mismatch, a missing
build record, or disagreement between the log and summary if both are available. Record both digests with the local result.

### Check the debug pair before device qualification

`verify` checks file names and hashes, not APK signatures. From the private transfer directory, with JDK 17 and the
native Android Build Tools on the host, check both files before installation:

```bash
set -eu
tools="${ANDROID_HOME:?}/build-tools/36.0.0"
for apk in app-debug.apk app-debug-androidTest.apk; do
  "$tools/zipalign" -c -P 16 4 "$apk"
  "$tools/apksigner" verify --print-certs "$apk"
done
```

Stop if either check fails or the signer certificate SHA-256 digests differ. A matching debug signer does not
authenticate the build source. Keep the original trusted manifest and exact build revision. ZIP alignment alone
does not prove native ELF segment alignment or operation on a 16 KiB page-size device.

For the unsigned release bundle, the Android CI job checks 64-bit ELF load segments. Within seven days, download
`android-qualification-unsigned-<github.sha>` from the successful Android job. Record the run, attempt, PR head and
actual checkout (normally the synthetic merge on a PR). Verify the extracted `app-release.aab` SHA-256 against both
`a` and `b` in the reproducibility step, not the artifact ZIP digest. This CI build uses a fixed test version; it
does not establish the identity of a later tagged or Play-delivered release. Repeat these checks for that release.

Use the approved
`bundletool` version to inspect the exact release bundle with `bundletool dump config --bundle=app-release.aab`.
Record the bundle SHA-256, tool version and `PAGE_ALIGNMENT_16K` result. This checks the bundle's request for ZIP
alignment, not the generated APKs. Verify alignment on the generated device APKs and run on a device that reports
`16384` from `adb shell getconf PAGE_SIZE` before claiming 16 KiB device acceptance.

### What `smoke` checks

1. The local `adb version` (no server, no host request) gives the client protocol: `1.0.41` maps to `0029`. The operator's
   server must answer `host:version` with exactly that 4-hex value, read with exact-size reads. A missing server is
   `no-server`; a non-hex, short, oversize or prematurely closed reply is `protocol`; a different protocol is `protocol`.
   Nothing is sent that could start or kill a server, and no device-client call runs before this check passes.
   The protocol is re-checked before every adb call, so a server replaced mid-run is caught at the next call.
2. The serial is `emulator-<even port>`, is an attached device, and its console reports exactly the `--avd` name.
3. `sys.boot_completed=1`, API 36, an expected ABI, and `android.software.leanback`.
4. The two staged APKs are copied to an owner-only private directory, checksum-verified there, and installed from that copy.
5. `cmd package resolve-activity` for MAIN + LEANBACK_LAUNCHER scoped to `studio.conspect.cast.tv` resolves to
   `studio.conspect.cast.tv/.MainActivity`. The harness then starts that component with `am start -W -n` and checks it is the
   resumed activity. The manifest filter has no `CATEGORY_DEFAULT`, so an implicit launch cannot match.
6. `am instrument -w -r -e class studio.conspect.cast.tv.TsExtractorInstrumentedTest` must exit 0, print exactly
   `OK (2 tests)` with two passing status records, and end with `INSTRUMENTATION_CODE: -1`.

Every device call passes `-s <serial>` and `ADB_SERVER_SOCKET` for the verified endpoint. Inherited routing variables are not
passed on. Each failure has a stable code (for example `no-server`, `serial`, `identity`, `boot`, `feature`, `install`,
`launch-resolve`, `launch-start`, `launch-foreground`, `instrument-count`).

### Limits and caveats

- This is not an isolation guarantee. The harness trusts the server and emulator the operator started. It checks the
  protocol and the serial's identity, not how the server was started. Do not run it against a server or emulator that
  other people or processes use.
- Narrow limit: the protocol is checked before each call, but an endpoint can still be replaced between that check and the
  adb client's own connection. The harness does not claim an absolute no-start or no-kill guarantee across endpoint
  replacement. Run on a dedicated host and do not replace the server during a run.
- The harness does not claim to disable USB or mDNS discovery on a server it does not own.
- Live proof is **pending**: no emulator boot, install, launch or instrumented run has been performed on any host yet.

### CI screenshot capture (#838)

`.github/workflows/android-tv-capture.yml` runs on a PR labelled `android-tv-capture`, or from a `ship/android-visual-*`
branch. On a GitHub-hosted x86_64 KVM runner, `scripts/ci_capture.py` boots the official
`system-images;android-36;android-tv;x86_64` image and runs `smoke` above on the debug APKs. It then installs the
non-debuggable release configuration, signed with a throwaway key made for that run, and takes `adb screencap` images of
it. That APK is not the Play-signed or Play-delivered build, and no Play key is used.

Images `01`–`03` are the cold start, resume and Cast LAUNCH states at font scale 1.0; `04-idle-font-1.3` is a cold start
after `settings put system font_scale 1.3`. Before each screencap the `uiautomator` dump must hold every `idle_*`
resource id with its exact text inside the 96,54–1824,1026 safe area, and the 1.3 sender line must be taller than at 1.0.
The dump cannot show ellipsis or overlap; the image review covers those.

The capture also passes `--srt-log` and `--head` to `smoke`, which then runs `SrtMessagesInstrumentedTest` by itself after the
2-test class (#834). It must report exactly six different passing tests of that class and a final `INSTRUMENTATION_CODE: -1`;
a skipped test is a failure. Its output is kept in `srt-messages.log` either way, and `provenance.json` `srt_messages`
records the tests, commit, installed app ABI and debug APK digests, read back from that log. A plain `smoke` does not run it.

The `android-tv-capture-<sha>` artifact (images, `provenance.json`, `smoke.log`, `srt-messages.log`) is uploaded only when every step and
attestation succeeded. A failed run uploads logs only. Neither holds an APK. The script owns and stops the adb server and
emulator, so it refuses to run outside CI. The workflow accepts no SDK licence. The images are evidence only after they have
been reviewed.

#### Playback and track menu (#848): Android-local, not Cast sender proof

After `01`–`04`, `ci_capture.py` keeps the same non-debug release APK and installs a companion test APK with the same
ephemeral test-only signer. It runs `PlaybackCaptureInstrumentedTest` (never part of the
smoke's `-e class`, so the smoke still expects 2 tests). The test starts the real `MainActivity` and its real `PlaybackSession`
HLS path against `scripts/playback_fixture.py`, which serves `scripts/fixtures/hls` (an ffmpeg test pattern and two sine tones:
1 video, 2 audio eng/spa, 2 WebVTT; regenerate with `scripts/make-hls-fixture.sh`, digests in `fixture-manifest.json`) from the
runner's loopback through `adb reverse`. The fixture's ladder answer is 404, so the app plays HLS. The test uses the real
HTTPS LOAD parser and hands the result to the activity's session. The fixture certificate is trusted only in the test
process and only for the capture duration. The release manifest and device trust store are unchanged.

`05-playback` is taken after the player reports a position and rendered-frame count that advanced and two screencaps 2 s apart
differ. `06-track-menu` follows a real `adb shell input keyevent KEYCODE_MENU` and shows the app's own dialog (#849): AUDIO and SUBTITLES
groups (Off first), language display names with the tag beside them, a check and "Selected" on the playing rows, and a separate
focus ring on the D-pad row. Rows are found by content description (`<Group>: <label>, selected|not selected`) and the ring by
`focused`. `07-audio-switched` follows one D-pad DOWN and CENTER and needs the player to report the second audio rendition selected and position and
frames to advance by fresh samples; `08-track-menu-reopened-spanish` reopens the menu and shows Spanish selected. The host then
sets font scale 1.3 and the test restarts the activity and plays again (position and frames gated again); `09-track-menu-font-1.3`
and `10-track-menu-font-1.3-last-row` (D-pad DOWN to the terminal row, fully inside the scroll area, no "more below" footer)
follow. The activity stays open between phases until the host acknowledges through the test feed (120 s bound each).
`provenance.json` records the installed APK digests, feed digests, request counts, key events and limits. The Cast sender,
normal device certificate trust, engine ladder, SRT and Play services are not exercised. Subtitle rendering is not shown (the app never selects a text track
by default, and the dialog only lists them).

### Tests

`python3 -m unittest discover -s scripts` also runs the capture script's checks.
From `clients/androidtv`, run `python3 -B -m unittest discover -s scripts -p 'test_emulator_smoke.py' -q`.
The suite uses a loopback smart-socket fixture and
a recording fake `adb`. No SDK, emulator or device is used. The cases cover transfer verification (including symlink, FIFO,
oversize and checksum refusals), private staging, endpoint validation, the no-server path, the no-kill/no-start guarantee,
serial and AVD identity, boot, feature and API checks, the launch resolve and start path, and instrumentation pass and fail
parsing.

## ISO library panel evidence

Use `iso-review-pair` on the candidate ref and pass its exact head as `sha`. The job builds the debug and test APKs
once and captures both forms in separate emulators. Record the successful run, attempt, job, and
`android-shell-iso-review-pair-<sha>` artifact name. Do not use the logs artifact. The individual modes are for diagnosis.

From each `phone` and `tablet` directory in the artifact, run `sha256sum --check --strict SHA256SUMS` (GNU coreutils). Do not
regenerate the manifest. Check that `provenance.json` names the expected SHA, run, form, device profile and image.
Compare its `debug_sha256` and `test_sha256` with the intended APK pair and across both forms. If they differ, do
not combine the captures as one qualification set. A checksum pass checks the downloaded bytes against the manifest;
it does not independently identify the build that produced the APKs.

Use the checksum-verified PNGs for the panel. Confirm that the provenance lists the full review suite at `1.0` and
the four repair states at `2.0` (`unplayable`, `no-export`, `repair-delete-confirm`, `repair-delete-cancel`) for
each form. Record each reviewer's model, score, and the screenshot hashes reviewed. This synthetic UI capture does
not replace the device tests for real recording or export.

## MoQ qualification evidence

Wait for the approved probe and receiver revisions before requesting a run. Record the workflow run, attempt, job,
and PR head. Use the successful job's `android-moq-probe-<sha>` artifact, not the separately uploaded diagnostic logs.
If source revision or receiver dependency checks fail before the probe starts, use the failed step's job log.
The `android-moq-probe-logs-<sha>` artifact can be absent because the probe has not created its log directory.

- In `source-revisions.txt`, verify the Android, probe and receiver commits, the refill patch path and SHA-256, and
  the requested outage duration (120 seconds by default; 600 only with `android-moq-long-offline`).
- In `provenance.json`, verify the same Android head. Record the APK and binary digests and verify the offline and
  online command results. Review the playback, publish and decode results; file presence alone is not a pass.
- Keep the evidence tied to this run. Do not substitute an ordinary CI APK or a log from a different attempt.

This uses synthetic media on the API 36 x86-64 emulator. It does not qualify physical devices, accounts, or production.

## Unified client shell (#850, foundation slice)

`studio.conspect.cast.tv.link`: a pure `LinkMachine` (unlinked → pending → linked; exact-rights review gate, TV/phone
Back, default-off independent camera/mic selectors, sticky local denial, stop/forget/revoke) with a phone/tablet/TV
`ShellScreen` and a `LAUNCHER` `ShellActivity`. The release runtime is always unlinked and says linking is not available:
there is no network, storage, sensor or media code in it, pending web#580 / engine #689. Non-live fixtures live in test
source and the debug-only `FixtureShellActivity` (`--es scenario approval|pending|linked|sharing|denied`).
