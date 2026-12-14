# Cast SRT rung: engine design note (R3)

ADR-0114 slice 6, engine half. R3 because it adds per-viewer egress next to the
output clock (invariants #1 and #10). The app half is `clients/androidtv`.

## What runs where

| Piece | Thread | Touches the clock? |
| --- | --- | --- |
| `[cast.srt]` listener, libsrt listen callback | libsrt worker thread (callback), `cast-srt-listener` (accept) | No. The callback reads the bounded selector table and the budgets; it writes nothing |
| `POST /cast/<token>/ladder` issuing a selector | control plane (tokio) | No. One short lock on the selector table |
| Per-output feed (`cast-srt-feed`) | one off-clock thread per cast output with an SRT attachment, woken by the registry's bounded hand-off (`try_recv_window`) | No. It is a registry subscriber like the WebRTC feed |
| Per-attachment writer (`cast-srt-writer`) | one thread per attachment | No |

The output clock, the encoder and the bake consumer are unchanged. The feed is
a subscriber of the existing effective-output registry (one subscription per cast
output, however many apps), so no encoder is added (invariant #7).

## Multi-track audio (ADR-0114 slice 6b)

The first version withheld SRT from any output with discrete audio tracks. Now
the program is video, then the program mix as the first (default) audio PID,
then each discrete track the output carries as a further audio PID in the
output's order (PIDs 0x101.. from libav's MPEG-TS muxer). The cap is
`MAX_SRT_AUDIO` = 8 audio streams; a larger set is left out of the ladder
(`available` is false, HLS carries it), never truncated.

* **Names and languages.** Each stream's PMT ISO-639-2 language descriptor is
  the slot's `language` (two-letter tags map to three letters). MPEG-TS has no
  per-stream title, so the names travel in the ladder answer
  (`attach.audio: [{name, language}]`, PMT order). The app maps them by index
  and only when the count equals the player's audio groups.
* **Identity (decision 5.4).** Every audio packet is judged per component
  (`Audio`, `Track(name)`) by the same gate as before; a packet of a stream the
  binding does not describe fences the attachment.
* **Bounds.** Same ceilings (8 MiB, 2 s, 5 s write deadline). The packet cap
  grows by 128 per extra audio stream (512 + 6 x 128 = 1 280 for cast-1) so six
  tracks at ~47 packets/s each do not overflow a healthy session; the byte and
  age ceilings are unchanged, so worst-case memory stays 16 x (8 + 2) MiB.
  `Session::push` retries `try_lock` up to 64 times with `yield_now` (the lock
  covers one `VecDeque` operation, no I/O) before it drops and re-gates; it
  never waits. A window pushes several packets back to back and one lost race
  used to discard a GOP.
* **Subtitles.** Not carried: WebVTT has no MPEG-TS carriage libav writes, and
  in-band DVB/CEA-608 would need a caption encoder on the engine (not built). A
  receiver that sends `need.subtitles = true` is not offered `srt` (HLS carries
  WebVTT); the ladder records `srt: need.subtitles=true (WebVTT not carried)` in the transport's `offer_notes`.
  The app sends `need.subtitles = false` today, so it stays on SRT; a future build that asks for subtitles falls to HLS
  until a text-cue channel exists. The app's track menu lists text groups if a stream ever has them, but
  the engine does not send any today, and the app does not yet request
  subtitles in its ladder call.
* **Track identity (fix after #657).** A discrete track's identity component is
  its declared NAME (`target_track`): the cast labeller records
  `Component::Track(name)`, and the effective binding's `AudioDescriptor.track`
  (which the feed worker and the per-attachment gate use) must be that same
  name. #657 filled it from the route's input id, so on a real engine the gate
  found no label for any track packet and fenced the attachment before the
  first byte (libsrt "Connection was broken", 0 bytes); the loopback tests
  built bindings by hand and never saw it. Regression: the pipeline test
  `effective_bindings_name_discrete_tracks_by_declared_name_not_input`.
* **Diagnostics.** A refusal after the handshake, a feed fence (with the
  component and tick that failed the gate) and a session end (packets written)
  log at info/warn once per event. Nothing per packet, no token or selector.
* **Android TV.** MENU (or a long press of the centre button) opens an audio and
  text track dialog driven by the D-pad; the choice is a Media3
  `TrackSelectionOverride`, so no reconnect.

## Bounds (invariant #10: drop, never grow, never await a client)

| Hand-off | Count | Bytes | Age | When reached |
| --- | --- | --- | --- | --- |
| Registry hand-off to the feed | 2 windows (existing) | existing | existing | window dropped by the registry |
| Attachment queue | 512 packets | 8 MiB | 2 s | everything queued is discarded and the session is re-gated to the next video keyframe (`Session::push`) |
| libsrt send buffer | `SRTO_SNDBUF` 2 MiB (explicit) | | libsrt too-late drop | libsrt drops; a send that cannot finish ends at the 5 s write deadline and the attachment closes |
| Pending selectors + live connections | 16 | | selector 30 s | the ladder does not offer SRT |
| Pre-auth budgets | per source (IPv4 or IPv6 /64) burst 32, 4/s; 1 024 sources; listener burst 128, 32/s | | | the callback refuses |

`Session::push` never blocks: it takes one uncontended mutex held only for a
`VecDeque` operation (no I/O under it), so the feed worker cannot wait on a
slow app. The writer owns all socket I/O. Dropping from the middle of a GOP is
never done: the queue is cleared and only a keyframe re-opens it.

Worst case memory: 16 x (8 + 2) MiB = 160 MiB of referenced encoder output,
reached only if every app stalls at once.

## Security (decision 5.7)

* The selector is 16 OS-random bytes, one per ladder answer, 30 s, consumed by the
  first authenticated connection, one unconsumed per token.
* Passphrase = HKDF-SHA256 of the token and the selector (`derive_passphrase`);
  the engine and the app share a test vector.
* The callback order is budget, table lookup (constant time over all entries, no
  derivation for an unknown selector), passphrase to libsrt. Every refusal is
  reject code 1403. Nothing is counted per selector or per token, so a flood
  can neither evict nor lock out a valid receiver.
* After `srt_accept`, the engine requires `SRT_KM_S_SECURED` on both key states
  (enforced encryption is set explicitly), redeems the selector, and runs the
  registrar: the shared token check at the issuing generation and the same
  labels, make-before-break registration, then once more. Failure closes the
  socket; an older attachment is untouched.
* A libsrt below 1.5.7 refuses every listener bind, including this one
  (`srt-libsrt-too-old`); the listener reports it as `last_error`, the run goes on and
  the ladder never offers `srt`.
* Binds dual-stack `[::]` (`SRTO_IPV6ONLY = 0`). The passphrase goes through the
  socket option only. A Rust panic in the gate is caught in the trampoline and
  refuses; none unwinds into libsrt.
* The listen-callback state is leaked once per bind (libsrt has no point after
  which its threads can no longer call the hook).

## Connect failures (decision 4.6)

One attempt is one selector the engine issued. It counts at most once, against
its output: when a newer selector of the same token replaces it, when it expires
unused (30 s), or when the engine refuses the authenticated connection. So a
blocked UDP port, a handshake timeout and a wrong passphrase count, and an
attempt that attaches does not. A selector the engine fenced before sending it
(no usable host) does not count; one whose token is revoked while it is pending
still counts. The app's own `failed` report is not used: it
arrives once, after its retries. `GET /api/v1/cast/config` shows
`outputs[].srt_connect_failures` for the last hour (in memory, at most 4096
failures; lost on restart). An attempt still pending is not counted yet. An app
that takes an offer and never dials (a new LOAD in between) counts as failed.

## Tests

* `multiview-srt-sys/tests/listen_gate.rs`: gate admits only the issued stream id;
  wrong passphrase, unknown selector and a panicking gate are refused.
* `multiview-cli` `cast_srt::tests` (real libsrt caller, real registry, real H.264):
  valid MPEG-TS with wire PTS equal to engine time; one-time selectors; 100
  wrong-passphrase handshakes from 4 threads while an attachment plays (no
  overflow, no reconnect, still written) and a valid receiver still attaches;
  a never-reading consumer plus 160 failed connects while 720 x 200 KiB access units are
  offered (producer offers stay in milliseconds; queue overflows discard and re-gate);
  the three queue ceilings deterministically.
* Multi-track: a libsrt caller with seven audio streams (mix + six tracks)
  ffprobes seven AAC streams tagged `eng, eng, fra, deu, spa, eng, fra`, each
  PID carries payload; an output over the cap is not available; the chaos test
  offers 720 windows of video plus seven audio packets to a consumer that never
  reads and asserts offers stay in milliseconds and the queue never exceeds its
  packet or byte ceiling.
* `cast_output::pipeline_tests::srt_rung` (real pipeline, control plane and
  listener): a libsrt caller stops reading for 60 s, then re-attaches; queues
  stay within 512 packets, 8 MiB and 2 s, the 5 s write deadline ends the
  stalled session (asserted on the writer's close cause), and the clock and HLS
  binding match a control run. RSS is printed, not judged, here. Run by the cast
  CI job.
* Memory (decision 6): `cast_srt::tests::a_stalled_readers_memory_returns_within_16_mib`
  runs the listener, feed and writer alone in a child process: after a warm-up
  viewer, a 60 s stalled viewer and a resumed one, RSS is within 16 MiB of its
  start. `the_memory_bound_sees_packets_retained_past_their_session` is its
  negative control. **Not shown:** the same bound for the whole engine process.
  In the pipeline soak the process grows about 355 KiB/s (162 to 273 MiB over
  320 s with a reading viewer; the control run without SRT grows at a like rate);
  the cause is not diagnosed.
* `multiview-control` `cast_srt` (selector, budgets, HKDF vector) and `srt_rung`
  route tests (offered only to an Android TV claim, registered only after
  authentication, revoked token and engine-minted label refused).
