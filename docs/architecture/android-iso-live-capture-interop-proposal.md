# Android ISO and live capture interop proposal

**Status:** Proposal for cross-owner review; not an accepted wire contract or implementation authority
**Scope:** Engine-facing design for Android #860 local ISO capture concurrent with the #852 live source path.
**Related contracts:** [ADR-0115](../decisions/ADR-0115-conspect-android-app.md), Android #850, engine #689, engine #852, Web #580 and #689.

## Purpose and boundary

Android owns the camera session, the private ISO file, recovery, local consent and the camera's capture clock. The engine owns grant/object checks, live ingest admission, source projection and the fixed-cadence programme clock. Web owns pairing/grants and any accepted signalling or proof contracts. This note defines proposed media-time semantics only; it does not define or imply an HTTP route, signalling endpoint, grant format, proof format, or activation.

Record ISO and publish live are independent consumers of the same camera capture session when Android's Camera2/CameraX device and encoder budget allow it. Both modes may run together only after the user explicitly chooses Both and separately consents to local recording and the exact live destination. The ISO path writes locally; the live path sends encoded media to an already-authorized, explicitly started session. A live grant does not grant local recording, clip upload, or retention. Local record-only works offline and without a Web or engine connection.

A failure in one consumer must not silently convert, authorize, or stop the other. Live loss, grant expiry, denial or revoke stops only that live session; it must not delete, truncate or stop a separately consented ISO take. Local Stop ISO stops and finalizes only the file path. Stop Live stops only the live path. Stop All stops both. Android lock, background, camera permission loss, process death or camera resource loss ends capture according to Android lifecycle policy, finalizes/recoverably marks the local take, and closes the live session; none pauses or re-times engine output.

## Time model

### Three distinct times

1. **Capture media time** may be available from Camera2 capture metadata (`SENSOR_TIMESTAMP`) for frames delivered to a metadata consumer. It is not currently associated with the frames encoded by this app's MediaRecorder-backed ISO path. Retain raw integer nanoseconds only after the app implements a separate metadata consumer and proves exact association between its capture result and the corresponding ISO/live frame. Never infer that association from callback order, nominal cadence, or proximity alone.
2. **ISO presentation time** is the integer media timeline written by MediaRecorder, observed from the finalized file's track timestamps. The app currently configures 1280×720 and `Range(30,30)` and requests nominal 30 fps. The configured nominal frame interval is exactly 1/30 s (33,333,333⅓ ns); for N observed frames, the nominal first-to-last span is (N−1)/30 s. These are configuration-derived expectations, not a guarantee of observed cadence or a sensor timestamp mapping. Measure exact frame count N and each integer PTS delta from each finalized file; report observed count separately from requested rate and retain every irregular interval/gap. Do not relabel encoder PTS as camera sensor time.
3. **Engine output time** is the existing fixed-cadence integer tick. The engine samples the latest usable live source frame and restamps every programme output PTS/DTS from its own tick counter. Camera capture time must never become engine output PTS/DTS and input arrival must never pace the output clock.

The current Android device/media path is unaligned to any common capture clock: MediaRecorder does not expose CaptureResult per encoded frame. A separate metadata consumer plus proven frame association would be required before source-time alignment can be claimed. Until that exists, preserve measured file PTS as local presentation time, mark cross-camera alignment unknown, and do not claim sensor-clock ordering or drift. The ISO file and live stream are separate encoded representations of the same capture session, not byte-identical deliverables.

### Clock reference and uncertainty

Each proposed take record uses a random, take-local clock handle that has no device, account or cross-take value. A handle is not proof that a clock domain is known. Only declare a clock domain, timestamp origin, units, or mapping to Android elapsed-realtime after the metadata consumer and frame association have passed physical-device validation. Current MediaRecorder ISO PTS is a per-file presentation timeline; its sensor clock mapping and cross-camera alignment are unknown.

For any future validated timestamp mapping, report anchor pairs, an uncertainty bound and an explicit slope status. Use `slope: unknown` unless enough validated observations exist to estimate drift and its uncertainty; never infer precise ppb values from a short interval or observations with millisecond-scale errors. For a validated linear model, conservatively bound a mapped sample by `u_anchor + |elapsed_ns| * u_slope_ppb / 1_000_000_000 + u_association + u_quantization + u_residual`. All `u_*` terms are non-negative worst-case bounds in nanoseconds, except `u_slope_ppb`, which is a bound on fractional slope error expressed in ppb. The anchor bound must include both anchor observation uncertainties and their mapping contribution. Add worst-case bounds; do not use root-sum-square unless independence is demonstrated. If slope or residual cannot be bounded, set mapping uncertainty to unknown and common-time alignment unavailable. Use integer or rational arithmetic and round bounds outward. Do not use floating-point frame-rate accumulation or arrival order as a clock mapping.

### Multicamera alignment

For two cameras on one handset, use camera metadata timestamps only after device capability and measured evidence show a shared timestamp source/domain and the app proves association to encoded frames. For cameras on separate devices, matching domains require a separately established common reference and calibration; Wi-Fi arrival times and web signalling do not establish one. Report mapping observations and drift only with bounded uncertainty and a mapping generation. Re-anchor only by incrementing that generation and marking the seam as a discontinuity. Do not silently slew or rewrite historical timestamps. With the current MediaRecorder path, both same-device and cross-device alignment remain unknown.

A proposed default acceptance target for a future physical-device test is **≤ 20 ms pairwise alignment uncertainty at start and ≤ 20 ms measured pairwise error after 30 minutes** for a claimed common-domain pair. This is a proposal, not an existing platform guarantee or current device measurement. The test must use a shared visible timecode/flash or equivalent electrical/optical reference. Keep raw measurements only in a restricted device-local test harness; publish reviewed aggregate results only. If the target is not met, preserve both recordings, label them unsynchronized or provide the measured bound, and do not advertise frame-accurate multicamera alignment.

### Discontinuities and loss

Emit a discontinuity record whenever capture pauses, timestamps regress, a timestamp gap exceeds the measured cadence tolerance, a camera is reopened, a process resumes, permission changes, a mapping changes, encoder restart changes the timeline, a file is recovered after crash, or a clock source changes. Each record has a monotonically increasing sequence, reason enum, prior/new clock or mapping generation, and affected tracks. Never bridge a discontinuity by inventing frames or timestamps. An ISO file may continue with a visible gap or segment boundary; playback/export must retain the gap evidence. A live ingest may resume only through its authorized session policy and a decodable keyframe; the engine continues output ticks with its existing stale/slate/silence behavior.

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
    "domain": "unknown",
    "unit": "ns",
    "timestamp_source": "MediaRecorder finalized-file track PTS",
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
    "track_time_base": null,
    "first_track_pts": null,
    "last_track_pts": null,
    "observed_intervals_pts": null,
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

Null observed values mean that a file has not yet been finalized and measured; they are not a zero count or a nominal-value fallback. Once measured, frame count is an integer, timestamps use the file track's actual time base, and every PTS interval (including gaps) is retained. Do not export the measurement sidecar under the default privacy policy.

Generate a random handle for each take and keep it only in a device-local private sidecar, if required. Minimize sidecar fields and retention; delete the sidecar with the take. Never export, upload, or log raw timing, clock identifiers, capture metadata or device identity. Only export a derived alignment result after separate explicit user approval and only when its bound is physically validated. These handles are neither authorization nor proof. Consent labels are not proof claims accepted by the engine. The live transport contract remains unavailable until the Web/Android/engine contracts and fixtures are accepted and pinned.

## Independent consent, denial and safe stop

- Show separate Record ISO and Share controls, the selected camera, the live destination and microphone choice before any sensor permission prompt. Both requires two distinct user actions/consents. Mic permission is separate; camera-only never opens the microphone.
- Pairing, inventory, remote selection, route planning, grant refresh, boot, a Cast event or a server request never opens a camera or microphone. Before local consent, expose no capture source inventory or media endpoint to the engine.
- A local denial is sticky for the denied sensor/destination according to Android #850. A remote attach cannot prompt again. Show `consent_required` only through the already-authorized control surface; do not reveal denied source inventory to an unapproved party.
- Local Stop is always available offline. Stop Live closes only the scoped live session, releases its encoder/network resources and invalidates its session state. Stop ISO drains/finalizes the file writer and preserves the prior take. Stop All performs both independently and reports each result. Never wait for network teardown before finalizing ISO.
- Grant revoke, expiry, auth loss, network loss, WHIP failure or ingest timeout closes only that live session and releases its grant-bound resources. Preserve the local take, even if local and live consumers share the camera session. A live source becomes unavailable until fresh explicit local Start and fresh authorized admission; never auto-resume.
- Camera/mic permission revoke, lock, background, camera resource loss or process death stops active capture under platform policy. Finalize the file when possible; otherwise mark an incomplete tail for recovery. Do not claim continuity across a stopped/reopened camera.
- On engine attach, reject if grant/object binding is absent, stale, revoked, mismatched, microphone scope is missing, local consent is not active, feature flag is off, endpoint/session proof is invalid, capacity is exhausted, or the accepted transport contract is unavailable. Return no source inventory or media bytes on denial. No generic WHIP path bypasses these checks.
- On malformed, unsupported, replayed, regressing or over-uncertain clock metadata, retain source-local metadata for diagnostics but mark common-time alignment unavailable. Never translate such errors into a grant, readiness, route or output-clock decision.

## Engine integration boundary

This proposal does not alter Android's capture timing contract or the engine's existing authority boundaries. #689 remains output-only; it does not create the live camera source path. #852 owns grant-bound ingest and managed source projection after dependencies land. Source identity is opaque and stable for the authorized scope; per-object camera and microphone rights remain independent. The engine reports readiness only after a decoded frame or accepted ingest acknowledgement, never after signalling, proof, socket-open or candidate nomination alone.

Keep all capture/network work off the output-clock thread. Use bounded queues and drop or terminate a stalled live consumer; never block on Android, network, locks or a client. Keep the programme's exact one-frame-per-tick behavior. Re-stamp output PTS/DTS from the engine tick even when capture metadata is valid and clocks appear synchronized. A camera's timestamps can be retained as source metadata but never copied to programme output stamps. Do not create dynamic programme outputs, change the existing grant gates, or alter unrelated Cast behavior in this proposal.

## Interop and acceptance test plan

All tests below are proposed requirements for later implementation after dependency contracts are accepted. They do not assert that live capture exists today.

1. **Offline ISO:** On physical supported Android devices, record with airplane mode and no account/session. Decode the exported file; verify timestamp metadata, rational rate, private storage, explicit export, deletion and crash recovery. Confirm no upload or network request.
2. **Concurrent Both:** Capture one selected camera to ISO and a live test receiver. Drop the network, revoke/expire the grant, reject authorization, stall the receiver, and exhaust live capacity in separate runs. Each run must end the live leg safely while the local ISO remains playable and complete through the event, subject only to explicitly recorded camera/platform interruptions. Compare ISO-only and Both frame/drop statistics.
3. **Independent stop:** Stop Live while ISO continues; Stop ISO while live continues; Stop All; lock/background; permission revoke; camera resource contention; process kill and recovery. Verify exact file finalization/incomplete-tail state, live teardown, no auto-resume and bounded stop time. Verify the output clock continues exactly one correctly stamped frame per tick through every live teardown.
4. **Consent matrix:** camera-only does not invoke AudioRecord or include audio; mic-only does not activate camera video; combined scope sends only approved tracks; no inventory or capture before local explicit consent; sticky denial blocks later remote attempts without a new prompt.
5. **Time integrity:** Measure finalized-file track PTS, count, duration, intervals and gaps. Separately prototype a Camera2 metadata consumer and prove association of each result with the corresponding encoded frame before considering sensor timestamps. Test camera reopen, timestamp regression, dropped frames, encoder restart, network reconnect, process recovery and distinct clock domains. Never claim the current MediaRecorder path supplies CaptureResult or sensor-aligned PTS; do not interpolate missing intervals.
6. **Multicamera:** Use at least two physical cameras/devices and a common optical/electrical reference. Verify association first, then clock-domain declarations, start offset and 30-minute drift with propagated uncertainty and re-anchor discontinuities. If association, common reference, slope, residual, or target tolerance is unknown, both clips remain usable but alignment is labelled unknown. Do not claim the proposed 20 ms target from current MediaRecorder timestamps.
7. **Engine invariants:** Under delayed/disconnected clients, denied/revoked grants, missing frames, malformed timestamps and 24-hour soak, assert bounded memory/queues, no client await on clock path, unchanged cadence, integer output stamps, and slate/silence or last-good behavior per existing engine policy. Revoke tears down only the scoped live session and does not touch an unrelated capture or programme route.
8. **Privacy:** Store only minimal per-take timing sidecar data in device-local private storage, excluded from backup, and delete it with the take. Inspect app, engine, Web, proxy and telemetry logs for absence of media, credentials, raw candidates/IPs, camera labels, raw timing and device identity. Prohibit raw timing/identity export or upload; permit only a validated derived alignment result after separate explicit approval. Verify no automatic upload, no grant-derived upload authority, and truthful data-safety disclosures.

Required evidence includes device/build identifiers kept in the test record only, test harness and receiver revision, privacy-reviewed aggregate measurements, media probe output, stop/revoke timing, queue/memory bounds, output tick evidence, and independent review. Never include raw timing or device identifiers in an exported artifact or ordinary logs. Synthetic camera tests and fixture UI are useful unit evidence only; they do not pass physical capture, clock alignment or release gates.

## Rollout and production boundary

Keep local ISO and live publishing as separately controlled capabilities. Local ISO remains available without the Web or engine service when Android's local permissions and device state allow it. Any future live path remains default-off and unavailable until accepted Web grant/control/bootstrap contracts, #689 dependencies and Android source/consent fixtures are pinned; after that, enable only a bounded internal cohort with an immediate disable/new-admission rollback. Rollback closes live sessions but preserves finalized local clips and the user's ability to export/delete them.

No grant activation, endpoint publication, production deployment, or production readiness follows from this proposal. The published Linux release and verified mda001 engine/UI deployment are separate operational work and remain out of scope. Do not claim either from document review, fixtures, or a successful local gate.

## Decision requested

Android, Web and engine owners should review the time domain, uncertainty and discontinuity model, and record any accepted changes in their owning contracts. The 20 ms target is explicitly proposed for measurement, not a promise; current capture is unaligned. The proposal must not be used to start capture, activate grants or invent a Web endpoint.
