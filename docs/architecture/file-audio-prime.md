# Prime file audio with its picture at startup (#152, R3)

Startup holds tick 0, for at most 1.5 s, until every cell-bound source has a
first picture. It did not look at audio. A file's audio is decoded on its own
thread, so the clock could start first. The bus then read silence, and because
a finite-file store resumes at its oldest retained sample rather than skipping
ahead, the file's audio stayed late against its picture for the whole run.
CI first showed it as two silent ticks (80 ms) at the start of four file tests.

The same single wait now also covers each boot file source's audio. It is ready
when 200 ms is buffered, or when its decode thread has ended: a file with no
audio track, an open error or a very short clip must not delay the start. The
cushion covers several ticks at broadcast rates, because a first read longer than the first packet
would run past the data and replay it.

- One shared deadline, unchanged at 1.5 s. Audio never adds a second wait.
- Before the clock exists only. No tick, bus read or consumer ever waits (#1).
  A file whose audio is later than the budget behaves as it does today.
- Live, on-demand, player, tone and AES67 audio are not waited on: they are
  placed by a timeline, start later by design, or generate on read.
- Runs without program audio start no audio threads and wait on none.
