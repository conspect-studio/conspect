# Audio placement across overlapping timestamp epochs

The audio decode queue can contain distinct epochs whose raw timestamps overlap after a backwards splice. `EpochLog::epoch_of` uses the newest matching epoch. An anchor outside every epoch goes to the nearest one, ignoring whole 33-bit wraps. It used to go to the newest unless it was before them all. When audio opened after the picture last anchored, and then moved to a much lower clock, that gave the old anchor to the new clock, and all new audio was dropped as thousands of seconds late (#734). A video anchor can therefore map a later queued epoch while the older queue head has no mapping. Holding that head forever prevents valid anchored PCM behind it from playing.

The placer discards an unmapped head only when a strictly later queued epoch has a video mapping. It does not infer an anchor, unlock audio, or discard an already mapped older block. Without a video-mapped successor, the existing bounded hold policy remains. Discards count as skipped frames and reduce queue occupancy. The successor scan is cached once per placement pass; the pass remains linear in the bounded queue, with no additional heap allocation, blocking operation, or output-clock dependency.

If video subsequently advances beyond the replay span into a range that uniquely identifies the old epoch, previously discarded old samples cannot be recovered. The policy trades that bounded recovery opportunity for progress of currently video-mapped PCM.

## Which epoch a picture belongs to

Raw timestamps alone cannot tell two overlapping epochs apart, and in an ad break they overlap all the time. The production feed of #734 was recorded for two breaks on 23 December 2026: four ads and then three, every one starting its clock at 1.0 s, most 30 s long. After #1048 the picture followed the break, but the audio of each ad was placed by an earlier ad's picture and dropped as seconds to minutes late.

An earlier version of this note asked for an epoch identity shared by both rails and ruled out inferring one from timing. The rails have nothing to share: they open the feed separately, at different segments, and a reconnect of either starts its own count. So the epoch is now chosen by delay:

- **Live edge.** For each epoch the audio rail keeps the smallest `output time - raw time` at which its newest audio had arrived: where the live edge is on that clock. A stall of more than 9 s moves the edge.
- **Delay.** A picture anchor's `output time - raw time`, minus that, is how long after reaching the live edge the picture shows. For the right epoch it is about the same from one picture to the next (prebuffer plus jitter hold). For another ad on the same clock it is off by the time between the two ads.
- **Choice.** An anchor goes with the epoch whose delay is within 9 s of the previous picture's. Of epochs that fit alike, the one that holds the raw time wins, or else the one nearest to it: the programme's clock runs on through a break, so both sides of it fit, and the audio just after the break can be missing.
- **Stalls.** When none fits but the picture is further on the same clock than the one before it, the feed stalled and carries on: it stays with that epoch. An ad that starts the clock again is not further on.
- **Later.** When none fits because the picture shows much later than the one before it, as after a slow reconnect, it goes with the newest epoch if that one holds its raw time and no earlier picture went with it, and audio is still arriving. Otherwise it may be the picture of the next ad, whose audio is still to come.
- **Waiting.** Otherwise, when none fits, the audio is still to come and the anchor maps nothing for now. After 10 s it falls back to raw time, as before, but only to an epoch within two minutes: audio that opens again inside a break knows only the programme's picture, which is on another clock.
- **Full queue.** A full queue normally stops the audio decoder until something in it is due. While an anchor waits, nothing queued can be placed and no queued epoch holds the anchor's raw time, the oldest audio is dropped instead and decoding goes on. Otherwise the audio that anchor waits for could never arrive, and the rail was silent until the 25 s watchdog.
- **Keeping.** An anchor keeps its epoch as soon as that epoch holds its raw time, and in any case once its picture has been on for 10 s. So the next ad does not take it over, and an old picture never maps the audio of a later ad.
- **Splices.** A backwards jump of more than 8 s starts an epoch (it was 10 s), so 10 s ads are told apart.

Limits:

- Two ads on the same clock that start less than about 9 s apart cannot be told apart. An ad that restarts its clock less than 8 s after the last one is not seen as a splice at all.
- A delay under 2 s was measured on audio that arrived late, as after an audio reconnect. It is not used for the next picture.
- A picture that skipped a whole ad, with the audio of the next one still to come, can be taken for a late picture of the skipped ad.
- The first picture of a connection has nothing to compare with, and goes by raw time and the shortest believable delay.

This runs on the audio placement thread, on at most 128 anchors and 16 epochs. The output clock is not involved.

Regression coverage checks replay progress, preservation of mapped older audio, no discard without a video anchor, and frame accounting. The original CI silence failure is a separate causal claim: a local integration-test pass after this repair does not by itself prove that intermittent failure's root cause.

The production path is `multiview-cli::audio` → `audio_decode_loop_anchored` → `anchored_publish_loop` with `require_video_anchor = true`. Pure queue tests exercise the same placer policy without libav or timing-dependent input.

## When a live stream moves to other streams

An ad break can carry its own PIDs and timestamps. In the production log of 22 December 2026, the audio rail followed the feed to another stream after its ten-second check, and the video rail did not: it kept waiting for the stream it had opened, so the picture froze and nothing anchored the new clock.

The video rail now ends its connection when a live source sends four seconds of another video stream and none of its own, and the ordinary reconnect opens the stream that is there. Other channels of the same multiplex that were there when the source opened never count: a pause in ours must not put another channel on air. Its new anchor belongs to the new clock, so audio is placed again. Until then, audio on the new clock is held, and the stall watchdog is unchanged. The same happens when the feed moves back.

The audio rail follows a stream that was not there when the source opened, nor heard between its own packets, after four seconds too. For a stream that was, it still takes ten: that can be another track arriving in a burst. It keeps the packets of the other streams while it decides (at most 2 MB), so a move loses no audio. Of a track heard beside ours it keeps only the newest packet, because that track's past was never ours. The sound from before the picture has reconnected is then decoded too, and dropped as late: its picture never showed.

An audio connection that has ended, while what is left of it waits for a picture, is closed after two seconds. It used to hold the rail for up to 25.

A source read through the engine's own HLS fetcher has one more link: the fetcher belonged to the picture's connection, and the audio reads from it. So the reconnect to the moved picture stopped the audio too, and it had to load everything again. Now that reconnect keeps the fetcher. Each connection still gets an event observer of its own, and the last one's is retired. After any other end, such as an error, the source starts over from the origin.

The cost is a frozen picture for about four seconds plus the reconnect. Following in place would be shorter, but the decoder, scaler, caption track and timeline are all bound to one stream.

Limits:

- A second video stream in the source's **own** program does count. If the stream we show stops for four seconds while such a stream carries on, the source reconnects. That is what an ad break in the same program looks like, and the two cannot be told apart.
- The reconnect opens the stream FFmpeg ranks best among those it finds, not the one known to be sending. If a feed still declares the stopped stream, or the live window still starts with it, the source can reconnect again after another four seconds, with the usual backoff. The picture would have been frozen in that case before this change too.
- FFmpeg opens a live HLS playlist three segments back. The move is noticed near the live edge, so that is often before it, and the reconnected source would play up to the move and reconnect again. The connection after a moved picture therefore opens at the newest segment. Any other reconnect still opens three segments back. A test with an encrypted live playlist sees two reconnects per break, one at each end. The newest segment leaves less in reserve: if the next one is late, the picture stands still.
- Overnight on 22 to 23 December the production feed logged 82 audio moves in about 7.5 hours, so this many reconnects can be expected there.
- The production log shows the audio move, the late audio and no new picture anchor in the same two minutes. It has no packet trace, so it does not prove which stream the picture was on.

This changes when an ingest connection ends. It runs on the source's own reader thread; the output clock keeps ticking on the last good picture, as for any reconnect (class R2).
