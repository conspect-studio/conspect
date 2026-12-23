# Bounded exit after a fatal output fault or a stop signal (issue #309)

Status: design for the fix in issue #309. Class R3 (invariant #1).

## Problem

When the output falls behind the clock beyond the admitted envelope, the engine decides that it
cannot continue ("output fell N ticks behind the clock"). Its recovery is to exit and let systemd
start a fresh process. On 11 November the time from that decision to the process exit was 13 to
44 s. A clean `systemctl stop` took 17 s. For all of that time the outputs are dead and nothing is
restarting.

## Cause, measured (see the comment on #309 for the full table)

- **Egress is fast.** On a forced fatal, the encoder, muxer and HLS finalize stage joins within
  100 ms of the clock's return. The whole pipeline teardown, up to `main` returning, takes
  0.19 s on a small pipeline.
- **Source teardown is slow, and serial.** For each live source, the teardown waits up to
  `TEARDOWN_JOIN_GRACE` (3 s) to join the producer and up to 3 s again for its exit latch. The
  ingest supervisor waits up to `INGEST_JOIN_GRACE` (2 s) per thread. Producers blocked in a libav
  network read (HLS fetches, captions readers) never see the stop flag, so they use their full
  grace. In production this took 12 to 25 s.
- **The runtime drop after `main` is slow.** `#[tokio::main]` drops the runtime after `main`
  returns, and that waits for blocking-pool work that is still running. In production this took
  0.7 to 17 s.

## Decision

1. **One watchdog thread, a wait-free arm.**
   - `exit_watchdog::enable()` runs once in the `multiview` binary's `main`. It starts one
     dedicated OS thread that waits, at most 20 ms at a time, so an arm that races its
     start is still seen. Library users (tests, other binaries) never call it, so
     nothing can end their process.
   - `exit_watchdog::arm(cause)` is wait-free and allocation-free and never logs: it
     compare-and-sets a deadline, raises the cause, and unparks the thread. So it is safe to
     call from any thread, including the output clock.
   - The first arm fixes the deadline, and it never moves: the bound is measured from the
     first exit decision. A later `Fatal` upgrades a `Stop` (a run that fails during its stop
     exits 1), but it does not extend the deadline. A `Stop` never downgrades a `Fatal`.
   - At the deadline, if the process is still alive, the thread acts as follows:
     - It starts a backstop thread. That thread calls `_exit` if the notice has not been
       written within 500 ms. If the backstop cannot start, the watchdog
       calls `_exit` at once, without the notice.
     - It writes one line to fd 2 itself, with raw complete writes (no std stderr lock, no
       tracing: either may be the stuck part). A blocked stderr is cut by the backstop.
     - It ends the process with `_exit` (no C exit handlers, #1031) and the cause's code: 1 for
       a fatal, 0 for a stop.
       A stop exits 1 instead when outputs are still open, or when the run's own verdict
       is a failure (it faltered: frames were shed). That is the same code a normal return
       would give.
2. **Arm points: every exit decision.**
   - The bake consumer returns a fatal error (live run only, never with a test seam), or the
     consumer could not be spawned.
   - The output clock sees the egress fatal flag (`stop_on_egress_failure`) or a disconnected hot
     queue. This also covers a consumer that died without returning, for example a panic.
   - The engine loop returns an error.
   - The egress join returns an error. This upgrades a stop to a fatal (exit 1); the deadline
     stays. On a consumer error, the join still waits for the sinks (bounded) before it
     returns, so their trailers and HLS finalize land.
   - **Outputs still open at the deadline.** Each live egress counts as open until its join has
     resolved every output, on every return path (a drop guard). An output stays open only when
     the consumer is still running at the grace, or a sink is detached as wedged (an explicit
     flag). If a stop reaches the deadline with outputs still open, it exits 1, not 0: the
     outputs did not finalise. This covers a wedged consumer and a wedged sink alike. A slow
     but healthy drain that finishes before the deadline still exits 0. There is no progress
     heuristic: only the result matters.
   - Any failed `run` (startup or engine, full pipeline or `--software`).
   - A stop signal (SIGTERM or Ctrl-C).
   - Not armed: a failed non-run command, an offline render (every arm in the pipeline is gated
     on the live drop-on-overload policy), the in-process test seams.
3. **The bound.** The deadline `EXIT_DEADLINE = 2 s` runs from the first exit decision to
   the watchdog's fire. The process is then gone within the exit-path backstop
   (`EXIT_PATH_GRACE`, 500 ms). The full ceiling is below (#350).
   - The measured useful teardown takes about 0.2 s: egress (encoder flush, muxer trailer, HLS
     `#EXT-X-ENDLIST`) and the ProgramSet shutdown. So 2 s is a 10× margin.
   - The sink wedge grace (`SINK_WEDGE_GRACE`, 2 s) still applies inside it: a wedged sink is
     detached or cut. That is the same outcome as before, but sooner.
   - Each phase of the egress join (the consumer wait, then the sinks) waits
     `min(SINK_WEDGE_GRACE, time left to the armed deadline)`. With a deadline armed, every
     phase ends at that one instant: the join never waits past the bound, and a sink still
     running then counts as wedged (outputs open). Without an armed deadline (offline renders,
     library use) each phase keeps its full grace, as before.
   - **The bound (#350).** It has three parts:
     - **The deadline:** the watchdog fires 2 s after the first exit decision, measured on
       its own monotonic clock. No wait is longer than 20 ms, the last 20 ms go in 1 ms
       steps, and every wait targets the absolute deadline. So lateness never accumulates:
       the fire is late by at most the lateness of the one wait that crosses the deadline.
       (One long wait could wake late by an amount that grows with the timeout: macOS
       timer coalescing.)
     - **The wake latency:** the OS decides when a waiting thread runs again. The watchdog
       runs at the output clock's scheduling class (macOS QoS user-interactive; the class it
       got is logged). The hard-exit line reports its longest wait (`max_wait_ms`) and the
       worst lateness of a single wait (`worst_wake_late_ms`, measured tightly around the
       wait). This latency is the host's, not the design's:
       - a dedicated Apple-silicon host, idle or with 28 busy CPU loops: at most 11 ms;
       - a shared macOS CI VM (3 vCPUs, software-heavy encode): 92 and 106 ms on one long
         wait; with 20 ms waits, 121–156 ms in every run of two
         40-run series, and 143 ms in another.
         The cause is outside the process (the VM's scheduling under load).
     - **The exit path:** after the fire, the backstop starts, the notice is written and
        `_exit` ends the process; the backstop cuts a blocked notice at 500 ms
        (`EXIT_PATH_GRACE`).
   - **What the design promises:** decision → process gone ≤ 2 s + the host's single-wait
     wake latency + 550 ms. On a host whose wake latency is at most 50 ms that is **2.6 s**;
     measured 2.00–2.03 s on the Apple-silicon host, idle or loaded. It is not a hard
     real-time guarantee: the watchdog and the backstop are sleeping threads.
   - The hard-exit line carries `fired_after_decision_ms`, so every hard exit shows its own
     decision → fire time.
   - On a fatal, the bound starts at the fault, before the sinks begin to finalise (they see
     end-of-program when the failing consumer returns). So a sink gets the rest of the bound
     to finalise, not a fresh grace; the join never waits past the armed deadline. A sink
     whose finalise takes longer than that remainder is cut. HLS segments and manifests stay
     valid (atomic publish), and the finalised manifest lands only if it is in time.
4. **Useful work first.**
   - The pipeline teardown now joins egress (consumer and sinks: trailers, HLS finalize)
     **before** the source teardown. So the outputs are final within about 100 ms of the clock
     returning, inside the bound.
   - Source teardown (bounded and warned per producer) runs after it, and the deadline cuts
     whatever is left.
   - As soon as any exit is decided (a stop or a fatal), a dedicated OS thread with its own
     small runtime starts the durable shutdown work, concurrently with the pipeline teardown:
     - the control plane's graceful drain;
     - the ADR-W024 final Running persist;
     - the event-journal flush (first, and it waits up to 500 ms for the worker to apply it).

     It does not wait for the main runtime, whose workers may be busy with the synchronous
     teardown. The ordinary end-of-run steps still run if there is time (the persist is
     idempotent).
   - The drain (10 s ceiling) is cut by the deadline. In-flight requests get the remainder of
     the bound, about 2 s. A client whose request was cut cannot tell whether a mutation landed.
   - **What is guaranteed, and what is best effort.** The exit bound is the guarantee. The
     exit-time journal flush (up to 500 ms) and Running persist run inside it, as best effort:
     - the persist captures the mutations committed before it composes;
     - a mutation committed after that, during the drain, is not durable across the restart;
     - a flush or persist still in flight at the deadline is lost, and the log shows no
       "exit-time running-state persist written" line.

     The bound takes priority over these steps: they are cut, never waited for.

5. **A stop reports its own exit code (#1031).** Eight of eight service stops in one production
   journal ended in `SIGKILL`, 2.5 s after the stop, so systemd recorded each as failed. Changes:
   - **The hard exit skips C exit handlers.** The watchdog used `std::process::exit`, which runs
     `atexit` handlers and library destructors while detached threads are still inside those
     libraries. If one blocked for 500 ms, the backstop sent `SIGKILL` and the exit code was lost.
     The watchdog now calls `_exit` after the notice. The backstop does the same if the notice
     write blocks, so the engine never kills itself with a signal. The backstop already skipped
     these handlers, so nothing new is lost. A stop that finishes in time ends the same way after
     `main`'s work, because detached threads can still be running then too. Which handler blocks in production is not known, and
     the fix does not depend on it.
   - **Every producer is told to stop at once.** After the egress join, one pass over the stop
     registry raises every flag: demand-managed sources, startup producers, media players,
     captions and hub-owned producers. Teardown then waits for each in turn, as before, but they
     all stop during the same wait. Before, a source late in the list was told to stop only after
     the earlier ones had left or used their grace.
   - **Source waits end 750 ms before the deadline** (`TEARDOWN_RESERVE`). They all share that one
     instant: the demand worker, in-flight starts, producer joins and the ingest supervisor. A
     producer still running then is detached, as it would be at the deadline. The rest of the
     bound is for the run tenants and the return from `main`. The runtime drop then waits for
     blocking-pool work for at most half of the time left.
   - **A stop interrupts a blocked live read.** libav polls the source's stop flag while it opens
     or reads a live input, so a video or audio rail leaves at once, not after a libav timeout of
     10 to 30 s. Playlist requests that cannot be interrupted run on a helper thread, which the
     rail abandons; the request ends by its own timeout. This also applies when a source is
     edited or removed while the engine runs.
     - Closing the input is never interrupted, so an RTSP session still ends at the server with
       `TEARDOWN`. A server that does not answer it can hold the close for the libav timeout.
     - Not covered: files and capture devices.
   - A stop can still use the whole 2 s, for example while a browser holds a control-plane
     connection open. It then exits with its own code, not `SIGKILL`.
   - The output clock has already returned when any of this runs, so invariant #1 is not touched.

## Why the outputs stay valid at a hard exit

- **HLS manifests** are always written as `<name>.tmp`, fsync, rename
  ([hls-manifest-publication](hls-manifest-publication.md)), so at any instant the on-disk
  manifest is the last committed one. A hard exit before finalize omits `#EXT-X-ENDLIST`. That is
  the same state as a crash, and players handle it.
- **HLS segments** are muxed into `<seg>.tmp` and renamed after they close. A segment that was
  open at the exit stays a `.tmp` file, which no manifest lists.
- **PR 255** (HLS publish on the error path) lands its finalize inside the egress join, which now
  runs first. The chaos test requires `#EXT-X-ENDLIST`.
- **File outputs** (`program.ts`, `.mkv`, `.mp4` targets) write their final path in place. Their
  trailer is part of the egress join, which runs first and takes milliseconds.
  - **New truncation band:** a finalise that takes longer than the bound (about 2 s) is now cut.
    Before this change, it got the 13–44 s teardown window and usually completed.
  - The egress join's sink budget (`SINK_WEDGE_GRACE`, 2 s) starts at the same instant as the
    exit bound. A sink that is still finalising at the bound is cut, and its `WEDGED` report
    line is not printed.
  - For MP4, a missing `moov` atom makes the file unplayable.
  - The MPEG-TS outputs the engine ships for live use (HLS segments, `program.ts`) stay
    readable up to the cut.
  - Recorded file outputs that need a trailer, and the cost of a longer bound for them, are a
    follow-up.
- **Network outputs** (SRT, RTMP, WebRTC, MoQ): the receiver sees the end of a stream either way.
- **Temp files:** a hard exit can leave one manifest `.tmp` per playlist and one open segment
  `.tmp`. No manifest lists them, and they are bounded per exit. Startup clean-up of stale
  temps is a separate change.

## Restart rate

- Before this change, a persistent fault cycled every 15 to 47 s; it can now cycle every few
  seconds.
- With `Restart=always`, `RestartSec=2s` and systemd's default start limit (5 starts in 10 s),
  systemd could stop the unit if the engine fails within about 2 s of every start.
- The faults measured on #309 came 3 to 150 min apart, so this is not a present risk.
- The recommended supervisor settings (a finite start limit sized to the new cadence,
  `Restart=always`, an `OnFailure=` alert) and the restart counter to watch are in
  [building §4.1](../operations/building.md#41-running-under-a-supervisor-exit-and-restart).

## Invariant #1

The watchdog thread never touches the clock, and nothing on the clock path waits for it. The
change shortens dead output after a fault; it does not change the tick path.

## Tests

- **Unit:** the watchdog fires once at the deadline with the right code, does nothing when the
  process exits first, and keeps the first deadline when armed twice.
- **Chaos, mandatory** (`scripts/chaos-bounded-exit.sh`, real binary): a `_chaos-test-seams` build
  stalls the bake consumer once for 3 s (about 90 ticks, far past the 8-tick envelope, so the run
  must fail "fell N ticks behind"), and a teardown seam holds source teardown for 20 s. For every
  run it requires:
  - the fatal line, then exit code 1 (bounds below);
  - the watchdog's armed line and its hard-exit line (the held teardown cannot finish in time on
    its own);
  - a manifest that parses, has `#EXT-X-ENDLIST` and lists only complete segments;
  - `stage="egress-joined"` logged before the held source teardown begins;
  - the exit-time Running persist written (`active.toml`; the test config runs the control
    plane).

  The same for SIGTERM (sent once the pipeline runs and the process is alive), with exit code 0.
  The `stopwedge` mode sends SIGTERM while the consumer is stalled (an output that cannot
  finalise during a stop). It requires exit code 1 (the bound runs from the stop decision; the failure only changes the code).

  The `falterstop` mode makes the hot queue refuse one tick, exactly as a full queue does (a
  deterministic seam, `MULTIVIEW_CHAOS_SHED_AT`), then sends SIGTERM. It requires exit code 1,
  because the run faltered. (An earlier form stalled the consumer for 200 ms. On a fast host
  that shed nothing, so the run correctly exited 0, and the test failed, #350.)

  Every run asserts:
  - the watchdog's longest wait is at most 20 ms (its own logic, independent of the host);
  - its decision → fire time is 2000 ms plus at most its worst single-wait lateness plus
    5 ms (one 1 ms step and ms rounding);
  - the worst single-wait lateness is within the host bound: 50 ms by default, 200 ms in
    the macOS CI job (`CHAOS_MAX_WAKE_LATE_MS`; 121–156 ms seen there over 80 runs);
  - the process is gone within 550 ms of the fire, as the observer sees it. One helper
    process measures on one monotonic clock: it sends the signal (or, for a fatal, sees the
    fatal line) and polls at 1 ms. The first version used separate clock reads, a wall-clock
    log timestamp and 20 ms shell polls; that observation error alone added up to 0.5 s on
    a loaded host.

  On the Apple-silicon host:
  - 12 runs idle and 40 runs with 28 busy CPU loops, 0 failures;
  - decision → fire 2000–2009 ms in every run, with or without load (one wait was at most
    11 ms late; the longest wait 20 ms);
  - decision → process gone 2.00–2.03 s, idle or loaded. (Earlier series, before the
    bounded waits and the notice move: fire 2000–2011 ms, gone 2.01–2.08 s.)

  CI (macOS job) runs 10 × each mode. One green CI series (40 runs): fire 2001–2141 ms, worst
  single wait 121–151 ms late, gone 2.01–2.16 s. A second (c3ecda44): fire 2000–2133 ms, worst
  single wait 126–156 ms late, longest wait 20 ms.
- **C exit handlers (#1031):** every run preloads a small library whose exit handler sleeps 5 s.
  With `process::exit` such a run ends in `SIGKILL`; it must end with the expected exit code.
- The `cleanstop` mode sends SIGTERM with nothing held. The run must return by itself inside the
  bound, with exit code 0.
- The script also proves that the watchdog ended the process:
  - no normal-return stage (`run-tenants`) is logged;
  - the exit code equals the code in the watchdog's line;
  - every wait is bounded, and a run that does not exit is killed and fails.
- **Negative control:** with `enable()` removed, the same runs exit after 40 s and fail.
- **Release guard:** the `_chaos-test-seams` feature is in the `*test-seam*` family, so the
  release-feature guard keeps it out of every shipped preset.

## Not in scope

- Moving the output clock to its own thread (front-door lane #287).
- The cause of the falls themselves (PR 223, PR 237 and the WHEP lead on #309).
