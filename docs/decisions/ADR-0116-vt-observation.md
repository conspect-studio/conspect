# ADR-0116 — Observe the selected VT; review a captured proxy before load

Status: Proposed · [#806](https://github.com/conspect-studio/conspect/issues/806) · extends [ADR-0100](ADR-0100.md)

## Decision and plan

1. Measure decoded repeats and timing before changing speed. Separate radar step durations from the broadcast cadence. A new studio draft uses 200 ms rather than 600 ms. Preserve server/config defaults and saved schedules. Do not modify the output clock.
2. Drive a single selected deck from its actual player input and committed-generation status. A program tally is not inferred from playback. The video owner observes state without locks or allocation; management reads, never commands, through this observation. See the [design and chaos cases](../architecture/vt-transport-telemetry.md).
3. Split browser capture from VT adoption. Keep at most 24 sampled JPEGs per manual job and at most eight job previews across the service, not a second playable master. Produce them from existing screenshots in an isolated blank target. Do not collect scheduled preview images. Issue a load only for the reviewed job; bind schedule intent to the exact load result. The management UI is not a durable scheduler transaction: leaving the application before native acknowledgement requires a schedule check on return.
4. Require visual and cross-vendor code review, native held-seek and blocked-clock tests, release checks and a serialized deployment. Verify the selected input, adoption generation and clip duration against the actual VT on the test host.

### Amendment: native pacing (#811)

The live playhead measured 22.19 fps for a 30000/1001 recording. A relative delay after each decode adds processing time to every frame. Use the running output origin and the next rational release boundary instead, with an interruptible one-period cap and no queued catch-up. This is ingest scheduling only; the output clock and frame stamp policy do not change. Verify the frame advance over a real wall-clock interval, not just the encoded file length.

## Alternatives and consequences

Per-deck permanent video subscriptions consume scarce preview slots. Inferring timing from a recent capture risks mislabelling another loaded clip. Downloading the full lossless file for every review shifts large, unsupported decode work to clients. Retaining proxy files indefinitely would need new disk accounting. Instead a proxy may be absent after eviction, restart or conversion failure; refuse unreviewed delivery and record again. The map is an offline positioning aid, not a second authenticated Windy session.

## Recovery

The recording manifest extension is optional. There is no new required boot setting or journal format. Verify old and new readers on disposable manifests; restart recovery must preserve authorized latest-good metadata. If frame monotonicity, clock isolation, source continuity or authorization fails, restore the previous binary, UI and exact saved configuration as a unit per the [deployment and rollback procedure](../runbooks/production-deploy-and-rollback.md). Do not overwrite the working five-minute refresh with a stale draft.
