//! Optional worker-local, positive-delay pre-encode bus. No async FIFO:
//! the producer stamps submissions and readers ask for an exact past tick.
use super::{BakedTick, FormattedMeter, FormattedTap};
use multiview_compositor::pipeline::{
    history::{HistoryWork, PictureFormat, PicturePool},
    Nv12Image,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, Weak,
};

#[derive(Default, Debug)]
pub(super) struct Publisher {
    active: AtomicBool,
    current: Mutex<Weak<History>>,
}

struct History {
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
        let picture = pool.commit(&item.canvas);
        let mut slot = self.slot(item.tick)?.try_lock().ok()?;
        *slot = picture.map(|canvas| BakedTick {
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

/// Shared detached history of one specific encoder worker. The caller must
/// separately fence output ownership and route changes before using a sample.
#[derive(Clone)]
pub struct FormattedDelay {
    worker: Weak<FormattedMeter>,
    history: Arc<History>,
}

impl FormattedDelay {
    /// Read exactly `output_tick - delay`. Return a gap for contention,
    /// late, evicted, incompatible or missing submissions and retired workers.
    #[must_use]
    pub fn at(&self, output_tick: u64) -> Option<Arc<Nv12Image>> {
        let _live = self.worker.upgrade()?;
        let tick = output_tick.checked_sub(u64::from(self.history.delay))?;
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
    /// Off-clock only. The caller supplies its admitted payload budget.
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
            if history.format != format || history.delay != delay || history.bytes > budget {
                return None;
            }
            history
        } else {
            let count = usize::from(delay) + 1;
            let domain = self
                .1
                .as_deref()
                .unwrap_or(&crate::routing_aux::HISTORY_PAYLOAD);
            let pool = domain.reserve(format, count + 1, budget)?;
            let history = Arc::new(History {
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
            worker: self.0.clone(),
            history,
        })
    }
}
