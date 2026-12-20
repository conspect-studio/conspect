# Qualifying Android camera recording and concurrent sharing

**No physical profile is qualified by this document.** Use this procedure for
[Android #860](https://github.com/conspect-studio/conspect/issues/860) before
claiming support for a device. A local-only result does not pass the first-release
requirement for simultaneous live delivery. Keep the [interop proposal](../architecture/android-iso-live-capture-interop-proposal.md)
separate from accepted authorization and transport decisions. If a required control,
receiver or measurement is unavailable, record **not tested**, not a pass.

## Define one profile per result

Keep the exact hardware/OS build, camera selection, orientation, encoder, storage
class, app revision and build type in the restricted test record. Publish a profile
alias, form factor, Android API, app revision and aggregate results only. Repeat
after changing any of those inputs. Test a phone and tablet separately. A TV or
other device without a suitable camera must still support playback without sensor
permission; it is not a successful recording profile.

| Candidate | Required observations |
|---|---|
| Offline, silent | Camera only; no microphone access or audio track. No account, pairing, network or receiver. |
| Offline, audio | Same camera, explicit local microphone choice; audible test signal and AAC, no live source. |
| Both | One selected camera feeding local MP4 and an independently authorized test receiver. Run all four local/live microphone combinations. Verify actual receiver media, not just a connected socket. |
| Share only | No new local clip. Verify camera alone, microphone alone with camera denied, then both tracks. |

Use a consented test scene with a moving numbered target and a synchronized light
and sound marker. Do not use customer media. Start each run with all choices off.
Verify the selected camera, destination, recording state, duration, space estimate,
microphone level when enabled, and separate stop controls on the **actual** build.
Record missing controls as failures of the relevant product check. Do not use an
instrumentation command, a fixture or a remote event to start a physical take.

### Distinguish two and three camera outputs

For each Both run, record whether a live camera preview was requested during
capture, not just shown before Start. Record the actual Camera2 output count and
whether the moving target advances in the preview, the decoded local file and
the authorized receiver. A two-output run (recording and sharing) cannot qualify
a third preview output. A local encoder test cannot establish receiver delivery.

The current direct-surface path requires API 29 or later and an affirmative
`isSessionConfigurationSupported` result for three outputs. Record a negative
answer, exception or missing query separately from a session that configured but
failed to deliver frames. Do not silently drop an output to obtain a pass. If
the configuration cannot be observed, leave that profile **not tested**. After
each independent Stop, verify fresh motion on the surviving destination and
note whether an active preview continued. Do not count a frozen frame as motion.

## Plan space before capture

The requested local profile is 1280×720 AVC, nominal 30 fps, 5,000,000 bit/s,
with optional 48 kHz AAC at 128,000 bit/s. These are requests, not measurements.
For 30 minutes with audio, budget at least 1,269,180,000 bytes per copy
(`1,800 × 5,128,000 × 1.1 / 8`). Allow for inputs plus final mux, a separate
export, existing clips, OS reserve and any receiver copy on its own volume.
For this example start with at least 5 GiB free on the handset, more if the
platform requires it. Recheck between runs; actual variable-rate files can exceed
the estimate. Never fill a host or device to induce a fault. Use a bounded test
quota or an injected storage failure in a separate diagnostic run and label it.
Do not remove earlier takes to make a check pass. Delete only the test copies
after verifying results and retention instructions.

## Collect the baseline

1. In airplane mode with Wi-Fi and mobile data off, record offline from a cold
   launch. Test 60 seconds three times and at least 30 minutes once per recording
   profile. For Both, use an isolated authorized network instead, after the
   receiver and grant path are approved. Repeat with a warm device. Record thermal
   warnings, stop reason and peak space used; do not suppress a warning.
2. Play the private clip, seek near the start, middle and end, restart the app,
   and play again. Cancel one export, then explicitly export a copy to an empty
   local folder. Confirm no timing sidecar or automatic upload. Delete the private
   test clip and verify the chosen export survives. Verify unrelated clips remain.
3. With the export on a restricted analysis machine, set `clip` to its absolute
   path. Record the tool version. Inspect streams and decode **all** media through
   EOF, not just a thumbnail. These commands do not write another media file:

   ```sh
   ffprobe -v error -count_frames -show_entries \
     stream=index,codec_type,codec_name,width,height,sample_rate,channels,time_base,duration,nb_read_frames \
     -of json "${clip:?set the local export path}"
   ffmpeg -nostdin -v error -xerror -i "${clip:?}" -map 0:v:0 -map '0:a?' -f null -
   ```

4. Check both exit codes and the actual stream count. Require exactly one AVC
   video and exactly the selected audio count (zero or one AAC). Check displayed
   rotation against the target. Confirm a real marker is audible when requested;
   silent AAC is not proof. Compare the receiver independently with the selected
   live tracks. Store only aggregate statistics outside the test environment.

### Aggregate check for a local export

From the repository root, with Python 3 and FFmpeg tools on PATH, select the
expected **recording** microphone choice before inspecting a finished, unchanged
test export. Use `silent` instead of `mic` for a video-only recording:

```sh
python3 -B clients/androidtv/scripts/inspect_iso.py --audio mic --min-span-seconds 1800 "${clip:?}"
```

Use `60` for the short trials. Record a few extra seconds: the span runs from
the first decoded picture PTS to the last, without assuming a final frame duration.
The check compares exact time-base ticks, not the rounded container duration.
`picture_span_us_floor` reports whole microseconds. Omitting the minimum leaves
`minimum_span_met` null, not passed. A long span alone cannot establish continuous
capture, real elapsed time or synchronization.

The checker expects encoded 1280×720 AVC and optionally 48 kHz AAC. It decodes
through EOF and reports aggregate picture cadence, intervals and decoded audio
coverage without printing the path, media or timestamps. Exit 2 means inspection
failed (including an unexpected profile); 1 means a count mismatch or a missed
cadence, requested span, signal or coverage target; 0 means **only these checks**
succeeded. Compare `indexed_pictures` (video stream `nb_frames`) with decoded
`pictures`. A missing count is `null`, not evidence of a match. Investigate a
mismatch even at steady cadence: edit lists as well as incomplete decode can
cause one. Equal counts do not establish picture integrity. Coverage counts the union of
decoded audio intervals within the first-to-last picture span. More than 500 ms
or half the span uncovered, whichever is smaller, fails. Inspect even smaller
gaps. Silent samples still count as covered. Check intended duration, orientation,
actual sound, synchronization, recovery and receiver output independently.

For a silent offline export from the same camera profile, optionally add
`--require-ordered-video` to screen for incompatibility with the shared AAC
remux path. `video_packet_order_violations` counts video packets with negative
PTS or PTS no greater than the preceding packet's (one count per packet).
It is `null` without the flag. A nonzero count returns 1; missing PTS or a
packet count unequal to the decoded picture count returns 2. Reordered AVC
(for example B pictures) can play perfectly yet fail this check. Do not
disqualify offline playback on that basis. The current shared mux requires
increasing input PTS; investigate that profile before qualifying Both. Neither
FFmpeg packet order nor an offline take proves Android extractor behavior or
the encoder configuration during simultaneous capture.

For mic takes, `audio_gap_count` counts distinct uncovered intervals, including
leading and trailing gaps. `max_audio_gap_us_ceil` rounds the longest up to whole
microseconds. Both are zero for complete coverage and `null` without an audio
track. Compare them with `uncovered_audio_us` (total): one 500 ms gap and two
250 ms gaps have the same total. These diagnostics do not change the coverage
threshold. Even a one-tick timestamp discrepancy can register as a gap; verify
suspected dropouts against the original signal.

Compare `leading_audio_gap_us_ceil` and `trailing_audio_gap_us_ceil` to distinguish
late microphone onset from early cutoff. They measure uncovered time before the
first and after the last decoded audio coverage within the picture span, rounded
up separately. Both are `null` for silent profiles or no overlap; in the latter
case `audio_coverage_ok` is false. A missing first packet is not evidence of a
shift in subsequent content. These measures cannot detect recorded silence or
establish lip sync. Use the calibrated markers for that comparison.

`gaps_over_50ms` counts decoded picture intervals longer than 1.5 nominal frames
at 30 fps. It includes all `gaps_over_100ms`. Only the latter count fails the
interval target. Check both counts before estimating drift: a 66.7 ms gap can
coexist with an acceptable average rate. Never fit across that gap. The private
Android timing record uses the 50 ms threshold in extractor order, not decoded
picture order. Reordering and time-base rounding can make the counts differ;
neither count alone proves camera frame loss.

For a moving or numbered target, `--compare-pictures` adds a decode pass to
count `identical_adjacent_pairs` and `longest_identical_run_frames`. Three
identical consecutive pictures count as two pairs and a run of three. Both
fields are `null` without this option. Frame hashes stay in memory and are
not reported. A static scene can repeat; compression or noise can also make
a frozen scene differ pixel by pixel. Inspect the target independently.
These counts do not change cadence acceptance. A comparison that cannot
account for every decoded picture is an inspection error (exit 2).

For a microphone trial with a deliberate, clearly audible marker, add
`--require-signal` to the command above. This optional screen requires at least
one decoded audio peak at or above −40 dBFS within the picture span. A tone
before the first picture or after the last does not count. `signal_detected`
is `null` without the option; `false` causes exit 1. A silent profile with the
option is an invalid request (exit 2). The threshold is a diagnostic, not an
audio quality target. Noise or a single click can pass it. Listen for the
specific marker and compare its timing independently.

## Exercise failure boundaries

Run one fault per fresh take. Observe at least 10 seconds before and after each
event where a consumer should survive. Use a new local action and authorization
for any later live session. No restart on resume, connectivity or permission return.

| Event | Evidence required |
|---|---|
| Stop live, network outage, denied ingest, receiver stall, grant loss | Affected forwarding stops; the same ISO continues across the marker, with no new take, missing selected track or hidden timeline reset. Check receiver teardown and unrelated routes. |
| Stop ISO with both, only video or only mic still shared | Clip becomes playable and stops growing. Verify new decoded pictures and/or usable audio after save on each remaining track, nothing on a revoked track. No second camera open. |
| Stop all, lock, background, camera permission loss | Check OS sensor activity, last accepted media, final state and absence of restart. A platform kill requires a recovery check, not a clean-stop claim. |
| Microphone permission loss | No further mic delivery. An audio-required recording must not silently become silent video. Repeat with both microphone choices off; distinguish process death from an app stop. |
| Low quota, stalled storage, failed mux, abrupt process death | Measure detection, writer stop and file disposition separately. Check retained live consumers where safe. Reopen twice: no duplicate, no false complete or silent fallback. A playable interrupted clip stays identifiable; an unusable tail is not a successful take. Check earlier clip integrity. |

## Evaluate the evidence

These are **proposed qualification targets**, not measured results or changes to
runtime thresholds. Record worst cases, not just averages. Keep profiles on hold
where a target is missed, unsupported or unmeasurable until owners review it.

- **Picture and audio:** zero decode errors or unexpected streams on clean takes.
  From decoded presentation times in the stream time base compute `(N−1)/span`
  for N pictures and positive first-to-last span in seconds. Target 29–31 fps
  over a full baseline, no repeated/regressing presentation time and no interval
  over 100 ms. Report every gap count and maximum separately for ISO and receiver.
  Check the numbered target for duplicated content. Measure light/sound offset at
  start and end, correcting for the known marker and propagation delay; propose
  absolute offset plus measurement uncertainty ≤ 80 ms at each. The app's coarse
  audio-coverage check is not a lip-sync test.
- **Stop and recovery:** no new admission to a revoked consumer after the local
  revocation boundary. Distinguish queued receiver data from new capture. Measure
  stop-to-sensor-idle for the last consumer (target ≤ 3 s), clean stop-to-playable
  and relaunch-to-disposition (proposed ≤ 30 s each for 60 s clips). For longer
  clips report actual mux and recovery time separately; do not extrapolate. Require
  zero previously saved clips lost, zero cancelled clips recovered and zero
  duplicate or mislabelled takes. Report unrecoverable tails explicitly.
- **Multicamera:** capture a calibrated common optical/electrical reference on two
  physical devices at start and 30 minutes. Require defensible frame association.
  Report signed pairwise offsets, change in offset, elapsed reference interval and
  uncertainty at both endpoints. For an uninterrupted interval, divide offset
  change by elapsed time in the same units and multiply by one million for ppm;
  bound the difference with both endpoint uncertainties and include reference
  error. Never fit across a gap or reopen. Apply the proposal's separate ≤ 20 ms
  error and ≤ 20 ms uncertainty targets at each endpoint. Without a validated
  mapping retain `DEVICE_UNSYNCHRONISED`; arrival time, nominal cadence and matching
  wall clocks are not proof.

For each row attach the profile alias, revision, mode, chosen tracks, run count,
fault, measured values and units, uncertainty, pass/fail/not-tested, reviewer and
blocking issue. Keep raw timing, media, hardware identifiers and connection details
private. Link the reviewed summary to #860 and the release review. A successful
emulator run, app signing or upload cannot substitute for this record.

### Calculate two-camera drift offline

Use `python3 -B clients/androidtv/scripts/iso_drift.py < observation.json` from
the repository root. Provide one UTF-8 JSON object (at most 4096 bytes). Use only
integer microseconds. This **synthetic** example exercises the calculation:

```json
{
  "calibrated": true, "continuous": true,
  "elapsed_us": 1800000000, "elapsed_error_us": 1000,
  "start": {"a_us": -1000, "b_us": 2000, "a_error_us": 10, "b_error_us": 20},
  "end": {"a_us": 3000, "b_us": -3000, "a_error_us": 20, "b_error_us": 40}
}
```

At each marker enter each camera's signed timing residual relative to the same
reference (positive = late), not the device timestamp. Use a fixed calibration;
do not realign the end marker. Include frame association, reference and calibration
errors in each nonnegative absolute bound. Enter the elapsed reference interval
and its own absolute error. Round uncertainty outward. Set `calibrated` and
`continuous` only after independent verification of the mapping and both complete
timelines. The tool trusts those observations; it cannot detect gaps in the media.

The example gives B minus A of +3000 then −6000 µs, a change of −9000 µs,
and −5 ppm with bounds [−5.050003, −4.949997]. Both endpoint checks pass, but
the shortest possible interval is 1 ms short of 30 minutes. Capture extra time.
An exit code of 0 means only that an estimate exists. Inspect both result flags
and review the bounds; neither flag proves frame lock. A refused observation
(exit 2) provides no drift result. This calculation never changes clip metadata.
