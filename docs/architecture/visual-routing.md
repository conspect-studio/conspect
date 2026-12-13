# Visual routing — armed operator session (R3 design note)

First deliverable: an operator watches selected inputs for a sustained literal English phrase and promotes the matching input in a named layout or selects it on an M/E bus. This is not an engine task. The operator explicitly arms a browser tab. No unattended restart, default Program selection, or automatic rollback that could undo a manual take. A banner can be forged by a source. Use trusted feeds only and observe before arming.

## Isolation and evidence

The authorised JPEG preview already renews short source demand. Use one outstanding sample at a time, a bounded watch list and one local OCR worker; never enqueue missed polls. No work on the tick thread, no raw media upload, no frame history. The opt-in `X-Multiview-Observe: 1` input JPEG request returns the latest producer picture and its media timestamp from the same snapshot. This is input evidence, not Program time. An unchanged timestamp is not fresh. A held frame is still visible to people but cannot count for automation. Providers without evidence fail closed. Preview readers release obsolete history only up to the latest emitted Program PTS, never the producer tail or the browser clock. Use original source PTS when available; a live camera transmitting a static banner still counts. The producer may lead delayed Program. Consecutive publications of the same frame handle (including paused VT heartbeats) carry no observation stamp. An upstream freeze re-encoded as distinct frames with advancing timestamps cannot be distinguished from a static live shot. No new producer locks, channels or changes to output stamping.

Require positive samples across both the local monotonic interval and increasing frame timestamps. A miss, stall, request failure, discontinuity or excessive gap interrupts qualification. A sustained banner fires only once. Require sustained absence before rearming. Cancel on page exit or credential change. A dispatched write cannot be recalled. The first OCR worker fault resets pending evidence and restarts the worker once. An uncertain or refused write stops the rule; inspect the destination before restarting.

## Actions

Use existing authenticated, per-object control routes only. Change layout bindings in one conditional replacement; move rather than duplicate, retain geometry and drop the last binding only for a new source in a full layout. Never retry over another edit. Mixer selection is a separate action, not a paired transaction. Preview is safer than Program. The operator remains responsible for the destination and verifying the on-air result.

## Failure checks

Soak a producer with intermittent frame loss and repeated preview reads. Check timestamp and picture identity, no stale eligibility and bounded retention. Test OCR faults, mixed sources, slow samples, latch/rearm, abort, stale layout versions and mixer refusal. Verify the running system with rules off after deployment; never test a live take without a designated test destination.

## Operator check

1. Open **Monitoring → Visual routing** in the supplied same-origin UI. Use a browser with SIMD WebAssembly, OffscreenCanvas and DecompressionStream. Select one to four inputs. Enable one controlling tab only.
2. Set the vertical scan band to surround one English text line. Default: bottom 35%. Choose **Observe only** and check the readback. A 3 s threshold usually needs four or five positive samples. A gap over 1.5 s restarts the count. Reduce input count on slow clients.
3. Stop the observer. Set the stored layout ID (not display name) and the one-based position in the saved cell array, or choose M/E 1 Preview or Program. A numbered mixer requires the source already patched. Nested layout or bus bindings are refused. Confirm **Arm automatic routing**. This is a hot change. All outputs that follow the stored layout can change; the rule does not put an unrelated layout on air.
4. For `NewsOne` cell 1, `[A,B,C]` plus D becomes `[D,A,B]`. Selecting C instead gives `[C,A,B]`. The layout stays that way until another change. A switcher acknowledgement is not proof of a take. Verify the destination. Stop the rule before manual edits. No saved rule or automatic rearm after navigation.
