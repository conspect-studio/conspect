# Issue #1183: CNN USA and ABC AU live continuity

## Observed production symptoms

On 2026-12-27, CNN USA repeatedly replaced audio/video generations three times per five seconds. Its audio placer placed zero frames and skipped decoded audio. The `picture matched to its audio` log showed span 1, delays from 4.4 to 9.9 seconds, and negative waits near two seconds. At 10:08 UTC, CNN and ABC were both ready. Program had zero misses or repeats in a 325-tick window.

ABC AU (`au-abc-news`) had 240,640–242,688 audio frames placed per five seconds, with no late, skipped, or held steps and a median A/V offset near -19 ms. This is evidence that its engine audio placer worked in this sample. It does not establish what caused the operator-reported audible stutter downstream.

## Causal assessment

The deployed engine is v0.1.11 from commit `29a389bd0997a9030020ba15080c6bfdbb333896`. It includes #1136, which drops the oldest queued audio when the picture waits for audio that is absent from a full queue. That fix does not prove that CNN's current generations map to the right audio clock or explain repeated source-generation replacement.

CNN USA uses whole-segment HLS reads, enabled by `MULTIVIEW_HLS_WHOLE_SEGMENT_SOURCES=cnn-usa`. Issue #742 previously measured holds aligned with loopback segment-open gaps. Whole-segment reads were selected experimentally. Do not re-enable or change this setting without a new controlled comparison; the prior symptom is not proof of the cause of this incident.

ABC's engine placement counters do not identify a downstream player, program-bus, or physical-output fault. Its audible symptom remains unlocalized. CNN's zero-placement and repeated generation counts localize the immediate symptom to source ingestion/generation and its audio/video mapping, before Program output. They do not identify why the generations are replaced.

## Safe next evidence

Capture correlated, read-only source and placer logs with timestamps, source generation IDs, the source's ready/failed transitions, segment request start/completion/error data, decoded audio raw timestamps and epochs, and published video anchor generations and timestamps. For ABC, compare the same interval across source placement, Program bus, output and player counters. Do not infer a shared cause from the two symptoms.

No source fix is justified by the currently available evidence. Re-anchoring, changing audio admission, changing HLS read mode, or changing player behavior could alter audio or output cadence without a demonstrated causal path. Preserve the output tick cadence and existing watchdog until a deterministic regression test reproduces the observed failure and proves a bounded correction.
