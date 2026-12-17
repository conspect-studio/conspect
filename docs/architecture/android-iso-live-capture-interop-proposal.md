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

1. **Capture media time** is a per-capture-session monotonic timestamp from Android's camera frame metadata (`SENSOR_TIMESTAMP`, in the camera's documented timestamp source/domain). Retain the raw integer nanoseconds and declared source. Never derive it from wall clock, file PTS, network arrival, or the engine tick.
2. **ISO presentation time** is a per-file integer media timeline with a rational frame rate and explicit time base. Preserve source timestamps and gaps as metadata or an explicit sidecar/index where the container cannot represent them. Container PTS may be rebased to zero for playback; that rebasing must not erase the original capture-time mapping.
3. **Engine output time** is the existing fixed-cadence integer tick. The engine samples the latest usable live source frame and restamps every programme output PTS/DTS from its own tick counter. Camera capture time must never become engine output PTS/DTS and input arrival must never pace the output clock.

A frame's capture time is therefore useful evidence for ordering, source-local drift measurement and alignment, not authority to advance the engine clock. The ISO file and the live stream are separate encoded representations of the same capture session, not byte-identical deliverables.

### Clock reference and uncertainty

Each capture session declares a clock descriptor: `clock_id` unique to the boot/session, `clock_domain` (for example Android camera sensor monotonic), units, timestamp origin, and whether the sensor timestamps are known to share the Android monotonic domain. Record a mapping to Android elapsed-realtime monotonic time only when the platform exposes a defensible mapping. Never label device wall time, UTC, NTP, PTP, or another camera's sensor clock as common without measurement.

For a timestamp mapping, report an anchor pair and uncertainty bound, not a false exact offset. Uncertainty includes timestamp quantization, sensor-to-host mapping error, sample age, and observed mapping residual. Use integer nanoseconds or rational arithmetic. Do not use floating-point frame-rate accumulation. If the Android API does not provide a trustworthy cross-camera mapping, report the sources as separate domains and alignment as unavailable; do not fabricate synchronization from arrival order.

### Multicamera alignment

For two cameras on one handset, use camera metadata timestamps only if device capability and measured evidence show a shared timestamp source/domain. For cameras on separate devices, matching domains require a separately established common reference and calibration; Wi-Fi arrival times and web signalling do not establish one. Provide per-camera mapping observations `(capture_ns, reference_ns)` with a bounded uncertainty and mapping generation. Estimate drift from repeated observations over time; report the slope and residual bound. Re-anchor only by incrementing the mapping generation and marking the seam as a discontinuity. Do not silently slew or rewrite historical timestamps.

A proposed default acceptance target for the future physical-device test is **≤ 20 ms pairwise alignment uncertainty at start and ≤ 20 ms measured pairwise error after 30 minutes** for a claimed common-domain pair. This is a proposal, not an existing platform guarantee. The test must use a shared visible timecode/flash or equivalent electrical/optical reference, record raw timestamps, and publish the measured percentile and worst case. If the target is not met, preserve both recordings, label them unsynchronized or provide the measured bound, and do not advertise frame-accurate multicamera alignment.

### Discontinuities and loss

Emit a discontinuity record whenever capture pauses, timestamps regress, a timestamp gap exceeds the measured cadence tolerance, a camera is reopened, a process resumes, permission changes, a mapping changes, encoder restart changes the timeline, a file is recovered after crash, or a clock source changes. Each record has a monotonically increasing sequence, reason enum, prior/new clock or mapping generation, and affected tracks. Never bridge a discontinuity by inventing frames or timestamps. An ISO file may continue with a visible gap or segment boundary; playback/export must retain the gap evidence. A live ingest may resume only through its authorized session policy and a decodable keyframe; the engine continues output ticks with its existing stale/slate/silence behavior.

## Versioned proposed interop record

The following JSON is an illustrative, versioned metadata envelope, not an API request, accepted wire schema, endpoint or grant. Unknown required fields, unsupported versions, invalid ranges, regressions and unbounded arrays fail closed. The example values are synthetic and do not identify a device, person, organization or production environment.

```json
{
  "schema": "conspect.android.capture-time",
  "version": 1,
  "capture_session_id": "local-random-session-7f3a",
  "consent": {
    "iso": "explicit-local-start",
    "live": "explicit-local-start",
    "live_destination_label": "Studio instance (user-confirmed)",
    "microphone": "not-authorized"
  },
  "clock": {
    "clock_id": "boot-opaque-31/camera-session-2",
    "domain": "android-camera-sensor-monotonic",
    "unit": "ns",
    "timestamp_source": "Camera2 SENSOR_TIMESTAMP",
    "shared_reference": "android-elapsed-realtime",
    "mapping_generation": 1,
    "anchors": [
      {"capture_ns": "840000000000", "reference_ns": "913450000000", "uncertainty_ns": "1500000"},
      {"capture_ns": "850000000000", "reference_ns": "923450012000", "uncertainty_ns": "1700000"}
    ],
    "drift_ppb": 1200,
    "residual_bound_ns": "1800000"
  },
  "video": {
    "source_id": "camera-local-opaque-1",
    "width": 1920,
    "height": 1080,
    "frame_rate": {"numerator": 30000, "denominator": 1001},
    "time_base": {"numerator": 1, "denominator": 90000},
    "first_capture_ns": "840000000000",
    "last_capture_ns": "850000000000",
    "frame_count": 300,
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

Opaque IDs are local correlation handles, not authorization. Consent labels are audit-safe states, not proof claims accepted by the engine. The live transport contract remains unavailable until the Web/Android/engine contracts and fixtures are accepted and pinned. Do not log media, raw device identity, camera names, tokens, candidates or precise location.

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
5. **Time integrity:** Log raw camera sensor timestamps, track PTS, reference anchors, uncertainty, mapping generation and discontinuities on-device. Test camera reopen, timestamp regression, dropped frames, encoder restart, network reconnect, clock drift, process recovery and different camera clock domains. Ensure no missing-time interval is silently interpolated.
6. **Multicamera:** Use at least two physical cameras/devices and a common optical/electrical reference. Verify clock-domain declarations, start offset and 30-minute drift, uncertainty bounds and re-anchor discontinuities. If common reference or target tolerance is not proven, both clips remain usable and each is labelled unsynchronized with its own timebase.
7. **Engine invariants:** Under delayed/disconnected clients, denied/revoked grants, missing frames, malformed timestamps and 24-hour soak, assert bounded memory/queues, no client await on clock path, unchanged cadence, integer output stamps, and slate/silence or last-good behavior per existing engine policy. Revoke tears down only the scoped live session and does not touch an unrelated capture or programme route.
8. **Privacy:** Inspect app, engine, Web, proxy and telemetry logs for absence of media, credentials, raw candidates/IPs, camera labels and precise timestamps beyond the documented short-lived diagnostic scope. Verify private storage exclusion from backup, no automatic upload, no grant-derived upload authority, and truthful data-safety disclosures.

Required evidence includes device/build identifiers, test harness and receiver revision, raw timestamp sample hashes, media probe output, stop/revoke timing, queue/memory bounds, output tick evidence, and independent review. Synthetic camera tests and fixture UI are useful unit evidence only; they do not pass physical capture, clock alignment or release gates.

## Rollout and production boundary

Keep local ISO and live publishing as separately controlled capabilities. Local ISO remains available without the Web or engine service when Android's local permissions and device state allow it. Any future live path remains default-off and unavailable until accepted Web grant/control/bootstrap contracts, #689 dependencies and Android source/consent fixtures are pinned; after that, enable only a bounded internal cohort with an immediate disable/new-admission rollback. Rollback closes live sessions but preserves finalized local clips and the user's ability to export/delete them.

No grant activation, endpoint publication, production deployment, or production readiness follows from this proposal. The published Linux release and verified mda001 engine/UI deployment are separate operational work and remain out of scope. Do not claim either from document review, fixtures, or a successful local gate.

## Decision requested

Android, Web and engine owners should review the time domain, uncertainty and discontinuity model, and record any accepted changes in their owning contracts. The 20 ms target is explicitly proposed for measurement, not a promise. The proposal must not be used to start capture, activate grants or invent a Web endpoint.
