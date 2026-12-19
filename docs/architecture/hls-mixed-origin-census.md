# HLS mixed-origin census (#777 / #768)

Run `MULTIVIEW_HLS_CENSUS=1 cargo test --locked -p multiview-cli --features ffmpeg --lib mixed_origin_continuity -- --nocapture --test-threads=1`.
Without the switch this remains a regular two-round test with a 4 MiB largest
segment. The census runs five rounds with a 64 MiB segment. In each round,
start 16 private fetchers against separate IPv6 loopback origins, four honoring
ranges and twelve returning 200 to a range probe. One serial origin sleeps
50 ms per segment. Delay reading the largest response by 250 ms after headers.
Check every byte and the discontinuity before the third segment on every
rail. Require all shared fetcher states to release before the next round.

## Paired observation, Linux build001, Rust 1.99.1

Same test source, dependencies, test profile (unoptimized, debug info and
incremental off), host and options. Only the fetch implementation was varied:
`43d7b4c9` before admission, `5dc5ce114` after pooling, then this change.
Run the test binary directly for process metrics, excluding Cargo. Values are
one five-round process per column, not a throughput or significance claim.

| Observed | Before | Pooled | Tuned |
|---|---:|---:|---:|
| Peak sampled RSS KiB | 305832 | 197616 | 196628 |
| Peak sampled PSS KiB | 300955 | 192804 | 191881 |
| Peak threads / runnable / FDs | 120 / 22 / 72 | 123 / 17 / 64 | 122 / 14 / 77 |
| Process CPU core-seconds | 9.03 | 10.14 | 8.15 |
| Sampled loopback worker CPU ms, lower bound | 184 | 176 | 161 |
| Wall seconds | 5.83 | 6.89 | 5.89 |
| Median of round startup p50s, ms | 18.1 | 20.0 | 14.4 |
| Worst first-publication latency, ms | 236 | 428 | 185 |
| Media GETs / round | 108 | 108 | 108 |
| Origin and delivered payload bytes each / round | 69533696 | 69533696 | 69533696 |
| Exact segments / discontinuities, five rounds | 240 / 80 | 240 / 80 | 240 / 80 |

Startup spans private launch through first window availability, not viewer
playout. Each round adds 16 origin playlist requests. CPU uses child user +
system time. Sample `/proc/PID/{smaps_rollup,fd,task}` with a 5 ms pause
between passes. Count R-state tasks; sum last observed `schedstat` execution
nanoseconds by TID for `multiview-hls-c` and `multiview-hls-sr` thread name
prefixes. Short-lived connection workers can be missed; aggregate process
metrics include test origins, clients and byte verification. Sample counts
639 / 647 / 510. No claim of lower FD or thread peak.

The intermediate latency regression prompted two adjustments. Bulk-initialize
the fallibly reserved tail instead of a per-byte debug resize (bulk alone:
290 ms worst startup). Poll every 20 ms rather than 200 ms only when holding
a wait ticket: a different coordinator releasing a lane does not wake this
one. This trades extra polls under contention for lower handoff delay.

No decoder or output clock participates. Allocation counts, true aggregate
payload high water, exact loopback CPU, disk traffic, GPU, tick latency,
frame freshness/gaps, A/V skew and cue loss are unknown. These synthetic
bytes do not establish production quality, host density or a latency bound.
