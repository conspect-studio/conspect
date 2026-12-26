# Runbook: Google Cast (cast outputs)

Design: [ADR-0111](../decisions/ADR-0111-cast-output.md), [cast-output.md](../architecture/cast-output.md).

## 1. Set up

1. Declare one cast output per picture you want on Cast devices at the same time (outputs change with a restart):

   ```toml
   [[outputs]]
   kind = "cast"
   id = "cast-1"
   # On a canvas larger than 1920x1080 give the output its own picture (costs one encoder):
   # [outputs.format]
   # width = 1920
   # height = 1080
   ```

   A canvas faster than 30 fps cannot carry a cast output yet (#343); validation says so.

   For mixed display sizes, keep the full-resolution output first and append a shared
   HD output to the accepted configuration, not one output per display. Use a unique
   id and directory. Copy the intended audio and subtitle slots and check their routes.

   ```toml
   [[outputs]]
   kind = "cast"
   id = "cast-hd"
   [outputs.format]
   width = 1280
   height = 720
   ```

   This is a Class-2 change. Back up the configuration, validate the candidate with
   `multiview validate <config>`, check encoder capacity and restart the engine.
   Scan for displays. Start engine sessions by feed, without an explicit output.
   The Cast page binds a session to the discovered display (`receiver_id`), so an
   expired scan or a changed address does not matter. A start by address alone
   must match an endpoint discovered within 120 seconds; a hostname does not match
   the model. Maintained assignments save the ceiling on creation. For an
   older assignment, stop it, scan and create it again to retain the HD limit.
   A viewer without a limit gets the largest output that does not enlarge the feed,
   also when an HD output already casts the same feed. It uses the HD output for an HD
   source, or when no larger output can be used; the log then says
   `cast: not the best size`.
   Match the session output ID to the resource `id` in `GET /api/v1/outputs`.
   Check `body.id` and `body.format` for the configured name and picture size.
   For a discovered Nest Hub or Hub Max, check that `GET /api/v1/cast/sessions`
   shows the HD output. Confirm advancing playback time and decoded frames in
   `GET /api/v1/cast/streams`, not just a successful connection. Three displays
   on the same feed should have three grants on one output. Stop one and check
   that the other two continue. Different feeds need separate available outputs.
   For rollback restore the previous configuration and matching binary, restart
   and verify the original outputs. No display-specific configuration is needed.

   Audio languages and subtitles (#418) are slots of the cast output, declared like on an HLS output; the device
   and the Cast panel's Audio and Subtitles pickers list them:

   ```toml
   [[outputs.slots.audio]]            # slot 0: the program mix
   language = "en"
   [[outputs.slots.audio]]            # slot 1: a discrete track ([audio] route target_track = "commentary")
   track = "commentary"
   language = "de"
   [[outputs.slots.subtitle]]
   language = "en"
   name = "English"
   source = "cam1"                    # the source whose captions it carries; re-patch on the Routing page
   ```

   Subtitle slots need a build with the `overlay` feature (every preset has it): it wires the caption sources the
   slots carry. A build without it refuses a config with subtitle slots at `validate` and at start-up, instead of
   publishing a subtitle track whose segments never carry a cue (#508; that `0 cues` came from the build features, not
   the FFmpeg version: the cast proof's subtitle check passes on Debian's FFmpeg 7.1.5 and on the pinned 9.0.2).

   Several pictures (for example two cameras) are several cast outputs: a Chromecast decodes one video at a time,
   and the Cast panel's Video picker moves the device to another cast output.
2. The host name must resolve on public DNS (Cast devices use their own resolvers and ignore LAN DNS) and serve a
   certificate chain the device's firmware trusts, on port 443.
3. Receiver application id. The Conspect receiver is registered as application `8E05190C`
   (`https://cast.conspect.studio/`); set `MULTIVIEW_CAST_APP_ID=8E05190C` (or `[control] cast_app_id = "8E05190C"`).
   Until that application is published, register each test device's serial number in the Google Cast SDK
   Developer Console (https://cast.google.com/publish) under that application and reboot the device afterwards.
   Air-gapped or own registration: register a Custom Receiver with URL `https://<host>/cast/receiver/` (the engine
   serves the same files) and configure that id instead. The web sender requires the registered id.
4. Build with `devices-net` + `discovery`. Direct HTTPS uses `network.public_host` and the effective TCP
   port. Set `[control] cast_media_base` to the public HTTPS origin to override it or behind a proxy.
   The receiver must reach that origin. The engine needs `_googlecast._tcp.local.` DNS-SD (UDP 5353 on
   the LAN or a scoped mDNS gateway) and a permitted TCP route to the advertised port (normally 8009).
   Discovery alone does not prove that either direction works.
5a. Fast HLS preset: `[cast] segment_ms = 1000` (default 2000; only 1000 and 2000 are accepted) cuts 1 s segments on the
   1 s GOP and keeps the 10-segment window. The hosted receiver detects it from the EXTINF values in `video.m3u8` and
   switches to 3 s presentation delay, 1.5 s rebuffering goal and 6 s buffering goal: about 3.8 s behind live in the
   cast-proof harness against 7.9 s for 2 s segments. Takes effect on engine restart / config apply of the pipeline;
   mda001 accepted state: set `config.cast.segment_ms = 1000`.
5. Transport ladder ([ADR-0114](../decisions/ADR-0114-cast-low-latency-ladder.md)): `[cast] ladder = ["hls"]` is
   the default. The receiver plays every rung it is offered, in the order of the list, and steps down on failure,
   a stall (no frame for 2 s), a closed transport or a latency above three times the target; HLS is the floor.
   The low-latency ladder is `[cast] ladder = ["moq", "webrtc", "hls"]` and needs, on the engine:
   a build with `moq-output` and `webrtc-native`; the MoQ listener (`MULTIVIEW_MOQ_ENDPOINT=https://<host>/moq`,
   `MULTIVIEW_MOQ_PROTOCOL`, on the front door's UDP 443); the WHEP lane of the same socket with
   `[network]`/`webrtc.advertised_addresses` naming the public address (a loopback address is enough for a test).
   MoQ is offered only while a registry subscription is free (16 per run, shared with the desk) and the output
   is labelled; WebRTC adds one Opus encoder per cast output while it has viewers. Removing a rung from the list
   is the kill switch. Measured in the harness (loopback, 640x360, tick to picture): HLS 8.4 s, MoQ 0.66 s,
   WebRTC 0.23 s; device numbers are still to be measured (ADR-0114 section 13). The Android TV rung `srt` is below. The probe and every step-down are stored with the stream.

   **SRT for the Android TV app** (ADR-0114 slice 6; [design note](../architecture/cast-srt-rung.md)). Config:
   `[cast] ladder = ["srt", "moq", "webrtc", "hls"]`, `android_tv = true`, and
   `[cast.srt] enabled = true`, `port = 9010`, `latency_ms = 600` (default; 120-2000), `host = "<public name>"` (default: the
   request's `Host`). Needs a build with `srt-libsrt` and a libsrt >= 1.5.7 at run time (below that the
   listener reports `srt-libsrt-too-old` as its error and `srt` is never offered). The listener is a
   dedicated dual-stack `[::]` UDP port, separate from any SRT output (mda001's `srt-multiview` is UDP 9000);
   open **UDP 9010** (inside the estate's 9000 to 9100 SRT grant) and add the per-source nft limit for it as for UDP 443.
   The rung is offered only to a client that declares `receiver.kind = android-tv` with `caps.srt >= 1.5.7`
   (the Conspect Cast TV app, `clients/androidtv`), and only after the web sender sets
   `androidReceiverCompatible` (`android_tv = true` in `GET /api/v1/cast/config`). The device steps (Cast Console
   package registration, serial registration, sideload) are the app README's operator steps. Unverified on
   hardware: see the PR description.

## 2. Cast

On **Cast**, select the engine feed and one or more receivers. Start the sessions. Check **Live sessions**
for playback on each TV. Closing the tab does not stop them. Stop one TV and verify the others still play;
stop the last to release its stream. Each receiver owns a separate token, not a separate encoder for the same feed.
The API equivalent sends `receiver_id`, the `id` TXT record from `GET /api/v1/discovery/devices`, with an
empty `address`. A `409` means that the display is off, is not visible to the caller, or shares its id or
endpoint with another display. **Identity conflict** on the Cast page is the last case: turn off or reset the
duplicate, then rescan. Older assignments stay on their address; stop and create them again to follow the display.
Use **Start cast** with a known address if DNS-SD cannot cross the network boundary.

For a TV only visible to a sender, start **Cast from this browser**, then **Transfer control to the engine**.
The app equivalent is `POST /api/v1/cast/sessions` as the stream owner with
`{"address":"","handoff_stream":"<stream id>","receiver_session":"<Cast SDK session id>"}`.
An empty address uses the last accepted receiver report's transport peer (less than 30 s old), port 8009.
For a proxy, NAT or nonstandard port, supply the reachable receiver authority instead. The engine checks
its dial policy, joins the matching app session and verifies the current media content ID against the stream URL.
No LAUNCH or LOAD is sent to prove ownership. Wait for 201 with the same stream id before disconnecting the
sender **without stopping playback**. On a refusal, keep the sender connected; verify the route and retry.
A different public URL or missing media identity fails closed. Stop the engine session to revoke the stream.

## 3. When it does not play

Read `GET /api/v1/cast/config` and the stream (`GET /api/v1/cast/streams/{id}`), or the Cast page's detail line.

| What you see | Meaning | Do |
| --- | --- | --- |
| The TV shows the Cast spinner and never the Conspect screen | The TV never loaded the receiver page (`https://cast.conspect.studio/`, or `receiver_last_fetch` stays empty for a self-hosted receiver): DNS, firewall, or the device is not registered for an unpublished app | Open the receiver URL from a phone on the TV's network. Check the device serial in the Console and reboot the device. Check the certificate chain (section 4) |
| Receiver page fetched, stream `fetches.playlists = 0` | The receiver did not request the stream: the LOAD was rejected (wrong origin or path) | Receiver log (section 5); the page's host must be the host the browser is on |
| `unreachable` and `ended: true` | The display did not accept the connection or the launch for 60 s, or it was lost while it played: the session then ends when the display has not fetched the stream for 60 s, or after 10 minutes without a control connection. The engine tried after 5, 10, 20, 40, then 60 s. | Check the display and start the cast again. Use **Reconnect automatically** when the engine must keep trying |
| `no-media` and `ended: true` | The stream expired: the display never fetched it (90 s), stopped fetching it (60 s), or the cast reached 12 hours. `idle_reason` says which. | Check the display. Start the cast again |
| `load-failed` with `Playback failed repeatedly` | The one-shot stream exhausted its three retries (5, 10 and 20 seconds). Only PLAYING resets the budget. Saved devices and maintained sessions retain their recovery policies. | Correct the media or receiver problem. Start the cast again. The engine stopped its app and closed the connection; the ended session stays listed for 10 minutes to show the reason. |
| Playlists fetched, no `playing` report, report `error` set | Playback fault | The report's sentence and codes (`shaka 1001` = HTTP status, `3016` = decode) |
| "The cast stream has ended or its link expired" on the TV | The token was revoked (Stop, or a take moved the cast output to a feed the cast's owner may not see) or expired (60 s without a playlist fetch, or 12 h) | Start the cast again; `GET /api/v1/cast/streams/{id}` shows `cast-stream-revoked` and the reason |
| `409 cast-capacity` | Every cast output is in use with other pictures | Stop a cast or declare another cast output |
| `409 refused-feed-not-fresh` | The feed had no picture for about 10 s. A start waits that long for a source that opens slowly | Check the source. If it plays, try again in a few seconds |
| You want to know why a cast did not start | The engine log has one line for each refused start | Find `cast: start refused`: it gives `output`, `feed`, `outcome` and `waited_ms` |
| `409 capacity` (routing) | No encoder free for that picture | Stop another routed feed |
| You want to know why a transport was left | The engine log, one stream at a time | `cast ladder verdict` names the rung offered. `cast rung failed on the receiver` gives the stage, the time and what the player saw: `on screen after N ms` means that its picture was attached, `never on screen` that it was not. `the player did not attach it within 5000 ms` means that the Cast SDK kept the previous item. `cast rung shows its first frame` names the rung that plays and its time |
| You want to know what the TV can do, or its latency | The receiver's probe and figures | `GET /api/v1/cast/streams/{id}`: `receiver.caps` (what the device's browser supports), `transport.rung`, `transport.first_frame_ms`, `transport.latency_ms` (tick to present; `null` when `latency_method` is `unavailable`, for example with no engine clock yet), `transport.stalled` (no frame presented for 2 s) |
| Cast output shows `last_error` about its directory | `dir` holds files the engine did not write | Point `dir` at an empty directory or remove `dir` |

## 4. Certificate check

```sh
echo | openssl s_client -connect <host>:443 -servername <host> -showcerts 2>/dev/null | grep -E ' s:| i:|NotAfter'
```

A Cast device validates the chain against the roots in its firmware. If a device never fetches (first row of the
table) while a phone on the same network can open the receiver page, issue the host's certificate from a chain
that ends at a long-established root and try again.

## 5. Receiver log on the device

The device must be registered in the Console (section 1.3). In Chrome on a computer on the same network open
`chrome://inspect`, wait for the device under "Remote Target", press "inspect", open the Console and filter on
`[conspect-cast]`. Every decision of the receiver is logged there (accepted or rejected LOAD, state changes,
errors with codes, retries, token checks). A token is never logged beyond its first 6 characters.
To show Google's debug overlay on the TV, start the cast with `customData.debug = true` (the Cast page has a
"Receiver debug overlay" switch for admins).

## 6. Verify a stream without a device

```sh
cargo run -p multiview-output --example cast_validate -- <state dir>/cast/<id>     # while a cast is active
tools/cast-proof/run.sh                                                             # engine + Shaka + receiver SDK in headless Chrome
```
