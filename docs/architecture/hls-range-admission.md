# HLS range admission and assembly (#777)

The range response used to be read under the full 64 MiB segment allowance
for every part. A changed origin could return six whole objects to a single
probe, or silently splice a different interval of the same length. Even valid
parts were buffered separately then copied into a second complete segment.

1. Check status before consuming payload. A 200 for the initial probe is still
   the one-GET fallback. A 206 must have exactly one valid byte interval with
   known bounded total, starting at zero for a probe. Accept shorter prefixes
   when the response names them precisely. Require the planned interval and
   unchanged total for each continuation. Reject short/long bodies; never
   publish partial results. Matching offsets alone cannot detect a same-length
   object replacement without origin validators.
2. Charge the declared segment size before assembly (512 MiB process-wide,
   192 MiB per source throttle, enough for three maximum segments). Under
   pressure the segment lane retains only its prefix and polls within the
   existing stop/deadline budget. Release at handoff or error. Extend the
   probe into one fallibly reserved final buffer. Split the tail
   into disjoint mutable slices before starting scoped workers. Each worker
   reads directly into its own slice and checks EOF. On retry overwrite that
   entire slice. Join every worker before returning or discarding the segment.
3. Limit additional range threads to 96 process-wide and 18 per source
   throttle (three normal six-part downloads). Acquire before
   spawning, release by RAII including on unwind, and run inline on the existing
   segment thread if admission or spawning fails. No permit waits or new
   queues; the other origins retain their existing segment lanes. Report local
   fallback separately from origin throttling. This is network work only;
   do not change the coordinator order, timeline, decrypt boundary or readers.

Exercise malformed and changing 206 responses, range refusal and retries,
parallel byte identity, worker saturation and release. Revert as a unit;
whole-segment source configuration remains available. This stage does not
bound aggregate window, in-flight segment or reader bytes, nor replace the
segment and connection schedulers with a reusable fair host pool.
