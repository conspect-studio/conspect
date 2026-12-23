# Audio placement across overlapping timestamp epochs

The audio decode queue can contain distinct epochs whose raw timestamps overlap after a backwards splice. `EpochLog::epoch_of` uses the newest matching epoch. An anchor outside every epoch goes to the nearest one, ignoring whole 33-bit wraps. It used to go to the newest unless it was before them all. When audio opened after the picture last anchored, and then moved to a much lower clock, that gave the old anchor to the new clock, and all new audio was dropped as thousands of seconds late (#734). A video anchor can therefore map a later queued epoch while the older queue head has no mapping. Holding that head forever prevents valid anchored PCM behind it from playing.

The placer discards an unmapped head only when a strictly later queued epoch has a video mapping. It does not infer an anchor, unlock audio, or discard an already mapped older block. Without a video-mapped successor, the existing bounded hold policy remains. Discards count as skipped frames and reduce queue occupancy. The successor scan is cached once per placement pass; the pass remains linear in the bounded queue, with no additional heap allocation, blocking operation, or output-clock dependency.

This policy inherits the existing raw-clock identity limitation: raw timestamps alone cannot distinguish two overlapping epochs. If video subsequently advances beyond the replay span into a range that uniquely identifies the old epoch, previously discarded old samples cannot be recovered. The policy trades that bounded recovery opportunity for progress of currently video-mapped PCM; it does not establish stronger cross-rail epoch identity. A future explicit shared epoch identity must be designed across both rails, not inferred from wall-clock timing.

Regression coverage checks replay progress, preservation of mapped older audio, no discard without a video anchor, and frame accounting. The original CI silence failure is a separate causal claim: a local integration-test pass after this repair does not by itself prove that intermittent failure's root cause.

The production path is `multiview-cli::audio` → `audio_decode_loop_anchored` → `anchored_publish_loop` with `require_video_anchor = true`. Pure queue tests exercise the same placer policy without libav or timing-dependent input.

## When a live stream moves to other streams

An ad break can carry its own PIDs and timestamps. In the production log of 22 December 2026, the audio rail followed the feed to another stream after its ten-second check, and the video rail did not: it kept waiting for the stream it had opened, so the picture froze and nothing anchored the new clock.

The video rail now ends its connection when a live source sends four seconds of another video stream and none of its own, and the ordinary reconnect opens the stream that is there. Other channels of the same multiplex that were there when the source opened never count: a pause in ours must not put another channel on air. Its new anchor belongs to the new clock, so audio is placed again. Until then, audio on the new clock is held, and the stall watchdog is unchanged. The same happens when the feed moves back.

The cost is a frozen picture for about four seconds plus the reconnect. Following in place would be shorter, but the decoder, scaler, caption track and timeline are all bound to one stream.

Limits:

- A second video stream in the source's **own** program does count. If the stream we show stops for four seconds while such a stream carries on, the source reconnects. That is what an ad break in the same program looks like, and the two cannot be told apart.
- The reconnect opens the stream FFmpeg ranks best among those it finds, not the one known to be sending. If a feed still declares the stopped stream, or the live window still starts with it, the source can reconnect again after another four seconds, with the usual backoff. The picture would have been frozen in that case before this change too.
- FFmpeg opens a live HLS playlist three segments back. When a break has only just begun, that is before it, so the reconnected source would play up to the break and reconnect again. A connection that ended this way within 30 s is therefore followed by one that opens at the newest segment. A test with an encrypted live playlist sees two reconnects per break, one at each end; before this rule a short playlist gave three.
- Overnight on 22 to 23 December the production feed logged 82 audio moves in about 7.5 hours, so this many reconnects can be expected there.
- The production log shows the audio move, the late audio and no new picture anchor in the same two minutes. It has no packet trace, so it does not prove which stream the picture was on.

This changes when an ingest connection ends. It runs on the source's own reader thread; the output clock keeps ticking on the last good picture, as for any reconnect (class R2).
