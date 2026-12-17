//! Off-clock, single-use proposals over the exact run reviewed by control.
use crate::output_routing::{
    FormattedReturn, OutputRoutingHandle, OutputRoutingSlot, ReturnLease, RoutingSnapshot,
};
use multiview_compositor::pipeline::history::PictureFormat;
use multiview_control::output_routing::{
    FormattedVideo, LayoutBody, ReturnControl, ReturnOffer, ReturnRequest,
};
use std::sync::{Arc, Weak};

struct Run {
    slot: OutputRoutingSlot,
    handle: Weak<OutputRoutingHandle>,
}

impl Run {
    fn current(&self) -> Option<Arc<OutputRoutingHandle>> {
        let h = self.slot.load()?;
        self.handle.ptr_eq(&Arc::downgrade(&h)).then_some(h)
    }
}

struct Offer {
    landing: [u64; 4],
    run: Run,
    snapshot: Arc<RoutingSnapshot>,
    request: ReturnRequest,
    wall: LayoutBody,
    upstream: usize,
    destination: usize,
    sample: FormattedVideo,
    format: PictureFormat,
    bytes: usize,
    end: u64,
}

struct Lease {
    run: Run,
    lease: ReturnLease,
}

impl ReturnControl for Lease {
    fn close_before_release(&self) -> Option<u64> {
        self.lease.close_before_release()
    }
    fn applied_tick(&self) -> Option<u64> {
        self.lease.applied_tick()
    }
    fn finished(&self) -> bool {
        self.lease.finished() || self.run.current().is_none()
    }
}

impl ReturnOffer for Offer {
    fn landing(&self) -> [u64; 4] {
        self.landing
    }
    fn submission_enabled(&self) -> bool {
        // Experimental: no claim of spare encoder time from geometry alone.
        let now = std::time::Instant::now();
        std::env::var_os("CONSPECT_EXPERIMENTAL_RETURNS").is_some_and(|v| v == "1")
            && self.sample.width <= 1920
            && self.sample.height <= 1080
            && self.request.duration <= 9000
            && [self.upstream, self.destination].iter().all(|&i| {
                self.snapshot
                    .outputs
                    .get(i)
                    .is_some_and(|view| view.formatted.has_headroom(view.since_tick, now))
            })
    }
    fn wall(&self) -> &LayoutBody {
        &self.wall
    }
    fn sample(&self) -> FormattedVideo {
        self.sample
    }
    fn bytes(&self) -> usize {
        self.bytes
    }
    fn end(&self) -> u64 {
        self.end
    }
    fn enqueue(
        self: Box<Self>,
        epoch: multiview_control::auth::KeyEpoch,
    ) -> Option<Box<dyn ReturnControl>> {
        if !epoch.current() {
            return None;
        }
        let h = self.run.current()?;
        let r = &self.request;
        let lease = h.try_formatted_return(
            &self.snapshot,
            FormattedReturn {
                epoch,
                upstream: self.upstream,
                destination: self.destination,
                source: &r.source,
                layout: &r.layout,
                cell: &r.cell,
                format: self.format,
                delay: r.delay,
                budget: self.bytes,
                window: self.sample.tick..self.end,
            },
        )?;
        Some(Box::new(Lease {
            run: self.run,
            lease,
        }))
    }
}

pub(super) fn plan(
    slot: &OutputRoutingSlot,
    request: ReturnRequest,
) -> Option<Box<dyn ReturnOffer>> {
    let h = slot.load()?;
    let upstream = h.index_of(&request.upstream)?;
    let destination = h.index_of(&request.destination)?;
    if upstream == destination
        || !h.outputs().get(destination)?.routable
        || !h.outputs().get(upstream)?.routable
        || request.delay == 0
        || request.duration <= u32::from(request.delay) + 1
        || request.source.is_empty()
        || request.source.starts_with("layout:")
        || request.source.starts_with("bus:")
    {
        return None;
    }
    let snapshot = h.snapshot();
    let src = snapshot.outputs.get(upstream)?;
    let dst = snapshot.outputs.get(destination)?;
    let wall = dst.cells.layout.clone()?;
    let body = &wall.0;
    let index = *body.cell_indices.get(&request.cell)?;
    if body.id != request.layout
        || body.revision == 0
        || body.feedback.is_some()
        || request.cell.is_empty()
        || body.layout.cells.get(index)?.source.is_some()
        || dst.pending.is_some()
        || src.pending.is_some()
        || src.bus.strip_prefix("src:") != Some(request.source.as_str())
        || snapshot.outputs.iter().enumerate().any(|(i, o)| {
            i != destination
                && (o.bus == dst.bus || o.pending.as_ref().is_some_and(|p| p.bus == dst.bus))
        })
    {
        return None;
    }
    let sample = src
        .formatted
        .sample()
        .filter(|s| s.tick >= src.since_tick)?;
    let format = PictureFormat {
        width: sample.width,
        height: sample.height,
        color: h.pictures()?.canvas.color,
        alpha: false,
    };
    let bytes = format
        .bytes()?
        .checked_mul(usize::from(request.delay) + 2)?;
    if bytes > crate::routing_aux::MAX_HISTORY_BYTES {
        return None;
    }
    let end = sample.tick.checked_add(u64::from(request.duration))?;
    Some(Box::new(Offer {
        landing: [
            h.run_id,
            src.since_tick,
            dst.since_tick,
            dst.work_slot.review_generation()?,
        ],
        run: Run {
            slot: slot.clone(),
            handle: Arc::downgrade(&h),
        },
        snapshot,
        request,
        wall,
        upstream,
        destination,
        sample,
        format,
        bytes,
        end,
    }))
}
