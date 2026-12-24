# Following a picture to another stream (#734)

An ad break can carry its picture on another MPEG-TS PID than the programme. In
one demuxer context that is a new video stream. The decoder is bound to the
stream it opened with, so until now the source reconnected at each end of a
break. A reconnect costs about 1 to 3 s of still picture, the captions queued for
it, and the sound that arrives before its picture is back.

## Design

The read-ahead thread decides, and the decode loop carries on.

1. While our stream is quiet, the reader holds the packets of the other video
   stream, from its first keyframe on. At most 32 MiB.
2. After 4 s of media on that one stream with nothing on ours, the picture has
   moved. This rule is the one that made the source reconnect before.
3. The held packets go to the decode loop in order, then the live ones. The first
   is marked.
4. At the mark the decoder gives out what it still holds, then starts at that
   keyframe. It is the same code that handles a new picture size.
5. The first picture of the new stream continues the shown timeline one frame
   after the last one, whatever its own clock says. The audio rail gets a new
   anchor from it, as after any clock jump.

If our stream comes back within the 4 s, the held packets are dropped.

The source still reconnects when it cannot carry on by itself:

- the other stream has another codec or clock rate, or its packets do not carry
  their own sequence headers (Annex B H.264 and HEVC, and MPEG-2, do);
- more than one other video stream is sending;
- more than 32 MiB came before the decision;
- a caption track from inside the stream is open, or a caption or metadata stream
  appeared since the source opened;
- a passthrough output is copying the source.

A stream of another program in the same multiplex is never followed.

## Clock and isolation

Class R3 surface, invariants #1 and #10. Nothing new runs on the output clock,
and it waits for nothing here. The hold runs on the source's own reader thread.
It is bounded in bytes and is empty while our stream sends. A live source reads
about 6 s ahead before it starts, so the 4 s decision normally passes unseen. If
the queue does run dry, the tile keeps its last picture, as in any slow fetch.

## Verification

`live_hls_ad_break` plays an encrypted HLS feed with an ad break on other PIDs
and other clocks, for 80 s, through the engine's fetcher and through libav. Both
sources must go into the break and back once each without a reconnect, with the
audio connected throughout. A third feed whose ad has another codec must still
reconnect. Unit tests cover the hold, its limits, the decoder hand-over and the
clock step.

Not covered: NVDEC in CI, which has no GPU, and a real feed. Both need the
production host.

## Rollback

Revert the change. The source reconnects at each end of a break again.
