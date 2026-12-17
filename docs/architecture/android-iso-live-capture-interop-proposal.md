# Android ISO and live capture interop proposal

**Status:** Proposal for cross-owner review; not an accepted wire contract or implementation authority
**Scope:** Engine-facing design for Android #860 local ISO capture concurrent with the #852 live source path.
**Related contracts:** [ADR-0115](../decisions/ADR-0115-conspect-android-app.md), Android #850, engine #689, engine #852, Web #580 and #689.

## Purpose and boundary

Android owns the camera session, the private ISO file, recovery, local consent and the camera's capture clock. The engine owns grant/object checks, live ingest admission, source projection and the fixed-cadence programme clock. Web owns pairing/grants and any accepted signalling or proof contracts. This note defines proposed media-time semantics only; it does not define or imply an HTTP route, signalling endpoint, grant format, proof format, or activation.

Record ISO and publish live are independent consumers of the same camera capture session when Android's Camera2/CameraX device and encoder budget allow it. Both modes may run together only after the user explicitly chooses both modes and separately consents to local recording and the exact live destination. The ISO path writes locally; the live path sends encoded media to an already-authorized, explicitly started session. A live grant does not grant local recording, clip upload, or retention. Local record-only works offline and without a Web or engine connection.

A failure in one consumer must not silently convert, authorize, or stop the other. Live grant loss, revoke, expiry, network failure or ingest denial stops only the affected live leg; it does not stop or delete the separately consented local ISO take. Local Stop ISO stops and finalizes the take; Stop Live stops only its live leg; Stop All stops both. Platform lifecycle and required-permission loss are different: lock/background ends both camera paths; camera permission loss ends the camera session, including ISO and live video. RECORD_AUDIO loss ends an ISO take that requires audio: the current recorder cannot detach audio and silently continue as video-only. It also ends any live audio leg that requires that permission. Finalize or recover the local file and report interruption; do not silently downgrade. None of these events pauses or re-times engine output.

## Time model

### Three distinct times

1. **Capture diagnostics** may observe Camera2 `onCaptureStarted` timestamps, but these transient, unassociated events are diagnostics only; they do not define a frame timeline for the current MediaRecorder-backed ISO path. Do not persist or expose raw timestamps or infer association from callback order, nominal cadence, or proximity. Any future associated frame timeline requires a separate metadata consumer and verified association to each ISO/live frame. Until then retain only bounded relative sensor spans and counters in device-local diagnostics.
2. **ISO presentation time** is the original MP4 media timeline. `MediaExtractor.sampleTime` reports observed integer microseconds, not native MP4 ticks. The app currently configures 1280×720 and `Range(30,30)` and requests nominal 30 fps. The configured nominal frame interval is exactly 1/30 s (33,333,333⅓ ns); for N observed frames, the nominal first-to-last span is (N−1)/30 s. These are configuration-derived expectations, not a guarantee of observed cadence or a sensor timestamp mapping. Measure exact frame count N and each integer microsecond sample-time delta from each finalized file; report observed count separately from requested rate and retain every irregular interval/gap. Report native container time base/ticks only when a verified container parser supplies them. Do not relabel encoder PTS as camera sensor time.
3. **Engine output time** is the existing fixed-cadence integer tick. The engine samples the latest usable live source frame and restamps every programme output PTS/DTS from its own tick counter. Camera capture time must never become engine output PTS/DTS and input arrival must never pace the output clock.

The current Android device/media path is unaligned to any common capture clock: MediaRecorder does not expose CaptureResult per encoded frame. A separate metadata consumer plus proven frame association would be required before source-time alignment can be claimed. Until that exists, preserve measured MediaExtractor sample times as local presentation time, mark cross-camera alignment unknown, and do not claim sensor-clock ordering or drift. The ISO file and live stream are separate encoded representations of the same capture session, not byte-identical deliverables.

### Clock reference and uncertainty

Each proposed take record uses a random, take-local clock handle that has no device, account or cross-take value. A handle is not proof that a clock domain is known. Only declare a clock domain, timestamp origin, units, or mapping to Android elapsed-realtime after the metadata consumer and frame association have passed physical-device validation. Current MediaExtractor sample times describe per-file presentation time; sensor clock mapping and cross-camera alignment are unknown.

For any future validated timestamp mapping, report anchor pairs, an uncertainty bound and an explicit slope status. Use `slope: unknown` unless enough validated observations exist to estimate drift and its uncertainty; never infer precise ppb values from a short interval or observations with millisecond-scale errors. For a validated linear model, conservatively bound a mapped sample by `u_anchor + |elapsed_ns| * u_slope_ppb / 1_000_000_000 + u_association + u_quantization + u_residual`. All `u_*` terms are non-negative worst-case bounds in nanoseconds, except `u_slope_ppb`, which is a bound on fractional slope error expressed in ppb. The anchor bound must include both anchor observation uncertainties and their mapping contribution. Add worst-case bounds; do not use root-sum-square unless independence is demonstrated. If slope or residual cannot be bounded, set mapping uncertainty to unknown and common-time alignment unavailable; do not disable media use or local retention. Use integer or rational arithmetic and round bounds outward. Do not use floating-point frame-rate accumulation or arrival order as a clock mapping.

### Multicamera alignment

For two cameras on one handset, use camera metadata timestamps only after device capability and measured evidence show a shared timestamp source/domain and the app proves association to encoded frames. For cameras on separate devices, matching domains require a separately established common reference and calibration; Wi-Fi arrival times and web signalling do not establish one. Report mapping observations and drift only with bounded uncertainty and a mapping generation. Re-anchor only by incrementing that generation and marking the seam as a discontinuity. Do not silently slew or rewrite historical timestamps. With the current MediaRecorder path, both same-device and cross-device alignment remain unknown.

A proposed default acceptance target for a future physical-device test is pairwise **measured alignment error ≤ 20 ms and a defensible uncertainty bound ≤ 20 ms at both start and 30 minutes** for a claimed common-domain pair. These are proposals, not existing platform guarantees or current measurements. The reference precision and frame-association uncertainty must be sufficient to resolve that target; 30 fps cadence (33.33 ms) alone cannot establish it. Use a shared optical/electrical reference with independently verified precision. Keep raw measurements only in a restricted device-local test harness; publish reviewed aggregate results only. If either endpoint's error or uncertainty is unknown, or the target is not met, preserve both recordings, label them unsynchronized or provide only a defensible bound, and do not advertise frame-accurate multicamera alignment.

### Discontinuities and loss

Record a discontinuity when capture pauses, timestamps regress, a timestamp gap exceeds measured cadence tolerance, a camera reopens, a process resumes, permission changes, a mapping changes, encoder restart changes the timeline, a file is recovered after crash, or a clock domain changes. Store a reason code, sequence, generation change and affected-track indicator, not raw malformed values. Never bridge a discontinuity by inventing frames or timestamps. An ISO file may continue with a gap or segment boundary; the original MP4 retains its presentation intervals. Live grant/network failure affects only the authorized live leg. Lock/background ends both camera paths. Camera permission loss ends the whole camera session. RECORD_AUDIO loss ends an ISO take configured with audio because the current recorder cannot detach audio; do not downgrade it to silent video. A live ingest reconnect requires fresh local Start and fresh authorization; a keyframe is only a decode prerequisite after those gates. The engine continues output ticks with its existing stale/slate/silence behavior.

## Versioned proposed interop record

The following JSON is an illustrative, versioned metadata envelope, not an API request, accepted wire schema, endpoint or grant. Unknown required fields, unsupported versions, invalid ranges, regressions and unbounded arrays fail closed. The example values are synthetic and do not identify a device, person, organization or production environment.

```json
{
  "schema": "conspect.android.capture-time",
  "version": 1,
  "take_handle": "random-per-take-7f3a",
  "consent": {
    "iso": "explicit-local-start",
    "live": "explicit-local-start",
    "live_destination_label": "Studio instance (user-confirmed)",
    "microphone": "not-authorized"
  },
  "clock": {
    "clock_id": "random-per-take-clock-opaque",
    "domain": "DEVICE_UNSYNCHRONISED",
    "observation_unit": "microseconds",
    "observation_source": "MediaExtractor.sampleTime",
    "native_time_base": null,
    "native_ticks": null,
    "shared_reference": "none",
    "mapping_generation": 0,
    "slope": "unknown",
    "uncertainty_ns": null
  },
  "video": {
    "source_id": "camera-local-opaque-1",
    "width": 1280,
    "height": 720,
    "nominal_frame_rate": {"numerator": 30, "denominator": 1},
    "observed_frame_rate": null,
    "observed_frame_count": null,
    "nominal_interval_ns": {"numerator": 1000000000, "denominator": 30},
    "sample_time_us_first": null,
    "sample_time_us_last": null,
    "observed_intervals_us": null,
    "discontinuities": []
  },
  "audio": {"state": "not-captured"},
  "live": {
    "state": "active-by-separate-consent",
    "transport_contract": "externally-pinned-before-use",
    "keyframe_required_on_start_or_resume": true
  }
}
```

Null observed values mean that a file has not yet been finalized and measured; they are not a zero count or a nominal-value fallback. Once measured, frame count is an integer and observations use MediaExtractor's microseconds. Native time base and ticks stay null unless a verified container parser supplies them. The original MP4 remains authoritative for its presentation intervals and is preserved on explicit export. The following synthetic fixture table illustrates native tick interpretation only; it does not claim Android emits each sequence:

| Synthetic PTS sequence (time base 1/90000) | Interpretation and required handling |
|---|---|
| `[0, 3000, 6000]` | Regular 30 fps presentation intervals (each delta is 1/30 s). This does not prove sensor-time alignment. |
| `[0, 3000, 9000]` | A 6000-tick interval is twice nominal; record a gap. Do not infer its cause or synthesize a missing frame. |
| `[0, 3000, 3000, 6000]` | Duplicate timestamp; it does not necessarily mean duplicate picture content. Preserve as observed; do not infer a duplicate frame. |
| `[0, 6000, 3000, 9000]` | Possible presentation/decode reorder only if decode-order evidence proves it; otherwise treat as timestamp regression and invalidate the mapping. |
| `[0, 3000, 0]` | After camera reopen, treat as a new segment/reset even if the declared domain repeats. Never join across the reset. |

These synthetic values use a 1/90000-second time base, so 3000 native ticks represent 1/30 second. They do not represent MediaExtractor's microsecond units; do not conflate the two.

Unknown frame-to-CaptureResult association means `DEVICE_UNSYNCHRONISED` and `uncertainty_ns: null`. A clock-domain change, camera reopen, or unexplained regression invalidates the mapping; do not interpolate across it. Mapping invalidation disables alignment only, not media use or local retention. Record bounded aggregate counters and reason codes, not malformed raw data. Do not export the private measurement sidecar. On explicit user export of the original MP4, preserve its ordinary media timestamps; exclude the private sidecar.

Generate a random handle for each take and keep it only in a device-local private sidecar, if required. Keep retention bounded to the take lifetime and delete the sidecar with the take. Store bounded aggregate gap/regression counts and at most the first 32 redacted anomaly examples; never retain an unbounded raw PTS list. Never export, upload, or log raw timing, clock identifiers, capture metadata or device identity. Explicit MP4 export preserves ordinary media timestamps but excludes the private sidecar. Only export a derived alignment result after separate explicit user approval and only when its bound is physically validated. These handles are neither authorization nor proof. Consent labels are not proof claims accepted by the engine. The live transport contract remains unavailable until the Web/Android/engine contracts and fixtures are accepted and pinned.

## Independent consent, denial and safe stop

- Show separate Record ISO and Share controls, the selected camera, the live destination and microphone choice before any sensor permission prompt. Selecting both modes requires two distinct user actions/consents. Mic consent is separate for each destination; camera-only never opens the microphone.
- Pairing, inventory, remote selection, route planning, grant refresh, boot, a Cast event or a server request never opens a camera or microphone. Before local consent, expose no capture source inventory or media endpoint to the engine.
- A local denial is sticky for the denied sensor/destination according to Android #850. A remote attach cannot prompt again. Show `consent_required` only through the already-authorized control surface; do not reveal denied source inventory to an unapproved party.
- Local Stop is always available offline. Stop Live closes only the scoped live session, releases its encoder/network resources and invalidates its session state. Stop ISO drains/finalizes the file writer and preserves the prior take. Stop All performs both independently and reports each result. Never wait for network teardown before finalizing ISO.
- Grant revoke, expiry, auth loss, network loss, WHIP failure or ingest timeout closes only the affected live leg and releases its grant-bound resources. Preserve a separately consented ISO take. Any live reconnect requires fresh local Start and fresh authorized admission, not merely a keyframe; never auto-resume.
- Lock or background ends both camera paths. Camera permission loss ends the camera session, including live video and ISO. RECORD_AUDIO permission loss ends an ISO take configured with audio; the current MediaRecorder session cannot detach that track and continue video-only. Do not silently downgrade. Stop any live audio leg that requires the lost permission. Finalize each affected file when possible; otherwise mark an incomplete tail for recovery. Do not claim continuity across a stopped/reopened camera. Distinguish these whole-session/platform events from live-grant loss, which stops only live publishing.
- On engine attach, reject if grant/object binding is absent, stale, revoked or mismatched; if the user-requested camera lacks camera scope or active local consent; if the user-requested microphone lacks microphone scope or active consent for that destination; if the feature flag is off, endpoint/session proof is invalid, capacity is exhausted, or the accepted transport contract is unavailable. Do not require microphone scope for camera-only requests or camera scope for mic-only requests. Mic-only means an audio-only live source and does not open the camera; it does not claim to create an audio-only local ISO file. Return no unauthorized inventory or media bytes on denial. No generic WHIP path bypasses these checks.
- On malformed, unsupported, replayed, regressing or over-uncertain clock metadata, record only a bounded reason code and mark common-time alignment unavailable. Do not discard otherwise valid media or local retention. Never translate timing errors into a grant, readiness, route or output-clock decision.

## Engine integration boundary

This proposal does not alter Android's capture timing contract or the engine's existing authority boundaries. #689 remains output-only; it does not create the live camera source path. #852 owns grant-bound ingest and managed source projection after dependencies land. Source identity is opaque and stable for the authorized scope; per-object camera and microphone rights remain independent. The engine reports readiness only after a decoded frame or accepted ingest acknowledgement, never after signalling, proof, socket-open or candidate nomination alone.

Keep all capture/network work off the output-clock thread. Use bounded queues and drop or terminate a stalled live consumer; never block on Android, network, locks or a client. Keep the programme's exact one-frame-per-tick behavior. Re-stamp output PTS/DTS from the engine tick even when capture metadata is valid and clocks appear synchronized. A camera's timestamps can be retained as source metadata but never copied to programme output stamps. Do not create dynamic programme outputs, change the existing grant gates, or alter unrelated Cast behavior in this proposal.

## Interop and acceptance test plan

All tests below are proposed requirements for later implementation after dependency contracts are accepted. They do not assert that live capture exists today.

1. **Offline ISO:** On physical supported Android devices, record with airplane mode and no account/session. Decode the exported file; verify timestamp metadata, rational rate, private storage, explicit export, deletion and crash recovery. Confirm no upload or network request.
2. **Concurrent Both:** Capture one selected camera to ISO and a live test receiver. Drop the network, revoke/expire the grant, reject authorization, stall the receiver, and exhaust live capacity in separate runs. Each run must end the live leg safely while the local ISO remains playable and complete through the event, subject only to explicitly recorded camera/platform interruptions. Compare ISO-only and Both frame/drop statistics.
3. **Independent stop:** Stop Live while ISO continues; Stop ISO while live continues; Stop All; lock/background; camera permission revoke; RECORD_AUDIO revoke with and without ISO audio; camera resource contention; process kill and recovery. Verify live grant loss stops only live, while lock/background or camera permission loss stops both camera paths and required audio permission loss stops the audio-configured ISO take. Verify exact file finalization/incomplete-tail state, live teardown, no silent downgrade, no auto-resume and bounded stop time. Verify the output clock continues exactly one correctly stamped frame per tick through every live teardown.
4. **Consent matrix:** camera-only does not invoke AudioRecord or include audio; mic-only is audio-only live and does not activate camera; it does not imply a local audio-only ISO mode. Test silent live plus local AAC and live audio plus silent ISO; verify mic consent per destination and independent microphone revoke. A live grant revoke stops only live; camera permission loss and lock/background stop both camera paths; RECORD_AUDIO loss ends an ISO take configured with audio without silent downgrade. Distinguish affected track from whole-session loss; no inventory or capture before local explicit consent; sticky denial blocks later remote attempts without a new prompt.
5. **Time integrity:** Measure finalized-file MediaExtractor sample times in integer microseconds, count, duration, intervals and gaps against the synthetic native-tick fixture table, without treating microseconds as MP4 ticks. Separately prototype a Camera2 metadata consumer and prove association of each result with the corresponding encoded frame before considering sensor timestamps. Test camera reopen, timestamp regression, dropped frames, encoder restart, network reconnect, process recovery and distinct clock domains. Persist only relative sensor spans/counters, never raw unassociated `onCaptureStarted` timestamps. Never claim the current MediaRecorder path supplies CaptureResult or sensor-aligned PTS; do not interpolate missing intervals.
6. **Multicamera:** Use at least two physical cameras/devices and a common optical/electrical reference. Verify association first, then clock-domain declarations, measured error and its bound at start and 30 minutes, and re-anchor discontinuities. Reference precision and association uncertainty must resolve the proposed 20 ms target; a 30 fps interval alone does not. If association, common reference, slope, residual, or target tolerance is unknown, both clips remain usable but alignment is labelled unknown. Do not claim the proposed target from current MediaRecorder timestamps.
7. **Engine invariants:** Under delayed/disconnected clients, denied/revoked grants, missing frames, malformed timestamps and 24-hour soak, assert bounded memory/queues, no client await on clock path, unchanged cadence, integer output stamps, and slate/silence or last-good behavior per existing engine policy. Live grant revoke tears down only its scoped live leg and does not touch local ISO or an unrelated programme route. Separately verify camera permission loss and lock/background stop both camera paths, while RECORD_AUDIO loss ends an audio-required ISO take and its required live audio leg without silent downgrade.
8. **Privacy:** Store only minimal per-take timing sidecar data in device-local private storage, excluded from backup, with bounded aggregate gap/regression counts and at most 32 redacted anomaly examples; delete it with the take. Inspect app, engine, Web, proxy and telemetry logs for absence of media, credentials, raw candidates/IPs, camera labels, raw timing and device identity. Preserve ordinary MP4 timestamps on explicit export but exclude the private sidecar. Prohibit raw timing/identity export or upload; permit only a validated derived alignment result after separate explicit approval. Verify no automatic upload, no grant-derived upload authority, and truthful data-safety disclosures.

Required evidence includes device/build identifiers kept in the test record only, test harness and receiver revision, privacy-reviewed aggregate measurements, media probe output, stop/revoke timing, queue/memory bounds, output tick evidence, and independent review. Never include raw timing or device identifiers in an exported artifact or ordinary logs. Synthetic camera tests and fixture UI are useful unit evidence only; they do not pass physical capture, clock alignment or release gates.

## Rollout and production boundary

Keep local ISO and live publishing as separately controlled capabilities. Local ISO remains available without the Web or engine service when Android's local permissions and device state allow it. Any future live path remains default-off and unavailable until accepted Web grant/control/bootstrap contracts, #689 dependencies and Android source/consent fixtures are pinned; after that, enable only a bounded internal cohort with an immediate disable/new-admission rollback. Rollback closes live sessions but preserves finalized local clips and the user's ability to export/delete them.

No grant activation, endpoint publication, production deployment, or production readiness follows from this proposal. The published Linux release and verified mda001 engine/UI deployment are separate operational work and remain out of scope. Do not claim either from document review, fixtures, or a successful local gate.

## Decision requested

Android, Web and engine owners should review the time domain, uncertainty and discontinuity model, and record any accepted changes in their owning contracts. The 20 ms target is explicitly proposed for measurement, not a promise; current capture is unaligned. The proposal must not be used to start capture, activate grants or invent a Web endpoint.
