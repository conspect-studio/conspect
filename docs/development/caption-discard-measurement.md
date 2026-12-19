# Measuring WebVTT reader discards (#528)

For one source and one uninterrupted engine run, select the structured warning
`caption cues discarded by bounded reader window`. Sum `dropped`, **not** the
number of warnings. Divide by observed minutes for discarded cue occurrences
per minute. Use the same time window for the reason fields below. Each warning
contains interval deltas, not cumulative totals. The reader coalesces for five
seconds and reports any remainder (`final_interval=true`) when it exits. A
quiet or stalled reader can hold an unreported remainder until its next cue,
flush or exit. A partial log window can therefore include earlier occurrences
or miss later ones. Record restarts and observation boundaries.

| Field | What the reader observed |
| --- | --- |
| `stale_epoch` | Older discontinuity, or picture already at/past the earliest possible segment end |
| `clock_timeout` | A safe mapping was not established within the wait budget |
| `invalid_mapping` | Projected cue could not be constructed; formerly silent |
| `oversized` | Individual payload exceeds the pending byte budget |
| `too_far` | Start more than 120 seconds ahead of the displayed picture |
| `expired_on_arrival` | End at or before the picture when offered to the queue |
| `evicted` | Count or byte pressure removed the farthest-future cue |
| `expired_in_queue` | End reached before publication from the pending queue |

Counts cover parsed cues, not failed segment fetches, parse failures, or
intentional cancellation. HLS segments may carry the same cue more than once.
An expired occurrence does not establish a missing line. Compare the expected
unique cue windows against output covering the same picture times before
attributing viewer loss. Avoid sharing subtitle text, URLs or headers.

The deterministic `thirty_minutes_of_repeated_expired_cues_do_not_imply_missing_lines`
test feeds 1,800 one-second windows and 89 deliberately repeated expired cues.
Every window is present at the selected picture despite those 89 discards.
This is a synthetic control, **not** a provider or device measurement.
