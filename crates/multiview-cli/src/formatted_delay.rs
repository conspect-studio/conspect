//! Optional worker-local, positive-delay pre-encode bus. No async FIFO:
//! the producer stamps submissions and readers ask for an exact past tick.
use super::{
    BakedTick, FormattedMeter, FormattedTap, InboxState, OutputRouter, OutputRoutingHandle,
    PictureBudget, RoutingSnapshot, SwapCell,
};
use multiview_compositor::pipeline::{
    history::{HistoryWork, PictureFormat, PicturePool},
    Nv12Image,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, Weak,
};

/// Weak back-references avoid retaining the router through a snapshot. A
/// worker can stay alive on another output after this output has moved.
#[derive(Clone, Debug)]
pub(super) struct Landing {
    routes: Weak<SwapCell<Arc<RoutingSnapshot>>>,
    edits: Weak<Mutex<InboxState>>,
    domain: Arc<PictureBudget>,
    output: usize,
    since: u64,
    // Layout id, revision and take tick can all survive a body swap. Keep
    // allocation identity without retaining the layout's live resources.
    body: Weak<crate::aux_layout::RoutedLayout>,
    start: Option<Arc<std::sync::atomic::AtomicU64>>,
}

impl Landing {
    pub(super) fn new(router: &OutputRouter, output: usize, since: u64) -> Self {
        Self {
            routes: Arc::downgrade(&router.snapshot),
            edits: Arc::downgrade(&router.layout_changes),
            domain: router.formatted_history.clone(),
            output,
            since,
            start: router.outputs.get(output).and_then(|o| {
                if !matches!(o.bus, crate::routing_aux::PictureBus::Layout(_)) {
                    return None;
                }
                router
                    .dynamic
                    .iter()
                    .find(|d| d.key == o.key)
                    .and_then(|d| d.layout_start.clone())
            }),
            body: match router.outputs.get(output).map(|o| &o.bus) {
                Some(crate::routing_aux::PictureBus::Layout(layout)) => {
                    Arc::downgrade(&layout.body)
                }
                _ => Weak::new(),
            },
        }
    }

    pub(super) fn current(&self, worker: &Weak<FormattedMeter>) -> Option<Arc<RoutingSnapshot>> {
        let routes = self.routes.upgrade()?.load();
        let view = routes.outputs.get(self.output)?;
        (view.since_tick == self.since
            && view.formatted.0.ptr_eq(worker)
            && self.start.as_ref().map(Arc::as_ptr)
                == view.formatted.1.as_ref()?.start.as_ref().map(Arc::as_ptr)
            && self.body.ptr_eq(&view.formatted.1.as_ref()?.body))
        .then_some(routes)
    }

    pub(super) fn accepts(
        &self,
        worker: &Weak<FormattedMeter>,
        tick: u64,
    ) -> Option<Arc<RoutingSnapshot>> {
        if tick < self.since {
            return None;
        }
        if let Some(start) = &self.start {
            let first = start.load(Ordering::Acquire);
            if first == u64::MAX || tick < first {
                return None;
            }
        }
        self.current(worker)
    }

    fn check(&self, worker: &Weak<FormattedMeter>, extra: usize) -> Option<()> {
        let edits = self.edits.upgrade()?;
        let inbox = edits.try_lock().ok()?;
        let routes = self.current(worker)?;
        OutputRoutingHandle::history_peak_fits(&inbox, &routes, &[], true, &self.domain, extra)
            .then_some(())
    }
}

#[derive(Default, Debug)]
pub(super) struct Publisher {
    active: AtomicBool,
    current: Mutex<Weak<History>>,
}

struct History {
    body: Weak<crate::aux_layout::RoutedLayout>,
    format: PictureFormat,
    delay: u16,
    bytes: usize,
    pool: Mutex<PicturePool>,
    slots: Vec<Mutex<Option<BakedTick>>>,
}

impl History {
    fn slot(&self, tick: u64) -> Option<&Mutex<Option<BakedTick>>> {
        let index = tick % (u64::from(self.delay) + 1);
        self.slots.get(usize::try_from(index).ok()?)
    }

    fn commit(&self, item: &BakedTick) -> Option<()> {
        let mut pool = self.pool.try_lock().ok()?;
        let mut slot = self.slot(item.tick)?.try_lock().ok()?;
        // This slot is d+1 ticks old, not the reader's d-tick sample.
        // Release it before choosing a writable picture so one indefinitely
        // held older publication can consume the spare without causing gaps.
        // A busy slot skips even the copy; readers only ever try_lock.
        *slot = None;
        *slot = pool.commit(&item.canvas).map(|canvas| BakedTick {
            tick: item.tick,
            canvas,
        });
        Some(())
    }
}

impl Publisher {
    pub(super) fn offer(&self, item: &BakedTick) {
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        let Ok(current) = self.current.try_lock() else {
            return;
        };
        let Some(history) = current.upgrade() else {
            self.active.store(false, Ordering::Release);
            return;
        };
        drop(current);
        let _ = history.commit(item);
    }
}

/// Control-side lifetime for one direct-source subscription. Intentionally
/// not cloneable: no reader, even during an in-flight sample, owns the grant.
#[must_use]
pub struct SourceGrant {
    _owner: Arc<()>,
}

#[derive(Clone)]
struct SourceWindow {
    epoch: Option<multiview_control::auth::KeyEpoch>,
    owner: Weak<()>,
    source: Arc<str>,
    ticks: std::ops::Range<u64>,
}

impl SourceWindow {
    fn allows(&self, landing: &Landing, routes: &RoutingSnapshot) -> bool {
        self.owner.strong_count() != 0
            && self
                .epoch
                .as_ref()
                .is_none_or(multiview_control::auth::KeyEpoch::current)
            && routes
                .outputs
                .get(landing.output)
                .is_some_and(|view| view.bus.strip_prefix("src:") == Some(&*self.source))
    }
}

/// Shared detached history of one specific encoder worker. The caller must
/// separately fence output ownership and route changes before using a sample.
#[derive(Clone)]
pub struct FormattedDelay {
    guard: Option<SourceWindow>,
    worker: Weak<FormattedMeter>,
    landing: Option<Landing>,
    history: Arc<History>,
}

impl FormattedDelay {
    pub(super) fn bind_epoch(&mut self, epoch: multiview_control::auth::KeyEpoch) -> Option<()> {
        self.guard.as_mut()?.epoch = Some(epoch);
        Some(())
    }

    /// Read exactly `output_tick - delay`. Return a gap for contention,
    /// late, evicted, incompatible or missing submissions and retired workers.
    #[must_use]
    pub fn at(&self, output_tick: u64) -> Option<Arc<Nv12Image>> {
        self.at_since(output_tick, 0)
    }

    pub(crate) fn at_since(&self, output_tick: u64, first_tick: u64) -> Option<Arc<Nv12Image>> {
        let _live = self.worker.upgrade()?;
        let tick = output_tick.checked_sub(u64::from(self.history.delay))?;
        if tick < first_tick {
            return None;
        }
        if let Some(landing) = &self.landing {
            let routes = landing.accepts(&self.worker, tick)?;
            if let Some(guard) = &self.guard {
                if tick < guard.ticks.start
                    || output_tick >= guard.ticks.end
                    || !guard.allows(landing, &routes)
                {
                    return None;
                }
            }
        }
        let slot = self.history.slot(tick)?.try_lock().ok()?;
        let item = slot.as_ref()?;
        (item.tick == tick).then(|| Arc::clone(&item.canvas))
    }

    /// One writer's total payload and work, independent of reader count.
    #[must_use]
    pub fn work(&self) -> Option<HistoryWork> {
        Some(self.history.pool.try_lock().ok()?.work())
    }
}

impl FormattedTap {
    /// Subscribe only to the direct source reviewed by the controller.
    /// The caller must authorize both the source and this output. Dropping
    /// the returned grant revokes every clone of this reader, not its peers.
    #[must_use]
    pub fn subscribe_source_delay(
        &self,
        format: PictureFormat,
        delay: u16,
        budget: usize,
        source: &str,
        window: std::ops::Range<u64>,
    ) -> Option<(FormattedDelay, SourceGrant)> {
        if source.is_empty()
            || source.starts_with("layout:")
            || source.starts_with("bus:")
            || window.start.checked_add(u64::from(delay))? >= window.end
        {
            return None;
        }
        let landing = self.1.as_ref()?;
        let routes = landing.current(&self.0)?;
        let owner = Arc::new(());
        let guard = SourceWindow {
            epoch: None,
            owner: Arc::downgrade(&owner),
            source: Arc::from(source),
            ticks: window,
        };
        if !guard.allows(landing, &routes) {
            return None;
        }
        let mut reader = self.subscribe_delay(format, delay, budget)?;
        if !guard.allows(landing, landing.current(&self.0)?.as_ref()) {
            return None;
        }
        reader.guard = Some(guard);
        Some((reader, SourceGrant { _owner: owner }))
    }

    pub(super) fn layout_body(&self) -> Weak<crate::aux_layout::RoutedLayout> {
        self.1
            .as_ref()
            .map(|landing| landing.body.clone())
            .unwrap_or_default()
    }

    /// Off-clock only. The caller supplies its additional per-pool ceiling.
    /// Keep the due tick even if the current submission wins the race, plus
    /// one writable spare. Identical requests share the single worker pool.
    #[must_use]
    pub fn subscribe_delay(
        &self,
        format: PictureFormat,
        delay: u16,
        budget: usize,
    ) -> Option<FormattedDelay> {
        if delay == 0 {
            return None;
        }
        let meter = self.0.upgrade()?;
        let mut current = meter.delay.current.try_lock().ok()?;
        let history = if let Some(history) = current.upgrade() {
            if history.format != format
                || history.delay != delay
                || history.bytes > budget
                || !history.body.ptr_eq(&self.layout_body())
            {
                return None;
            }
            if let Some(landing) = &self.1 {
                landing.check(&self.0, 0)?;
            }
            history
        } else {
            let count = usize::from(delay) + 1;
            let domain = if let Some(landing) = &self.1 {
                landing.check(&self.0, format.bytes()?.checked_mul(count + 1)?)?;
                landing.domain.as_ref()
            } else {
                &crate::routing_aux::HISTORY_PAYLOAD
            };
            let pool = domain.reserve(format, count + 1, budget)?;
            // Recheck after allocation: the reservation is now visible to
            // competing opens. Never hold the edits mutex across allocation.
            if let Some(landing) = &self.1 {
                landing.check(&self.0, 0)?;
            }
            let history = Arc::new(History {
                body: self.layout_body(),
                format,
                delay,
                bytes: pool.work().reserved_bytes,
                pool: Mutex::new(pool),
                slots: (0..count).map(|_| Mutex::new(None)).collect(),
            });
            *current = Arc::downgrade(&history);
            meter.delay.active.store(true, Ordering::Release);
            history
        };
        Some(FormattedDelay {
            guard: None,
            worker: self.0.clone(),
            landing: self.1.clone(),
            history,
        })
    }
}
