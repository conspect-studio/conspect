# Bitmap burn ownership (#784, R3)

A selected DVB subtitle currently copies a pixel vector twice: when sampling
for a tick and when emitting each Image. The worker may be behind the source
and the store may evict a cue while a list still needs it. Borrowing a store
slice across that boundary is unsafe; holding the store guard until rendering
would tie retention to a consumer.

Freeze validated, tightly packed RGBA as `Arc<[u8]>` on cue construction.
One off-clock conversion may copy pixels but drops spare vector capacity.
Propagate the same allocation through the sampled bitmap, existing bounded
bake handoff, each image and cloned lists. CPU and GPU readers borrow bytes;
this does not remove GPU uploads. No pool, lock, wait, global cache or new
queue. A retained list pins only the bytes it references; the last holder
may free them. Existing per-cue, per-store and handoff bounds still apply;
charge logical bytes even if shared. Keep both #430 burn gates (4096 per
axis, 256 KiB) and refusal counters. Serialize the same RGBA array, not an
identity. Rust callers constructing images must convert their vectors.

Do not cache by source ID. Resolve against the existing store and exact
selected frame generation and nanoseconds on each sampled tick. A held
picture retains its selected time, a skipped sample does not replay missed
short cues, and the next sample evaluates its own half-open window. Do not
change text resolution, slot clocks, close/open rules, retries or output
watermarks. Sharing text between 32 slots and burn requires separate proof
of identical track, projection and selected time; this slice is pixels only.

Falsify by holding a maximum-size bitmap across repeated sampling, wrong
generations, end boundary and store release; verify address identity with
simultaneous owners and exact logical bytes. Exercise repeated Image fan-out,
retained lists, oversize refusal and existing CPU render tests. Report avoided
payload copies separately from vector/map costs, wall time and RSS. Rollback
is a source revert; no stored format migration.
