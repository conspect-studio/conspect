# Visual routing — armed operator session (R3 design note)

First deliverable: an operator watches selected inputs for a sustained literal English phrase and promotes the matching input in a named layout or selects it on an M/E bus. This is not an engine task. The operator explicitly arms a browser tab. No unattended restart, default Program selection, or automatic rollback that could undo a manual take. A banner can be forged by a source. Use trusted feeds only and observe before arming.

## Isolation and evidence

The authorised JPEG preview already renews short source demand. Use one outstanding sample at a time, a bounded watch list and one local OCR worker; never enqueue missed polls. No work on the tick thread, no raw media upload, no frame history. The existing preview latch returns the selected picture and its media timestamp from the same snapshot. A held frame is still visible to people but cannot count for automation. Providers without evidence fail closed. Retain the same single latch and prune behaviour as the existing preview. No new producer locks, channels or changes to output stamping.

Require positive samples across both the local monotonic interval and increasing frame timestamps. A miss, stall, request failure, discontinuity or excessive gap interrupts qualification. A sustained banner fires only once. Require sustained absence before rearming. Cancel on page exit or credential change. A dispatched write cannot be recalled. An uncertain or refused write stops the rule; inspect the destination before restarting.

## Actions

Use existing authenticated, per-object control routes only. Change layout bindings in one conditional replacement; move rather than duplicate, retain geometry and drop the last binding only for a new source in a full layout. Never retry over another edit. Mixer selection is a separate action, not a paired transaction. Preview is safer than Program. The operator remains responsible for the destination and verifying the on-air result.

## Failure checks

Soak a producer with intermittent frame loss and repeated preview reads. Check timestamp and picture identity, no stale eligibility and bounded retention. Test OCR faults, mixed sources, slow samples, latch/rearm, abort, stale layout versions and mixer refusal. Verify the running system with rules off after deployment; never test a live take without a designated test destination.
