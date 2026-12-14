# Per-bus cost and continuity evidence

Status: **design and evidence contract; no benchmark results claimed**. This document defines a reproducible evidence lane for issue #798 and its parent #768. It does not claim that current metrics identify all bus costs, distinguish every media class, or prove hardware density.

## Production point

A runtime change for this issue ships only after the reviewed change is merged and the merged commit containing it is deployed on mda001, then passes the live service, UI, health and media checks in the [deploy and rollback runbook](../runbooks/production-deploy-and-rollback.md). With a squash merge, the deployed SHA will differ from the reviewed source commit; record the deployed SHA and verify that it is an ancestor of `main`. A documentation-only change does not alter the running service.

## Existing evidence and limits

`GET /api/v1/metrics/program` exposes Program tick and repeat counts, compose deadline misses, latency histograms, per-output clock counters, and the full-canvas decode gauge. These counters are bounded and sampled outside the output clock. They do not yet provide a complete demand-to-subscriber graph census or per-bus attribution for uploads, copies, allocations, retained bytes, queue age, hold reasons, sample/cue loss, process trees, and device work.

The existing `output_clocks` collection groups output IDs by cadence. It is not equivalent to the media-bus graph: shared outputs may share work, while one logical bus can have multiple workers. Do not sum shared references as unique retained bytes, and do not infer useful media from a valid tick count alone.

The issue's requested CPU/GPU matrix and paired before/after evidence require dedicated, identified hardware. GPU metrics that a backend cannot report must be marked unsupported, not zero. No hardware, release artifact, or production result is asserted by this contract.

## Census contract

Attribute work to bounded, stable dimensions only:

- `stage`: demand, source generation, bus, format, encode, subscriber.
- `bus`: a configured stable bus class and ID; do not use arbitrary labels or source URLs as metric names.
- `format`: normalized video/audio format class and rational cadence.
- `process`: process role and parent relationship; do not expose command lines or credentials.
- `device`: backend class and stable device index, or `unsupported`.

Record cumulative counts for actual opens, skips, uploads, copies, allocations, queue offers/refusals, and stage durations. Record hold reasons and sample/cue loss. Record gauges for queue age and live workers. Report logical retained bytes separately from unique backing allocations. Every gauge and queue must have a documented bound. Count media outcomes as `real`, `repeated`, `slate`, `late`, `shed`, or `lost`; define each transition once and preserve the distinction in reports.

Instrumentation must use bounded, nonblocking atomic updates on clock-adjacent paths. Format, aggregation, and serialization occur off the output clock. The census must have an explicit instrumentation enable/disable control for paired cost tests. Any new clock-side path that can wait or allocate requires redesign before implementation.

## Reproducible experiment

Record the full source commit, build profile and feature set, Rust/toolchain versions, OS/kernel, CPU model/core count, RAM, GPU model/driver, device telemetry tools, media fixtures and hashes, config, warm-up, duration, and exact commands. Store raw output plus a machine-readable summary. Never label an unavailable metric as zero.

For each supported host, run every combination in the Cartesian product `{1, 4, 16, 64}` inputs × `{1, 4, 16}` outputs: all 12 input/output cells. In every cell, run identical keys and distinct keys, CPU-only and available GPU paths, with instrumentation enabled and disabled. Use deterministic synthetic media and known expected stage counts. Preserve the same config, fixtures, quality, output cadence, and functional checks in paired runs.

Measure process-tree CPU time and peak resident memory; allocations when supported; GPU engine utilization, sessions, VRAM and transfer bytes when supported; and per-stage durations, queue ages, logical/unique bytes, and media outcome counts. Capture output PTS/DTS and decoded media continuity. Compare counters to synthetic known counts and independent process/device measurements. Do not substitute aggregate CPU use or `frames == ticks` for useful-media evidence.

Reject a performance result if it reduces quality or functionality, changes exact output time, violates bounded isolation, or hides loss. Publish the config, host identity, raw artifacts, summary, and limitations with every result. Use separate baselines per hardware and software version; do not present a single host as a universal commodity-hardware claim.

## Required safety gates

This instrumentation touches clock-adjacent paths and can affect invariants #1 and #10. Treat its implementation as R3. Before release, provide a design note for the concrete data path, tests for counter correctness and bounded behavior, and chaos/soak evidence for stalled inputs, consumers, and instrumentation export. Verify exact rational output timestamps, frame validity, quality, and functionality in each paired run. Independent cross-vendor review is required. Do not ship if any gate is absent.

## Attempted baseline probe (2026-12-13, not acceptance evidence)

This probe records what the unmodified binary did on the development build host. It is not a commodity-hardware result, a per-bus measurement, or a baseline for comparison.

- Source `1ade3f280`; `cargo build --locked --release -p multiview-cli --features ffmpeg,overlay`; rustc 1.99.1; binary SHA-256 `11910bd343881de35162d6779d0621a80f43b1d0d52263d9cd08a18a2e870f85`.
- Host: shared build container, Intel Xeon Gold 6132, 56 logical CPUs, 251 GiB RAM, kernel 6.12.121+deb13-amd64, FFmpeg 7.1.5, no `/dev/dri` or `/dev/nvidia*`. One-minute load average was 82 to 87 from unrelated work.
- Config per run: N `bars` sources in a square grid, 1280x720 at 30000/1001, one `mpeg2video` HLS output, `multiview run --ticks 150`. `--ticks` uses `BlockForExact`: it blocks for each requested tick and cannot drop frames. Thus `faltered=dropped>0` being false in the report is not continuity evidence; these probes must not be presented as continuity passes. Every source uses the same synthetic pattern.
- One run per row. CPU time and peak RSS are `wait4` values for the single process.

| Inputs | Exit | Wall s | User CPU s | System CPU s | Peak RSS KiB | Program report |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 0 | 5.31 | 22.36 | 1.04 | 312192 | 150 frames, never faltered |
| 4 | 0 | 5.41 | 25.53 | 0.95 | 312120 | 150 frames, never faltered |
| 16 | 0 | 5.64 | 23.12 | 0.84 | 313296 | 150 frames, never faltered |
| 64 | 1 | 27.30 | 38.23 | 1.94 | 334648 | none: `output bake-consumer: encoder consumer failed to stop within bounded teardown` |

The 64-input failure is one observation on an overloaded host. Its cause is not established; reproduce it on an idle host before you treat it as a product defect. CPU time differs between rows, but this single run/configuration cannot separate the effects of host contention from input cardinality. No per-input cost or contribution from either factor follows from this table.

Reproducibility artifacts unavailable: the exact generated config, raw command output, raw `wait4` records, and machine-readable summary were not preserved. They cannot be reconstructed reliably from this narrative, and none are supplied or inferred here. Not measured: 4 or 16 outputs, distinct keys, GPU paths, instrumentation on/off (no census exists), per-bus counters, allocations, retained bytes, queue age, decoded continuity, PTS/DTS, and paired before/after results.

## Current status

The per-bus census is not implemented. The issue's acceptance is not met. There is no matrix run, paired baseline artifact, GPU validation, chaos/soak evidence, release, deployment or live check. Issue #798 remains open until that evidence exists.
