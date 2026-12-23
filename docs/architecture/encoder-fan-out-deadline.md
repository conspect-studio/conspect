# One deadline for the encoder fan-out (design note)

Change class R3: the wait before the encoders, next to invariants #1 and #10. Issue #770.

## Problem

The bake consumer gives every baked tick to one worker per distinct video encoding, then the tick's audio to the audio worker. It did this one worker at a time, and each offer could wait up to four frame periods of its own.

- **The waits added up.** Five slow encoders could hold the consumer for twenty periods in one tick, and each missed tick to fill in added as many again. The queue before the consumer holds four ticks. So one tick within every single limit could still lose many.
- **A slow encoder held up the healthy ones** after it in the list.
- **The two sides could wait for each other.** Workers send their packets to the consumer over a channel of 256 events. The consumer reads it at the start of a tick, not while it waits for a worker. A worker blocked on a full channel cannot take a frame, so the consumer would wait until its limit and end the run, with no encoder at fault. This was found by reading the code. It has not been seen in a log.
- **An offline render could fail** when an encoder needed more than four periods for a frame, although nothing is late offline.

## Decision

- **One deadline per tick received.** It covers all video workers and all missed ticks. Live it is four periods, plus one for each missed tick (at most eight). It does not depend on the number of encoders.
- **Every worker takes what it has room for.** The consumer goes round the workers until all have their ticks. A full one is skipped, so the others go on. Each worker still gets its ticks strictly in order.
- **Events are read while waiting.** They are kept and dispatched at the usual place on the next tick, so the order of dispatch does not change.
- **Audio may wait as long as the video, and always at least four periods of its own,** as before. Otherwise slow video could use up the time, and a healthy audio encoder with a full queue for a moment would end the run. So the longest live wait for one tick is the video's plus four periods, whatever the number of encoders.
- **Offline the limit is two seconds,** the same as the dispatcher's watchdog for a stage that delivers nothing.

## What does not change

- The output clock is not involved. It hands ticks over with `try_send` and never waits for this thread.
- A worker with no room at the deadline still ends the run, and the supervisor restarts it. The error now names the rendition.
- No tick is skipped and no timestamp changes. All encoders still see every tick once.
- Encoders opened while running (output routing, #456) have their own offers that never wait.

## Limits

- The wait polls every millisecond, as before.
- One wedged encoder still ends every base output after the deadline. Ending only its own output is a separate decision.
- The kept events are bounded by the ticks the workers hold, not by a number of their own.
