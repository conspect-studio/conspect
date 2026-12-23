# Picture fault detection off the output clock (design note)

Change class R3: work moves off the clock thread (invariants #1 and #10). Issue #773. Related: `probe-starvation.md` (#143).

## Problem

The projection that runs on the output clock's thread looked for black, frozen and silent sources on every fresh tick.

- **Cost.** It reads every pixel of every tile twice. On the build host that took about 1 ms per tick for tiles that add up to 1920x1080, and 4 to 5 ms for 3840x2160.
- **Another picture.** It read each source's store again after the composite. A picture published in between was judged, although the frame shows the one before it.

## Decision

- **The frame carries the pictures it was made from.** `CompositedFrame::source_pictures` is one shared map, from each bound source to the picture the composite selected, or to none. The clock passes on one handle. A late GPU result brings the map of its own job, like its states and times.
- **Live, a thread of its own does the detection.** The clock offers each fresh tick with `try_send` to a queue of one and reads the latest verdict from a wait-free cell. It never waits. If the thread is busy the tick is not looked at.
- **Offline the detection stays in line,** so a render gives the same result every time. There is no live clock to protect.
- **The rules do not change:** thresholds, zones, dwell, debounce, and black before frozen before silent. The same detector code runs, only its input and its thread differ.

## Sources that come and go

The detector used to copy the lists of pictures and audio when the run started. A source added later was never checked, and an edited one was checked against its old audio.

- Pictures come with each frame, so they are always current.
- Audio is looked up at each tick in the program bus's own list, which follows sources added, edited and removed. A run without program audio has no such list. There only the sources of the start are checked for silence.

## What happens when it falls behind

- Dwell runs on output time, so a skipped tick does not shorten or lengthen it. Freeze compares the pictures it did see. Silence needs neighbouring ticks and gathers no evidence over a gap, as before with repeated frames. So if detection took longer than a tick all the time, a silent source would never be reported. It is far from that: about 5 ms for 3840x2160 against 16 to 40 ms.
- The last verdict stays, as it does for repeated frames. After two seconds without a new one a warning is logged, once per stall. The verdict is not cleared: that would report a black source as healthy.
- A verdict only counts for sources that are in the frame.
- Pictures held at most: one tick queued, one in work, and the previous picture of each source, which freeze needs anyway.
- If the thread cannot start, detection runs in line as before. If it ends, the last verdict stays and the warning is logged.

## Consequences

- A badge appears at least one tick later than before. Dwell is 0.3 to 2 s, so this is small.
- One more thread, which uses the time the clock saves.
