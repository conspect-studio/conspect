//! Temporary, generation-bound formatted output → routed cell return.
use super::{
    LayoutRef, OutputRouter, OutputRoutingHandle, PictureBus, RoutingSnapshot, SourceGrant,
    WorkSlot,
};
use crate::routing_aux::FormattedCell;
use multiview_compositor::pipeline::history::PictureFormat;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Weak,
};

/// Off-clock request. Indices refer to the caller's reviewed run snapshot.
pub struct FormattedReturn<'a> {
    /// Output carrying the fixed source.
    pub upstream: usize,
    /// Authorized direct input ID.
    pub source: &'a str,
    /// Sole output carrying the destination wall.
    pub destination: usize,
    /// Authorized routed layout instance ID.
    pub layout: &'a str,
    /// Named empty cell.
    pub cell: &'a str,
    /// Reviewed pre-encode format.
    pub format: PictureFormat,
    /// Positive delay in output ticks.
    pub delay: u16,
    /// Maximum physical history bytes.
    pub budget: usize,
    /// Authorized submission and display ticks.
    pub window: std::ops::Range<u64>,
}

/// Keep on the control side until revocation, expiry or rejection.
#[must_use]
pub struct ReturnLease {
    _grant: SourceGrant,
    _cell: Arc<FormattedCell>,
    applied: Arc<AtomicU64>,
}

impl ReturnLease {
    /// Tick at which the router accepted the swap, not a pixel acknowledgment.
    #[must_use]
    pub fn applied_tick(&self) -> Option<u64> {
        self.applied.load(Ordering::Acquire).checked_sub(2)
    }
    /// The reviewed generation or its lease was not current at the boundary.
    #[must_use]
    pub fn rejected(&self) -> bool {
        self.applied.load(Ordering::Acquire) == 1
    }
}

pub(super) struct Command {
    request: LayoutRef,
    slot: WorkSlot,
    target: usize,
    upstream: usize,
    source: String,
    applied: Weak<AtomicU64>,
    body: Weak<crate::aux_layout::RoutedLayout>,
    since: u64,
    destination_since: u64,
    worker: Weak<super::FormattedMeter>,
    last_start: u64,
}

impl OutputRoutingHandle {
    /// Caller must authorize all named objects and destinations before use.
    /// The returned lease means queued only; the clock checks the generation.
    #[must_use]
    pub fn try_formatted_return(
        &self,
        reviewed: &RoutingSnapshot,
        r: FormattedReturn<'_>,
    ) -> Option<ReturnLease> {
        let dest = reviewed.outputs.get(r.destination)?;
        let body = &dest.cells.layout.as_ref()?.0;
        if body.id != r.layout || dest.pending.is_some() || r.upstream == r.destination {
            return None;
        }
        let tap = &reviewed.outputs.get(r.upstream)?.formatted;
        let first = r.window.start;
        let last_start = r.window.end.checked_sub(u64::from(r.delay))?;
        let (reader, grant) =
            tap.subscribe_source_delay(r.format, r.delay, r.budget, r.source, r.window)?;
        let (request, cell) = LayoutRef::new(Arc::new((**body).clone()))
            .with_formatted_cell(r.cell, reader, first)?;
        let applied = Arc::new(AtomicU64::new(0));
        self.returns
            .try_send(Command {
                request,
                body: Arc::downgrade(body),
                since: reviewed.outputs.get(r.upstream)?.since_tick,
                destination_since: dest.since_tick,
                worker: tap.0.clone(),
                slot: dest.work_slot.clone(),
                target: r.destination,
                upstream: r.upstream,
                source: r.source.into(),
                applied: Arc::downgrade(&applied),
                last_start,
            })
            .ok()?;
        Some(ReturnLease {
            _grant: grant,
            _cell: cell,
            applied,
        })
    }
}

impl OutputRouter {
    pub(super) fn drain_return(&mut self, tick: u64) {
        let Ok(cmd) = self.returns.try_recv() else {
            return;
        };
        let Some(status) = cmd.applied.upgrade() else {
            return;
        };
        let result = self.apply_return(&cmd, tick).unwrap_or(1);
        status.store(result, Ordering::Release);
    }

    fn apply_return(&mut self, cmd: &Command, tick: u64) -> Option<u64> {
        let success = tick.checked_add(2)?;
        let source = self.outputs.get(cmd.upstream)?;
        let target = self.outputs.get(cmd.target)?;
        let PictureBus::Layout(wall) = &target.bus else {
            return None;
        };
        let feed = self.feeds.get(&(target.bus.clone(), None))?;
        let tap = self.base_formatted.get(source.key).or_else(|| {
            self.dynamic
                .iter()
                .find(|d| d.key == source.key && d.bus == source.bus)
                .map(|d| &d.formatted)
        })?;
        if tick + 1 >= cmd.last_start
            || !cmd.worker.ptr_eq(&tap.0)
            || cmd.worker.strong_count() == 0
            || self.pass.on_key(cmd.upstream, source.key)
            || target.since != cmd.destination_since
            || source.since != cmd.since
            || !matches!(&source.bus,PictureBus::Source(id) if id==&cmd.source)
            || target.pending.is_some()
            || target.reformat.is_some()
            || !cmd.body.ptr_eq(&Arc::downgrade(&wall.body))
            || !cmd.slot.0.ptr_eq(&Arc::downgrade(&feed.slot))
            || self.outputs.iter().enumerate().any(|(i, o)| {
                i != cmd.target
                    && (o.bus == target.bus
                        || o.pending.as_ref().and_then(|p| p.take.bus.as_ref())
                            == Some(&target.bus))
            })
        {
            return None;
        }
        cmd.request.activate_return(tick + 1)?;
        self.refresh_layout_body(&cmd.request, tick)
            .then_some(success)
    }
}
