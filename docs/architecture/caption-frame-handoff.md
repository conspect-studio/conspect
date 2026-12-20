# One text observation per presented picture (#784, R3)

The clock used to sample native burn text, the baker cloned those lines and
then the slot plan independently re-read a moving cue window at the selected
PTS. Eviction, a late arrival or replacement between reads could make text
on the actual encoded picture disagree with its WebVTT rendition.

Carry a frame-local map by **native source**, including explicit misses, and
an immutable target-to-source routing snapshot. Each source denotes one
selected track and the frame fixes its PTS and generation. Preserve weak
store identity and the #430 projection including truncation. Burn looks up
through the captured route; slots use the source directly. A miss sampled
for burn is final for that frame. The baker borrows text for shaping and
event layout, then moves the observation into the existing per-source slot
plan. A later reader cannot replace the picture's evidence. Independent
sources not sampled for burn keep their original resolver and cursor path.
Sidecars remain burn-only fallbacks. Bitmap ownership is unchanged.

The route snapshot shares names until a registry or route change. No extra
cue history, wait, channel, deadline or unbounded text. At most one bounded
projection per sampled source per existing queue entry, including fan-out.
Slots still own their pending edits and output watermark. Tests exercise 32
slots, eviction and generation replacement, late arrivals and breakaway.
A shed tick repeats the previous baked canvas: its open text holds to the
next sampled boundary; a short cue wholly inside the gap is not replayed.
The existing startup substitution (first available canvas when no prior one
exists) does not backdate subtitle edits. No new tick or cursor is synthesized.
Rollback is a code revert; no stored format changes.
