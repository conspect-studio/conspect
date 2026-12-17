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
    /// Per-key authorization captured before reviewing the proposal.
    pub epoch: multiview_control::auth::KeyEpoch,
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
    lifetime: Weak<()>,
}

impl ReturnLease {
    pub(crate) fn close_before_release(&self) -> Option<u64> {
        self.applied
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .err()
            .and_then(|value| value.checked_sub(2))
    }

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

    /// No longer queued or live. Release the lease and its history reader.
    #[must_use]
    pub fn finished(&self) -> bool {
        self.lifetime.strong_count() == 0
    }
}

pub(super) struct Command {
    epoch: multiview_control::auth::KeyEpoch,
    request: LayoutRef,
    slot: WorkSlot,
    target: usize,
    upstream: usize,
    source: String,
    applied: Weak<AtomicU64>,
    original: LayoutRef,
    _lifetime: Arc<()>,
    end: u64,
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
        if !r.epoch.current()
            || body.id != r.layout
            || dest.pending.is_some()
            || r.upstream == r.destination
        {
            return None;
        }
        let tap = &reviewed.outputs.get(r.upstream)?.formatted;
        let first = r.window.start;
        let end = r.window.end;
        let last_start = r.window.end.checked_sub(u64::from(r.delay))?;
        let (mut reader, grant) =
            tap.subscribe_source_delay(r.format, r.delay, r.budget, r.source, r.window)?;
        reader.bind_epoch(r.epoch.clone())?;
        let (request, cell) = LayoutRef::new(Arc::new((**body).clone()))
            .with_formatted_cell(r.cell, reader, first)?;
        let applied = Arc::new(AtomicU64::new(0));
        let owner = Arc::new(());
        let lifetime = Arc::downgrade(&owner);
        self.returns
            .try_send(Command {
                epoch: r.epoch,
                request,
                original: LayoutRef::new(body.clone()),
                _lifetime: owner,
                end,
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
            lifetime,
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
        if self.apply_return(&cmd, tick, &status).is_some() {
            self.active_returns.push(cmd);
        } else {
            let _ = status.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
        }
    }

    // At most one entry per output. No allocation or inbox lock on a
    // continuing lease. Retire before offering the next picture to a worker.
    pub(super) fn retire_returns(&mut self, tick: u64) {
        for i in (0..self.active_returns.len()).rev() {
            let Some(cmd) = self.active_returns.get(i) else {
                continue;
            };
            if tick < cmd.end
                && cmd.applied.strong_count() != 0
                && self.check_return(cmd, &cmd.request).is_some()
            {
                continue;
            }
            let cmd = self.active_returns.swap_remove(i);
            // Even late aux readers holding this body must never resume.
            let _ = cmd.request.activate_return(u64::MAX);
            let key = (PictureBus::Layout(cmd.request.clone()), None);
            if self.feeds.get(&key).is_some_and(|feed| {
                matches!(&feed.bus, PictureBus::Layout(current) if Arc::ptr_eq(&current.body, &cmd.request.body))
            }) {
                self.refresh_layout_body(&cmd.original, tick);
            }
        }
    }

    fn check_return(&self, cmd: &Command, expected: &LayoutRef) -> Option<()> {
        let source = self.outputs.get(cmd.upstream)?;
        let target = self.outputs.get(cmd.target)?;
        let PictureBus::Layout(wall) = &target.bus else {
            return None;
        };
        let tap = self.base_formatted.get(source.key).or_else(|| {
            self.dynamic
                .iter()
                .find(|d| d.key == source.key && d.bus == source.bus)
                .map(|d| &d.formatted)
        })?;
        if !cmd.epoch.current()
            || !cmd.worker.ptr_eq(&tap.0)
            || cmd.worker.strong_count() == 0
            || self.pass.on_key(cmd.upstream, source.key)
            || target.since != cmd.destination_since
            || source.since != cmd.since
            || !matches!(&source.bus,PictureBus::Source(id) if id==&cmd.source)
            || target.pending.is_some()
            || target.reformat.is_some()
            || !Arc::ptr_eq(&expected.body, &wall.body)
            || self.outputs.iter().enumerate().any(|(i, o)| {
                i != cmd.target
                    && (o.bus == target.bus
                        || o.pending.as_ref().and_then(|p| p.take.bus.as_ref())
                            == Some(&target.bus))
            })
        {
            return None;
        }
        Some(())
    }

    fn apply_return(&mut self, cmd: &Command, tick: u64, status: &AtomicU64) -> Option<()> {
        let success = tick.checked_add(2)?;
        self.check_return(cmd, &cmd.original)?;
        let feed = self
            .feeds
            .get(&(PictureBus::Layout(cmd.original.clone()), None))?;
        if tick + 1 >= cmd.last_start
            || !cmd.slot.0.ptr_eq(&Arc::downgrade(&feed.slot))
            || self.active_returns.iter().any(|c| c.target == cmd.target)
        {
            return None;
        }
        cmd.request.activate_return(tick + 1)?;
        self.refresh_layout_if(&cmd.request, tick, || {
            status
                .compare_exchange(0, success, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        })
        .then_some(())
    }
}
