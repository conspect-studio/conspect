# Web capture startup (candidate, not deployed)

This candidate starts a real background capture service only when explicitly configured. It does not load the result into a player automatically. Premium capture and URL downloads are unavailable until their separate capability gates pass.

## Record and inspect a Windy loop

In **Media players**, select a VT. The source monitor uses the input whose `kind` is `media_player` and whose `player` matches the VT. Only the selected deck requests a preview. Close the monitor to release it. A still is a fallback, not proof of playback speed. The deck reads the committed clip and observed position from `GET /api/v1/media/players/{id}/status`. Playing is not a program tally. Pause before frame jog or seek; Cue returns to the in-point. Time is relative to the clip, not source SMPTE timecode.

Select **Windy studio**. Set the centre, zoom and overlay on the geographic framing map. This map is not a weather feed. For radar, 100, 200 and 600 ms select the time per image. New console drafts request 200 ms. Config-declared fills still default to 600 ms if omitted. The estimate assumes all requested steps survive deduplication. At 10 FPS, 12 equal steps of 200 ms plus a 1 s hold give 3.4 s before output cadence rounding. Capture FPS is not the broadcast clock. Use **Now** for realtime wind particles or choose a forecast horizon for a model loop.

**Browse layers** searches the provider catalog. The model list is filtered by the selected layer and geographic centre. Coverage at the centre does not guarantee data everywhere in the frame. Changing location can invalidate a regional model: select a valid model before capture. The hurricane tracker, City heatmaps, outdoor map, weather warnings and avalanche tools open externally rather than pretending to be forecast products. Location search is offline, using the public-domain [Natural Earth populated places](https://www.naturalearthdata.com/downloads/10m-cultural-vectors/10m-populated-places/) data. The layer/product index was checked against Windy 51.5.0; it is not an availability guarantee. The producer verifies the selected product at capture time and does not switch to a different forecast model if unavailable.

**Weather time** is independent of playback. History and prediction are relative to the latest radar or satellite observation. Use History 1 h on radar or History Off on public satellite, with prediction Off, for recent observations only. Public satellite is conservatively limited to the current observation and prediction because earlier imagery can be hatched even inside the published public boundary. With Premium, choose 2 h, 6 h, 12 h or 24 h. Public capture excludes the provider's Premium-only interval; the reported span can therefore be shorter. Existing radar step requests with no explicit period now default to the previous hour, not the end of the nowcast. A saved configuration is not rewritten. Observed layers use Windy’s `radsatTimestamp` and its layer calendar, not the forecast clock. Prediction frames are extrapolations, not observations. A captured 24 h history is a bounded sample, not 24 h of continuous video.

For a model layer the first frame is the nearest available model time; the horizon extends from that frame. One hour needs an hourly product. If the window lacks two distinct model frames the capture fails: choose a longer period. Forecast range is limited by the model, its current run and the configured 168 h ceiling. Accumulations use one total over the requested interval (up to 120 h) held for the recording duration. Check **Weather range** against the capture time before delivery. Keep the capture machine's UTC clock synchronized.

The API fields `history_minutes` and `forecast_minutes` are a pair, independent of `frame_ms`, `max_steps` and `end_hold_ms`. Use `model` on forecast products, not radar or satellite. For example, `overlay = "temp"`, `model = "gfs"`, `history_minutes = 0`, `forecast_minutes = 720` in `view.params` with `capture = "steps"` on the view. Config-declared fills default to public; set `premium = true` in `view.params` to request the provisioned account explicitly. A missing or expired Premium account never downgrades an authenticated job.

**Save session** stores a named view in this browser for the selected VT. Open it again under **Saved sessions**. To rename, edit the name and save; **Duplicate** prepares an independent copy. Up to 32 per player. Session names are not schedule IDs. Saving does not send commands or accept terms. **Update schedule…** opens the existing interval for editing.

**Save local draft** stores the map, size, access preference and timing for this player in this browser. It never stores credentials, terms acceptance or a load instruction. To change an automatic session without replacing the current clip immediately, choose **Replace with new schedule**, check the interval and refresh action, accept the terms, and confirm **Save schedule…**. The next scheduled run uses those settings. Configuration-owned schedules cannot be edited here.

Accept the terms and select **Capture new preview**. Review the sampled frames before replacing a clip. The manual job alone never loads or schedules the result. `GET /api/v1/media/captures/{id}/preview` returns up to 24 small JPEGs for the authorized owner. This transient proxy is not the broadcast master: a restart, later capture or bounded history eviction can remove it. Capture again if unavailable. Scheduled jobs do not create proxies.

Select **Load & cue…** or **Load & play…**. Verify the destination and the existing schedule before confirmation. Keep, replace or stop the schedule explicitly. An unchanged schedule can replace the one-off clip at its next refresh. Verify native adoption separately from request acceptance.

Select **Recording details** on the player for the latest successful capture under your key. **Refresh details** reads metadata only. The UTC capture interval covers the producer job; the radar interval covers the oldest and newest retained weather images. The map centre, zoom and dimensions describe the requested view, not a measured geographic boundary. The output count includes repeated frames and the hold. Compare the recording ID with the scheduled load status: a capture can succeed even when the load fails or another clip replaces it. Old recordings have no retroactive metadata. Config-declared fills run as a separate service owner, not the interactive key. `GET /api/v1/media/fills/{id}/recording` requires read permission for the fill and returns 404 if this key has no latest recording with metadata.

### Windy map readiness and stale recordings

A playing VT can be showing old weather. Check **Last success** and the actual UTC weather range before treating it as current. A failed scheduled capture does not replace the previous clip. `windy_map_unavailable` means the selected map, layer or model did not become ready. Windy 52 uses an attached MapLibre canvas instead of Leaflet image tiles. Readiness requires a non-moving, loaded map and loaded style and tiles; a startup weather card canvas is not sufficient. `windy_frame_timeout` or `windy_tiles_pending` means the frame or tile requests never settled inside the budget. `windy_range_unavailable` indicates unavailable calendar coverage. Historical failures from older builds cannot be reconstructed from `capture_failed`. A successful restart is not proof of recovery: verify fresh recording timestamps and two successive scheduled adoptions.

## Provisioning

The service account must own a private capture directory beneath a service-controlled parent. Do not choose a user-writable or symlinked parent. Browser profiles, temporary media and credentials must never enter support bundles.

Deployment configuration (absolute executable paths; examples must be replaced with installed paths):

```ini
CONSPECT_WEB_CAPTURE=1
CONSPECT_WEB_CAPTURE_ROOT=/home/operations/mv/capture
CONSPECT_WEB_NODE=/usr/bin/node
CONSPECT_WEB_BROWSER=/opt/chromium/chrome-headless-shell
CONSPECT_WEB_FFMPEG=/opt/multiview-ffmpeg/bin/ffmpeg
```

### Manual Windy captures at the storage limit

A capture reserves three physical files, even though a successful result retains only two. Manual Windy previews can use the same pressure-only retirement path as refreshes. Only older, affirmatively settled scheduled artifacts of the same owner and fill qualify. Active references, leases, the latest good clip, manual recordings, other owners and other fills remain protected. No general cleanup runs. If those protections leave insufficient space, the job reports `storage_full`; no player load is sent. Do not delete individual files from the store.

### Temporary artifact quota headroom

`CONSPECT_WEB_CAPTURE_STORE_BYTES` is an optional deployment-only byte quota. The default is 2 GiB (`2147483648`); startup accepts decimal bytes from 2 to 4 GiB inclusive. The 256-file cap and per-capture reservation are unchanged. An invalid value fails startup when capture is enabled.

For a store close to the 2 GiB cap, first measure accounted bytes and files and check free space on the capture filesystem. Leave space for the full quota increase, temporary captures and other services. If there is adequate free space and room for three additional files, `CONSPECT_WEB_CAPTURE_STORE_BYTES=3221225472` gives 3 GiB with the same capture root, journal and account vault. This does not remove or migrate artifacts and does not prevent future exhaustion. Monitor both caps and verify consecutive scheduled capture-and-load successes after the controlled restart. Reinstall runtime-only schedules after a restart if needed.

Before rollback or removal of the override, confirm that the store fits the old quota. An older binary ignores the override and a store over its built-in cap refuses startup. Do not delete live or unknown artifacts to force rollback.

### Values deployed on mda001

These are the values the live host runs with (issue #474). Each path is a real executable, not a wrapper or symlink; startup refuses symlinks.

```ini
CONSPECT_WEB_BROWSER=/usr/lib/chromium/chromium-headless-shell
CONSPECT_WEB_FFMPEG=/usr/bin/ffmpeg
CONSPECT_WEB_BROWSER_GL=egl
```

- Browser: the Debian `chromium-headless-shell` package binary under `/usr/lib/chromium/`. `/usr/bin/chromium*` are `sh` wrapper scripts and are not usable as the producer browser.
- FFmpeg: the distribution `/usr/bin/ffmpeg` 7.1.5. The pinned `/opt/multiview-ffmpeg` build lacks the PNG decoder and the `image2pipe` demuxer the producer needs, so it cannot encode a capture.
- GL: `egl` (ANGLE `gl-egl`) on the NVIDIA GPU. The host has no `/dev/dri` render node, so the browser default cannot reach the GPU; without `egl` Windy radar renders empty.

Optional `CONSPECT_WEB_BROWSER_GL` selects the browser GL backend (deployment-only, never from HTTP; any other value aborts startup):

| Value | Flags | Use |
|---|---|---|
| unset / `default` | none | browser's own selection |
| `swiftshader` | `--use-angle=swiftshader --enable-unsafe-swiftshader` | GPU-less host; Windy radar is WebGL and renders empty without a GL backend |
| `egl` | `--use-gl=angle --use-angle=gl-egl` | host with a real GPU/EGL stack |

No mode adds `--disable-gpu`. A radar step capture without a working WebGL context fails with `radar layer did not render (GL unavailable?)` instead of committing a blank loop.

The FFmpeg build needs PNG decoding, image2pipe input, FFV1 encoding and MOV muxing. No GPL encoder is required. The browser sandbox must function; this integration does not insert `--no-sandbox`.

Configuring these values does not prove deployment. Build and test the actual binary, coordinate its restart with the host owner, then verify the service on the actual public management URL. Keep a rollback binary and the previous desired configuration.

## HTTP contract

`GET /api/v1/media/captures/capabilities` reports actual configured availability and unavailable reasons. Do not treat unavailable Premium or URL fetch as a successful feature.

`POST /api/v1/media/captures` accepts a bounded Windy view, fill identity, optional target-player identity and explicit acceptance of the current terms version. It never accepts HTML, JavaScript, browser executable paths, passwords or arbitrary URLs. Mutations require an authenticated write-capable actor and object authorization. Idempotency and durable acceptance are release gates in this candidate.

Capture mode (`view` fields, all optional): `capture` = `steps` (default for `overlay = "radar"`; radar only) iterates the radar timeline and writes one frame per distinct step, or `realtime` (default for wind) records `frames` wall-clock screenshots. Steps-mode knobs: `timing` = `equal` (default; every step `frame_ms`) or `proportional` (duration follows the real gap between radar timestamps, mean `frame_ms`, clamped to `[frame_ms/4, frame_ms*4]`); `frame_ms` 100–5000 (default 600); `end_hold_ms` 0–10000 (default 1000, held on the newest step); `max_steps` 2–48 (default 12 most recent steps). The clip stays constant-rate FFV1 MOV at `fps`: each step PNG is repeated `round(duration*fps/1000)` times (at least once, cumulative integer rounding), the total is capped at 600 frames, and in steps mode `frames` is ignored. Byte-identical consecutive steps are dropped; fewer than two distinct steps fails with `radar loop has fewer than 2 distinct frames`. Each step waits at most 15 s for the map to settle. The producer's `capture_complete` record reports `steps_found`, `steps_kept`, `steps_dropped_duplicate`, `frames`, `timing` and `hold_frames`.

Every capture and cancel POST requires an `Idempotency-Key`. The actor, request digest and acceptance receipt persist before acknowledgement. The same key and body replay the original job; a different body produces a conflict.

After an abrupt restart, a pending receipt can return HTTP 409 with problem type `/problems/capture-outcome-uncertain`. The original request may or may not have run. The same key never automatically reruns it. Do not bypass the uncertain receipt with a new key. An administrator must first stop the affected producer, verify its generation and any artifact, and record an explicit recovery decision. Durable request-to-job correlation now recovers an exact retained job ID without another producer. A historic receipt without a correlation, or a correlation outside the bounded service history, stays uncertain and requires manual recovery. This is an at-most-once admission guarantee, not a claim of exactly-once execution. Payloads, authored documents and credentials are not journaled.

Artifact transfer has a five-second send idle timeout and a thirty-second absolute deadline. The response carries the committed content length. A timeout is an incomplete transfer, never a valid shorter clip.

A `202` response means a job was accepted. Follow the returned `status_url`. Only `state = succeeded` plus an immutable `artifact_id` means media was committed. `failed`, `cancelled` and `uncertain` are not success. A job failure must retain the previous good artifact.

`GET /api/v1/media/captures/{id}/artifact` checks the owning actor and fill before pinning and streaming the immutable file. The stream uses bounded chunks and must release its lease if the client disconnects. It never resolves an API-supplied local file path.

### Canvas cadence conform

A media player accepts only a clip whose frame rate equals the canvas rate exactly (a `30000/1001` canvas refuses a `25/1` clip with `wrong_cadence`). The control plane therefore conforms every capture to the running canvas cadence: the request's `fps` still paces the screenshots (`-framerate fps` on the PNG input), and the encoder adds `fps=num/den` to the filter chain and `-r num/den` on the output, so the MOV is constant frame rate with `r_frame_rate = avg_frame_rate = num/den` (exact rational, never a float). The frame count becomes `floor(written * num / (fps * den) + 1/2)` — the clip duration rounded to the nearest canvas frame, exactly as ffmpeg's `fps` filter (default `round=near`) emits it. The producer validates the decoded count against that number and reports it as `output_frames` in `capture_complete`; any mismatch fails the job. A `target_player` capture on a run whose canvas cadence is unknown is refused with `409` rather than producing an unloadable artifact.

### Load failure reasons

`GET /api/v1/media/players/{id}/load-operations/{operation}` reports, for `state = failed`, a typed `reason` and a short `detail`:

| `reason` | Meaning |
|---|---|
| `wrong_cadence` | clip frame rate ≠ canvas frame rate (detail names both, e.g. `clip frame rate 25/1 does not match the canvas frame rate 30000/1001`) |
| `vfr`, `no_cadence` | variable or missing frame rate |
| `alpha` | clip carries an alpha plane |
| `not_found`, `invalid_data`, `no_video_stream`, `decoder_open`, `no_frames` | the artifact could not be opened, parsed or decoded |
| `timeout` | open/prime deadline expired |
| `unknown_length`, `invalid_window` | playout window could not be resolved or exceeds a bound |
| `audio_unavailable` | the clip has audio but the player's audio rail is closed |
| `journal_failed`, `reference_missing` | the durable player binding refused the load |
| `other` | anything else |

`detail` is redacted: libav-derived failures carry a fixed message, never a filesystem path. The engine logs one `WARN media player load failed` line per failed operation (player, operation, reason) when the operation is first read as terminal; the output clock never logs it. The Windy fill dialog shows the reason next to the failed load.

### Putting a VT player on the desk

A declared `[[media_players]]` channel is only addressable by transport verbs. To route it to cells, switcher buses or routing crosspoints, declare a source that binds it:

```toml
[[sources]]
id = "vt-a"
kind = "media_player"
player = "vt-1"
```

The source opens nothing: its id resolves to the player channel's frame store (the player boot owns the decode thread), and its audio stays on the program bus once, under the player id; switcher audio-follow resolves `vt-a` to that channel. The source id must differ from every other player's id; reusing the bound player's own id (`id = "vt-1"`, `player = "vt-1"`) is allowed and names the channel itself. If the player could not boot (for example its journal is owned by another engine) the source reads no-signal and the engine still starts. Adding, editing or removing such a source on a running engine applies live (it is a binding change, not a producer start): the alias's video store and its program-audio channel move together at the same frame boundary, including a repoint to another player and a removal. An `[[audio.routes]]` entry may name the alias (`input_id = "vt-a"`); it gains the player's single channel (a player is never mixed twice), as do discrete tracks and routed `audio = source:vt-a` feeds. Changing the source to another kind gives it its own store; the player's channel is never shared with a producer, and no producer may take a player's id. Creating or editing a `media_player` source requires object authorization for the referenced player (and, on a repoint, the player it leaves).

A target-player name in a request does not mean playback has occurred. Library promotion and the player load acknowledgement must be verified separately. A completed load can still be cued; `resume` preserves an already playing or looping transport, but does not start a cued player. Start playback on a cued player. Verify motion on the actual routed output across a loop boundary, not only in the saved clip or the input still.

## Windy Premium account (issue #470)

Where an operator configures the Windy login: **Settings → Integrations → Windy** (email + password, then **Test login**). This is admin-only: it needs the `Admin` role and an unscoped key. Operators, viewers and object-scoped admins get `403`.

Provisioning is opt-in. Set `CONSPECT_WINDY_MASTER_KEY_FILE` to an absolute path of an owner-private (`0600`, no symlink) file holding exactly 32 random bytes, for example materialised from 1Password at boot. The encrypted store lives in `<CONSPECT_WEB_CAPTURE_ROOT>/windy-account/`, a `0700` directory created or adopted with the same checks as the other capture directories. Without the key file, `premium_available` stays `false` and the routes answer `409`.

| Route (admin) | Effect |
| --- | --- |
| `GET /api/v1/integrations/windy` | `{set, last_verified_at, result, premium_available, verifying}`. Never returns the email or password. |
| `PUT /api/v1/integrations/windy` `{email,password}` | Stores the credential encrypted and resets Premium. Write-only. |
| `DELETE /api/v1/integrations/windy` | Removes the credential and disables Premium. |
| `POST /api/v1/integrations/windy/verify` | Runs one bounded login check (about 10 s, hard cap 90 s; one at a time) and returns `result` = `premium`, `rejected` (wrong email or password), `not_premium` or `unavailable`. |

Decisions:

- **Storage.** The secret uses the same model as the managed Cloudflare credential: a `multiview-credentials` vault (`ChaCha20Poly1305`, AAD bound to the fixed owner `system:windy-account` and the reference) under an external master key. `windy-account.json` holds only the opaque `vault:` reference and the last verdict. The credential never goes into `conspect.toml`, `desired.json`, logs, support bundles, audit detail or API responses. Audit entries record only `set`/`verify` results. All account responses are `Cache-Control: no-store`.
- **Premium gate.** `capabilities.premium_available` is `true` only when the currently stored credential passed its latest check. Replacing the credential resets it. A verdict computed for a credential that was replaced mid-check is discarded. A capture with `view.public = false` fails closed with `409` unless Premium is available. It never falls back to the public page. A login check is revoke-first: the gate is cleared in memory and `unverified` is made durable before the browser runs, and a Premium result is published only after it is persisted. A failed check, an unresolvable credential or a failed write therefore never leaves Premium on, now or after a restart.
- **No cross-mode coalescing.** The capture service coalesces a new request onto a fill's active job only when the request is identical: a SHA-256 of the capture request with the credential removed, which keeps `require_premium`. Any other request for a busy fill (for example Premium while a public job runs) gets `409`.
- **Secret-free rejections.** The credential `PUT` parses its body by hand. Any malformed body gets one constant `422` (`no-store`), never serde diagnostics that could quote the input.
- **Resolver.** The credential is decrypted only for a Premium capture or a check. It goes to the browser host inside the existing stdin request JSON. It is never passed in argv or the environment; the environment is cleared.
- **Login per job (no persistent profile).** Each job uses its throwaway `0700` profile and logs in again, which adds about 5 s per job. A persistent logged-in profile would keep a long-lived Windy session cookie at rest outside the encrypted vault, and its lifetime would be shared across concurrent jobs. That was not judged simple or safe enough.
- **Expiry and re-login.** The host decides from each page sample (`premiumStep` in `template_windy.cjs`). If the login icon reappears (session expired or dropped), it submits the form again, up to two logins per job. A Windy "Login failed" message becomes `Windy login rejected`. Logged in without a Premium subscription becomes `Windy account has no Premium`. A Premium session lost during frame capture fails the job (`Windy Premium session lost`). Premium is detected from `localStorage.settings_subscription` containing `premium` and the login icon being gone.
- **UI.** The capture dialog's **Use Premium** is on by default when `premium_available`. Otherwise it sends `public: true`.

## Scheduled fill refresh (issue #472)

A control-plane tokio task (`multiview_control::fill_refresh`, spawned beside the HTTP server and aborted with it) re-captures every `refresh = { mode = "interval", minutes = N }` fill and reloads its player. It never runs on, and is never awaited by, the engine data plane. Each tick runs on the blocking pool, and the next tick waits for it, so ticks never overlap and nothing queues up.

* **Sources.** `[[media_fill]]` entries with `kind = "web_capture"`, `template = "windy"`, an interval refresh, `view.params.{lat,lon,zoom,overlay}` and current terms are scheduled at startup. The config view has no fps, so these captures use 10 fps / 60 frames and the default 12 steps. The output-cadence conform is a separate lane. The Web dialog can also register a runtime schedule with `PUT /api/v1/media/fills/{id}/refresh` `{minutes, then, capture, start_now}`, which stores the exact `CaptureBody` the dialog submitted. Runtime schedules are in-memory and are lost on restart; config schedules are the durable form. You cannot change or delete a config fill through the API (409).
* **Principal (no escalation).** A config fill runs as the synthetic principal `media-fill:<id>`: role operator, object scope exactly `[fill, player]`, empty output and discovery scope. An API schedule runs as the API key that registered it. That key is re-resolved from the live key store before every submit, poll and load, so revoking or re-scoping the key stops the schedule at its next step, and the run never loads. Capture jobs are owner-scoped, so a job started by one principal is visible only to that principal.
* **Timing.** Due times sit on a stable per-fill slot grid, `slot_start = k·interval + (sha256(fill) mod interval)`, which spreads fills across the interval. The tick runs every 30 s while idle and every 5 s while a run is in flight. A config fill is first due in the slot that contains startup. A dialog schedule is first due in the next slot, because the dialog's own capture supplies the first clip.
* **Single flight, bounded.** Each fill has at most one run in flight (`capturing` → `loading`). At most 1 scheduled run is in flight overall (`MAX_IN_FLIGHT`), and at most 32 fills are scheduled (`MAX_FILLS`, the same as the service's `max_fills`). Due fills start earliest-due first. The scheduler never floods the capture queue, whose capacity is 4.
* **Run.** The scheduler uses the same authorization and terms checks as the HTTP route, with its own internal admission and receipt namespace. The capture `Idempotency-Key` is `fill-refresh:<h(fill)>:<slot>:<h(body)>[:r<n>]`, so a restart inside a slot replays the same job through the durable ledger instead of starting a second browser. The attempt `n` goes up only after a definite terminal failure (capture `failed`/`cancelled`, a definite submit refusal, a failed or superseded load), so a back-off retry in the same slot admits a new job instead of replaying the failed one. An uncertain or still-running outcome (`uncertain` job, pending receipt, capture deadline, lost authorization) retries the same key, so it never starts a second browser. The attempt counter is in memory: after a restart the slot starts again at attempt 0, which replays any job that attempt already started. The capture deadline is 300 s. When the capture succeeds, the scheduler pins the artifact (`pin_for_player`) and calls `PlayerLoadProvider::load` with `then = resume` for config fills or the dialog's choice for API schedules, using the load key `fill-refresh-load:<h(fill)>:<job>`. The load deadline is 60 s. A run counts as successful only when the native load reports `completed`.
* **Replacement during a run.** Replacing a schedule while its run is in flight is staged. The run finishes with the player, landing intent and owner it was admitted with, and the replacement takes effect when that run ends (status `update_pending`). An old capture never lands on a new player.
* **`during_refresh = play_last`.** The scheduler does not touch the player until a capture has succeeded, and the native load keeps the old clip on air until its ACK. `during_refresh = "na"` is not implemented and behaves like `play_last`.
* **Failure.** A failed run (submit refused, capture failed/cancelled/uncertain, deadline, load failed/superseded, authorization lost) leaves the old clip playing and records `last_error`, truncated to 256 characters. The fill is retried after `min(interval, 30 s · 2^(failures−1))`. A success clears the error and the failure count.
* **Status.** `GET /api/v1/media/fills/refresh` (list) and `GET /api/v1/media/fills/{id}/refresh` return `{fill_id, player, source, minutes, during_refresh, then, phase, in_flight, next_due, last_success_at, last_artifact_id, last_capture_job_id, last_error, consecutive_failures}`. Reads need the read role plus object authorization on both the fill and its player. A row you cannot see is filtered from the list and returns 404 on `GET`. `DELETE /api/v1/media/fills/{id}/refresh` stops an API schedule, and the current clip keeps playing. `PUT` and `DELETE` check, inside the scheduler lock, that the caller can see the existing schedule's fill and every player it targets, including a staged replacement's player, before reading its source or replacing it. A schedule the caller cannot fully see gets the same 404 as an absent one, so a config schedule's existence never leaks through a 409. API schedules are durable. `PUT` writes the schedule to `<state dir>/fill-refresh.json` (atomic, mode 0600) before it takes effect, and `DELETE` removes it there before stopping it; a failed write returns an error and leaves the running schedule unchanged. If the file was renamed into place but the directory sync failed, the change is applied so memory and disk agree, but the request answers 503 `commit-indeterminate` and `persistent` reads false until a later write syncs; the scheduler retries the sync every tick. A server with no state directory (no boot config file) refuses API schedules with 409 instead of keeping them in memory only. At boot every stored schedule is checked like a `PUT` (current Windy terms, fill and player identity, interval, and a target player that still exists) and reinstalled due in its current slot, so the player, which starts idle after a restart, is refilled at once instead of after a whole interval. A config `[[media_fill]]` with the same id wins. Records that fail the checks or are shadowed are kept in `fill-refresh.json.rejected-<unix>-<random>/fill-refresh.json` and logged. An unreadable or corrupt store is moved to `fill-refresh.json.corrupt-<unix>-<random>/fill-refresh.json`. Each directory is created exclusively, so earlier evidence is never replaced; if it cannot be moved aside, API schedule changes are refused so it is never overwritten. `persistent` is true for config schedules and for API schedules whose last store write is confirmed durable. The Windy dialog and every media-player card show this status.

### Scheduled artifact retention

A scheduled capture that cannot reserve space may expire the oldest superseded scheduled clips for the same owner and fill, but only if the eligible clips cover both byte and file quotas. The service keeps manual and legacy captures, every fill's latest good clip, any leased or durably referenced clip, and unresolved capture records. The service refuses capture if it cannot prove reference coverage or make room. An expired job follows the existing history-expiry behavior; there is no new HTTP status value.

The service requires affirmative, durable success evidence for each candidate, even after its job history expires. A missing job record is not proof of success. The service retires the evidence and any remaining job record before it removes files. If a crash interrupts removal after the manifest is gone, the remaining data stays charged against quota and cannot be opened as a capture. Investigate such residue offline; do not remove files based only on age. The retention rule does not migrate legacy artifacts or override store quotas.

## Required verification before deployment

1. Cold/default GPU-free control build and targeted capture tests.
2. Role and per-object denials before any browser allocation.
3. Same-role foreign actor cannot inspect, cancel or download a job.
4. Actual IPv6 HTTP POST reaches the real service and returns a committed artifact.
5. Actual browser-generated media is decodable, has the expected frames and correct colour tags, and contains no unwanted page controls.
6. Cancellation and SIGTERM reap the producer without publishing partial content.
7. Idempotent retries do not start a second browser after the first job completes.
8. Restart recovers terms/job state without reusing identities or inventing success.
9. Missing network isolation keeps URL fetch unavailable.
10. Generated OpenAPI and client schema match the mounted routes.
11. Windy Premium: a wrong password reports `rejected`, the test account reports `premium`, and the secret appears in no response, audit entry, log or plaintext file (`tests/windy_account.rs`).

No production installation or restart has been performed by this runbook.

## Capture accounting and live admission (issue #797)

Status: measurement protocol and blocker record. No live measurement has been taken, and no runtime behaviour has changed.

### Current bounds (from source)

- `ARTIFACT_STREAMS = 2` (`crates/multiview-control/src/web_capture.rs`) limits concurrent artifact streams and pin requests.
- The production capture service uses one management worker thread for captures and fetches (`crates/multiview-webengine/src/service.rs`). Its production configuration (`crates/multiview-control/src/web_capture_startup.rs`) retains at most 4 queued (not running) jobs, 64 finished jobs for status, and 32 fills with retained latest-good artifacts. These are service bounds, not a guarantee of four simultaneous browser jobs: one job runs at a time and accepted work waits in the bounded queue. `JobQueue` in `crates/multiview-webengine/src/job.rs` is not used by this production service and is not a production admission bound.
- Each provider capture request is capped at 64 MiB and 120 seconds (`crates/multiview-control/src/web_capture/provider.rs`).
- The browser host sets the spool encoder to `-threads 2` and caps the spool at 512 MiB (`crates/multiview-webengine/src/browser_host.cjs`).

### Measurement protocol (required before any admission change)

Run on mda001 under an active dense Program, with a matching baseline window for each phase:

1. Phases: zero jobs; one submitted job; and several submitted jobs. In the multi-job phase, confirm one capture runs while remaining accepted jobs wait in the service queue (capacity 4). Measure `browser_verifier` separately if exercising the Premium account verification route; it is not a capture-service queue worker.
2. Per phase, record: process-tree CPU and PSS (browser, GPU, encoder; include verifier only in its separate phase), GPU utilisation, spool bytes, elapsed time, and tick latency and misses from two authenticated `/api/v1/metrics/program` snapshots.
3. Fault injection: hung browser, failed decode, and cancellation. Verify bounded cleanup, no published partial artifact, and an exact conformed frame count.
4. Paired before/after evidence per #768, with exact output time, isolation, quality and functionality preserved.
5. For invariant #1/#10 risk: an R3 design note and chaos/soak coverage.

### Blocker

BLOCKED: web capture and verification bursts in live host admission (#797)
Evidence: this run had no access to mda001 or to a running dense Program. The acceptance requires live process-tree, PSS, GPU, spool and tick measurements, which cannot be produced from this worktree.
Tried: read the job queue, artifact stream bounds and browser host spool settings; recorded the bounds and the measurement protocol above.
Unblock: an operator run of steps 1–4 on mda001 under a dense Program, with the results attached to #797.
Record-ID: 797-live-measurement
