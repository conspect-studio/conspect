//! Reusable segment execution, independent of the output clock and range workers.
use super::{DownloadSlot, FetchStats, PROCESS_DOWNLOADS};
use multiview_clocksys::SpawnAs as _;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

const WAITERS: usize = 4 * PROCESS_DOWNLOADS;
const TURN_TTL: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(super) struct Turns(VecDeque<(Weak<()>, Instant)>);

impl Turns {
    pub(super) fn admit<'a>(
        &mut self,
        host: &'a AtomicUsize,
        stats: &Arc<FetchStats>,
        ticket: &mut Option<Arc<()>>,
        now: Instant,
    ) -> Option<DownloadSlot<'a>> {
        self.0.retain(|(peer, last)| {
            peer.strong_count() != 0 && now.saturating_duration_since(*last) < TURN_TTL
        });
        let position = ticket.as_ref().and_then(|id| {
            self.0
                .iter()
                .position(|(peer, _)| std::ptr::eq(peer.as_ptr(), Arc::as_ptr(id)))
        });
        // Allow every free lane to advance, not just the first poller. Releases
        // race only in the direction of making additional lanes available.
        let free = PROCESS_DOWNLOADS.saturating_sub(host.load(Ordering::Relaxed));
        if position.unwrap_or(self.0.len()) < free {
            if let Some(i) = position {
                self.0.remove(i);
            }
            *ticket = None;
            // Source-only pressure (e.g. reconnect overlap) must not reserve
            // a host lane while the source cannot use it.
            return DownloadSlot::acquire(host, stats);
        }
        if let Some(entry) = position.and_then(|i| self.0.get_mut(i)) {
            entry.1 = now;
        } else if self.0.len() < WAITERS {
            let id = ticket.get_or_insert_with(|| Arc::new(()));
            self.0.push_back((Arc::downgrade(id), now));
        }
        None
    }
}

type Job = Box<dyn FnOnce() + Send>;
#[derive(Default)]
struct State {
    jobs: VecDeque<Job>,
    workers: usize,
    idle: usize,
}

pub(super) struct Pool {
    state: Mutex<State>,
    wake: Condvar,
    limit: usize,
    timeout: Duration,
}

impl Default for Pool {
    fn default() -> Self {
        Self::new(PROCESS_DOWNLOADS, Duration::from_secs(30))
    }
}
impl Pool {
    fn new(limit: usize, timeout: Duration) -> Self {
        Self {
            state: Mutex::default(),
            wake: Condvar::new(),
            limit,
            timeout,
        }
    }

    /// The caller owns a download slot for each closure, including queued work.
    pub(super) fn submit(self: &Arc<Self>, job: impl FnOnce() + Send + 'static) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.jobs.len() >= self.limit {
            return false;
        }
        if state.jobs.len() >= state.idle && state.workers < self.limit {
            let pool = Arc::clone(self);
            if std::thread::Builder::new()
                .name("multiview-hls-seg".into())
                .spawn_as(multiview_clocksys::ThreadClass::Media, move || pool.run())
                .is_ok()
            {
                state.workers += 1;
            }
        }
        if state.workers == 0 {
            return false;
        }
        state.jobs.push_back(Box::new(job));
        drop(state);
        self.wake.notify_one();
        true
    }

    fn run(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(job) = state.jobs.pop_front() {
                drop(state);
                // Don't strand unrelated queued jobs after one worker panic.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            state.idle += 1;
            let (mut next, wait) = self
                .wake
                .wait_timeout_while(state, self.timeout, |s| s.jobs.is_empty())
                .unwrap_or_else(PoisonError::into_inner);
            next.idle -= 1;
            if wait.timed_out() && next.jobs.is_empty() {
                next.workers -= 1;
                return;
            }
            state = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn abandoned_tickets_never_strand_a_lane() {
        let now = Instant::now();
        let host = AtomicUsize::new(PROCESS_DOWNLOADS);
        let stats = Arc::default();
        let mut turns = Turns::default();
        let mut tickets = vec![None; WAITERS + 10];
        for ticket in &mut tickets {
            assert!(turns.admit(&host, &stats, ticket, now).is_none());
        }
        assert_eq!(turns.0.len(), WAITERS);
        host.fetch_sub(1, Ordering::Relaxed);
        tickets.remove(0);
        assert!(turns
            .admit(&host, &stats, tickets.first_mut().expect("next"), now)
            .is_some());
        assert!(turns
            .admit(&host, &stats, &mut None, now + TURN_TTL)
            .is_some());
        assert!(turns.0.is_empty());
    }

    #[test]
    fn queued_work_is_bounded_and_drains_after_a_stall() {
        let pool = Arc::new(Pool::new(1, Duration::from_secs(1)));
        let (release, held) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        let started = tx.clone();
        assert!(pool.submit(move || {
            started.send(1).unwrap();
            let _ = held.recv_timeout(Duration::from_secs(10));
        }));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
        assert!(pool.submit(move || tx.send(2).unwrap()));
        assert!(!pool.submit(|| {}));
        release.send(()).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 2);
    }

    #[test]
    fn stalled_lane_does_not_block_reuse_and_idle_retirement() {
        let pool = Arc::new(Pool::new(2, Duration::from_millis(500)));
        let (release, wait) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        let started = tx.clone();
        assert!(pool.submit(move || {
            started.send(std::thread::current().id()).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(10));
        }));
        let slow = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let mut worker = None;
        for _ in 0..1000 {
            let reply = tx.clone();
            assert!(pool.submit(move || reply.send(std::thread::current().id()).unwrap()));
            let id = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_ne!(slow, id);
            assert_eq!(*worker.get_or_insert(id), id);
        }
        release.send(()).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while pool.state.lock().unwrap().workers > 0 {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(pool.submit(move || tx.send(std::thread::current().id()).unwrap()));
        assert_ne!(
            worker,
            Some(rx.recv_timeout(Duration::from_secs(2)).unwrap())
        );
    }
}
