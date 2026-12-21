# On-demand source HLS (#541): isolation contract

R3 design before activation. This first slice supplies a non-consuming audio tap,
a session clock and a hardware budget. It opens **no** encoder or delivery route.
The following lifecycle is the integration contract, not a claim of deployment.

## Publication and lifetime

A saved upstream URL permission does not authorize new delivery. Require explicit
on-demand publication in accepted intent, globally enabled and authorized per
source. No broad migration of old entries, no implicit publication of new sources
and no upstream URL fallback. Check on every request and again after any wait;
return indistinguishable 404s on refusal. Only a playlist GET starts work. Share
one worker per published source generation across viewers, not one per client.
Segments and HEAD never create sessions. Use private run directories outside
any output mount, unique immutable segment names, bounded retained bytes and
atomic playlist updates. Never clear arbitrary preexisting directories.

Default ceiling two workers; return 503 with Retry-After rather than queue.
Acquire the current run's `session_lease` for the worker so lazy ingest wakes
without a Program placement. Limit first-playlist wait to eight seconds and
idle lifetime to sixty seconds. Cancel on unpublish, generation change, shutdown
or watchdog expiry. Stop serving immediately; a stuck worker continues counting
against all worker and hardware caps until it exits. No unbounded retries,
file accumulation, per-request threads or permanent per-source tombstones.

## Clock and media

Invariant #7 still holds: no re-encoding the Program canvas or individual cells.
A distinct published source rendition uses the existing ingest, not a duplicate
decoder. Sample immutable tile snapshots (never advance `read_at` pruning) and
copy PCM at an independent absolute frame offset, not via the Program `read`
cursor. Missing spans are silence; after eviction or discontinuity re-anchor the
session only. A second reader must not advance, unblock, reset or consume any
part of Program's cushion. `latest_pcm` is a latest-window API, not this exact
span operation. Use at most one audio tick per copy, never a viewer-sized request.

Each worker owns its monotonic origin. Tick n is due at floor(n × 1e9 / fps)
nanoseconds. Only 24/25/30 fps; each tick is an integral 48 kHz audio budget.
Stamp video and audio from the same session tick, not input timestamps. Drop
long backlogs to the newest due tick and advance the audio position by skipped
ticks. Pace publication, never flush segments in a catch-up burst. Use fixed
closed GOP boundaries and mark actual discontinuities.

## Reserve and failure tests

Before hardware open, charge measured host usage (when available), local
holdings, planned Program use, one new session and the configured reserve.
This may double count local use but preserves room while opens are pending.
Serialize local admission, count pending opens, fail closed on arithmetic
overflow. External driver measurements are snapshots, not a host-wide lock.
A lease belongs to the actual worker through encoder destruction. No hardware
claim when disabled or full; use an explicitly supported software codec or
report unavailable. No change to default licensing or startup requirements.

No Program callback can reach admission, delivery, network, filesystem or a
worker lock (#1, #10). Verify cursor independence under concurrent repeated
reads, exact boundary/late ticks and competing hardware claims now. Before
activation also exercise wedged and failed workers under admission pressure,
TTL churn and lease cleanup, gate revocation during startup, isolation from
output mounts, real encoded playback, continuous Program ticks and bounded
retention. Thread isolation does not contain a native crash or guarantee host
CPU/GPU headroom; measure contention separately on qualified hardware.


## Native daemon activation and retirement

In a native FFmpeg pipeline run with a boot model, choose **Encode on demand**
for an IPTV source and enable the playlist. This is a Class-1 publication edit:
the first anonymous playlist GET can wake ingest and start a public rendition;
no encoder is started just by saving. No call to Program is involved. Remove the
entry or disable IPTV to revoke. A direct URL grant never opens this route.
The same manager serves the control listener and the gated TLS site. A software
run, a conflicting `source` output mount, or an unverifiable or overlapping HLS
output directory leaves local source delivery unavailable. Create the public
output directory separately from the boot file's `.multiview` state directory
before startup. Private session trees belong to one run; a hard crash can leave
an orphan for operator inspection. Startup never sweeps previous trees.

The gate uses the accepted IPTV singleton version, not wall time or a cached
allow-list. The native hub intentionally reuses last-good pixels across live
edits. Therefore only the original non-alias catalogue entries with matching
store identity, media and accepted source version qualify. New or edited sources
(including a same-id re-catalogue) require a controlled restart for this delivery
path; Program and preview retain their existing live-edit policies. Replacing or
deleting media retires its inherited local entry in the durable transaction.
Explicitly publish the new definition before expecting playback. No restart is
triggered automatically. Any IPTV document version change can retire sessions,
even for an unaffected entry. A worker losing authorization cannot serve retired
segments; previously downloaded media cannot be recalled.
