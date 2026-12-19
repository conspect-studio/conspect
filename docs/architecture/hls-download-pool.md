# Reusing HLS segment workers (#777)

Replace spawn-per-segment, not the separate range, playlist or socket paths.
The existing coordinator remains the owner of retry, order and publication.
No output or media-clock work is scheduled here.

* Keep `DownloadSlot` through ordered handoff. Serialize admission only long
  enough to give each waiting coordinator a turn. Under saturation remember
  at most 128 weak tickets, one per coordinator. With N free slots, the first
  N waiters are eligible in any order. A successful caller rejoins at the
  back on its next request; during normal load all three requests can start.
  Removing a coordinator invalidates its ticket. Expire unrefreshed tickets
  after 500 ms (normal polls at most 200 ms apart) so a slow playlist reload
  cannot hold a turn indefinitely. At capacity callers retry from their own
  existing FIFO. This is bounded priority, not a deadline guarantee.
* Only submitted closures with an owned slot can queue, so at most 32 jobs
  can wait or execute. Grow workers lazily when demand exceeds idle count,
  up to 32. Retire after idle timeout. One lock protects queue, idle count,
  worker count and retirement. No download, key fetch, channel receipt,
  socket I/O or join under it. A failed spawn with no workers refuses the
  job, leaving the coordinator to retry without consuming its segment.
* Exercise FIFO turns and cancellation at saturation, worker reuse, idle
  teardown, queued work, concurrent stalled/healthy jobs, and existing
  loopback prebuffer/ordering. Roll back by reverting this change. Does not
  pool range workers or connections, change origin sharing, or guarantee
  fairness across processes or externally managed libav reads.
