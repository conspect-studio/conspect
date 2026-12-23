# Audio window pages (#780)

Class R3: the output clock reads this store every tick (invariants #1, #10).

## Problem

`AudioStore` hands the reader an immutable snapshot of its whole window. Every
`publish`, `publish_samples` and `publish_at` built that snapshot as one new
buffer and copied the old window into it. A live timeline store keeps up to 30 s
of stereo PCM, about 11.5 MB, and its placer runs every 50 ms. So 50 ms of new
audio cost a copy of 30 s.

## Design

The window is a table of pages. A page holds 2,048 frames and starts at a
multiple of 2,048 on the absolute frame axis.

- **Publish.** The writer copies the table, then replaces only the pages the new
  samples touch. A page in a published snapshot is never changed: the writer
  copies it, or builds it straight from the samples when they fill it. All other
  pages are shared with the previous snapshot.
- **Holes.** A page nobody wrote is absent and reads as silence. A frame nobody
  wrote in a present page is zero.
- **Eviction.** Unchanged: the oldest frames beyond the capacity go first, to the
  frame. A page leaves the table when its last frame is evicted. Frames below the
  window's base can stay in the first page, but no read returns them.
- **Coverage.** The list of published spans is unchanged.
- **Replace.** `publish_window` keeps its one flat buffer from the pool, because
  it writes the whole window every time. The first placement after it copies that
  window into pages once.

## Bounds

- A publish copies the new samples, at most two partly filled pages (16 KiB each
  in stereo), and one pointer per page (704 for 30 s).
- A window holds at most `capacity / 2048 + 2` pages.
- A reader that stalls keeps one snapshot. It can hold at most one window of
  pages, and shares those the writer has not replaced. Before, it always held a
  full separate copy. Nothing waits for it.
- Pages are freed by the last snapshot that uses them. There is no reclamation
  step and no lease to expire.

## The output clock

`read` loads one snapshot and copies its span, as before, now in runs of at most
one page. It takes no lock and does not wait. If the reader drops the last
reference to a snapshot, it frees the page table and any page no other snapshot
uses. Before, it freed the whole window buffer.

## Verification

- A test model keeps the old single-buffer rules. Random sequences of append,
  placement (late, overlapping, far ahead), replace and seek must give the same
  samples, coverage, bounds and cursor in both.
- A page-identity test shows that a publish into a full 30 s window replaces only
  the touched pages.
- A chaos test holds snapshots while the writer runs on. Held snapshots do not
  change, and the number of live pages stays bounded.

## Measured cost

`cargo run --release -p multiview-audio --example window_cost`, run on one core
of a shared build host with the old and the new store. Optimised build, second of
two runs, 1,024 frames per publish, microseconds. Placement is 30,001 frames
behind the live edge. A read is 1,600 frames.

| Channels | Window | Append, old | Append, new | Place, old | Place, new | Read, old | Read, new |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 2 | 1 s | 23.3 | 1.3 | 22.5 | 1.7 | 0.3 | 0.3 |
| 2 | 5 s | 225.1 | 2.7 | 225.1 | 2.8 | 0.3 | 0.4 |
| 2 | 10 s | 466.5 | 4.2 | 448.8 | 4.3 | 0.3 | 0.4 |
| 2 | 30 s | 3,244.0 | 10.6 | 3,483.2 | 9.8 | 0.3 | 0.4 |
| 6 | 1 s | 122.9 | 3.7 | 129.0 | 3.6 | 3.5 | 1.7 |
| 6 | 5 s | 824.4 | 5.0 | 795.7 | 4.9 | 3.3 | 1.7 |
| 6 | 10 s | 3,019.5 | 7.8 | 3,529.7 | 6.3 | 3.5 | 1.7 |
| 6 | 30 s | 23,529.0 | 14.7 | 13,245.7 | 10.6 | 3.5 | 1.7 |

Samples written do not depend on the window length: at most two pages for 48 or
1,024 frames and three for 2,400, at 1, 5, 10 and 30 s. The new time still grows
a little with the window, because every publish copies the page table. This is a
cost measurement of the store alone, not of a running engine.

## Rollback

Revert the change. The format of the audio, the public API and the configuration
are the same.
