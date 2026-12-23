//! Per-source caption cue store: the lock-free hand-off between a caption
//! decoder (writer) and the off-hot-path overlay baker (reader).
//!
//! Captions are *sampled* at the output tick exactly like frames: the baker asks
//! for the cue active at the output presentation time. Because a caption reader
//! (e.g. a separate `WebVTT` rendition demux) runs AHEAD of the output, a single
//! "latest" slot is wrong — a just-decoded *future* cue would hide the one that
//! should currently be on screen. So the store keeps a small, bounded,
//! media-time-ordered window of cues and [`CaptionCueStore::active_at`] returns
//! the cue whose `[start, end)` window contains `now` (latest-starting wins on
//! overlap), mirroring the frame store's latch-on-tick sampling.
//!
//! The store is generic over an opaque payload `C`; the caller supplies each
//! cue's `[start, end)` window explicitly, so this module needs no caption type
//! and stays pure + testable without the `ffmpeg` feature. It is lock-free
//! (`SwapCell`, read-copy-update; not arc-swap, vorner/arc-swap#210, #134): the writer never blocks the reader and the
//! reader never blocks the writer — nothing here can pace or back-pressure the
//! engine, which never touches this store (invariants #1/#10).

use std::sync::Arc;

use multiview_core::time::MediaTime;
use multiview_framestore::SwapCell;

/// Default number of cues retained. Captions are sparse (seconds apart), so a
/// small window comfortably covers the read-ahead between decode and display.
const DEFAULT_CAPACITY: usize = 16;

/// One stored cue: its active window plus the opaque payload to display.
#[derive(Debug, Clone)]
struct Entry<C> {
    start: MediaTime,
    end: MediaTime,
    /// Store-wide publish sequence: unique per published cue for the life
    /// of the store (never reset by a generation change), so a reader can
    /// identify "the same cue" across ticks without comparing payloads.
    seq: u64,
    cue: C,
}

/// One atomic snapshot of the cue window and its connection identity.
#[derive(Debug, Clone)]
struct CueWindow<C> {
    generation: u64,
    entries: Vec<Entry<C>>,
    /// The sequence the next published cue receives.
    next_seq: u64,
}

/// A lock-free, bounded, media-time-ordered store of caption cues for one
/// source. Cheap to clone-on-write because cues are sparse.
#[derive(Debug)]
pub struct CaptionCueStore<C> {
    window: SwapCell<Arc<CueWindow<C>>>,
    capacity: usize,
}

impl<C: Clone> CaptionCueStore<C> {
    /// Create an empty store with the default retention window.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CAPACITY)
    }

    /// Create an empty store retaining at most `capacity` cues (clamped to ≥ 1).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            window: SwapCell::from_pointee(CueWindow {
                generation: 1,
                entries: Vec::new(),
                next_seq: 1,
            }),
            capacity: capacity.max(1),
        }
    }

    /// Begin a new connection. All previous cues become invisible immediately.
    /// A detached previous writer cannot revive its cues after this transition.
    pub fn begin_generation(&self, generation: u64) {
        self.window.rcu(|current| {
            if current.generation >= generation {
                current.as_ref().clone()
            } else {
                CueWindow {
                    generation,
                    entries: Vec::new(),
                    next_seq: current.next_seq,
                }
            }
        });
    }

    /// Drop every cue `generation` published. A source that reconnects restarts
    /// its timeline, so cues from the connection before would match new pictures.
    /// Does nothing once another generation has begun.
    pub fn clear_generation(&self, generation: u64) {
        self.window.rcu(|current| {
            if current.generation == generation {
                CueWindow {
                    generation,
                    entries: Vec::new(),
                    next_seq: current.next_seq,
                }
            } else {
                current.as_ref().clone()
            }
        });
    }

    /// The active source lifecycle token.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.window.load().generation
    }

    /// Publish a decoded cue active over `[start, end)`.
    ///
    /// An empty or inverted window (`end <= start`) is ignored. Insertion keeps
    /// the buffer sorted by `start`; once `capacity` is exceeded the oldest cue
    /// is dropped (drop-oldest, never grow — bounded memory).
    pub fn publish(&self, start: MediaTime, end: MediaTime, cue: C) {
        self.publish_for_generation(self.generation(), start, end, cue);
    }

    /// Publish only for the lifecycle token that owns this decoder.
    pub fn publish_for_generation(
        &self,
        generation: u64,
        start: MediaTime,
        end: MediaTime,
        cue: C,
    ) {
        if end <= start || self.generation() != generation {
            return;
        }
        self.window.rcu(|current| {
            if current.generation != generation {
                return current.as_ref().clone();
            }
            let mut entries = current.entries.clone();
            let pos = entries
                .iter()
                .position(|e| e.start > start)
                .unwrap_or(entries.len());
            entries.insert(
                pos,
                Entry {
                    start,
                    end,
                    seq: current.next_seq,
                    cue: cue.clone(),
                },
            );
            while entries.len() > self.capacity {
                entries.remove(0);
            }
            CueWindow {
                generation,
                entries,
                next_seq: current.next_seq.wrapping_add(1),
            }
        });
    }

    /// The cue active at `now` (`start <= now < end`), latest-starting on
    /// overlap; `None` if no cue covers `now`. A pure read that never blocks the
    /// writer.
    #[must_use]
    pub fn active_at(&self, now: MediaTime) -> Option<C> {
        self.active_at_generation(now, self.generation())
    }

    /// Sample a cue only when its lifecycle matches the selected video frame.
    #[must_use]
    pub fn active_at_generation(&self, now: MediaTime, generation: u64) -> Option<C> {
        self.with_active_at_generation(now, generation, C::clone)
    }

    /// Project the cue [`active_at_generation`](Self::active_at_generation)
    /// would return through `project`, **borrowing** it from the snapshot:
    /// nothing is cloned, so a reader that needs only part of a cue (e.g.
    /// bounded text, skipping bitmap pixels) never copies the whole payload.
    /// `None` when no cue of `generation` covers `now`. Lock-free like every
    /// read here; `project` runs on the caller's thread.
    pub fn with_active_at_generation<R>(
        &self,
        now: MediaTime,
        generation: u64,
        project: impl FnOnce(&C) -> R,
    ) -> Option<R> {
        self.with_active_entry_at_generation(now, generation, |_, cue| project(cue))
    }

    /// Like [`with_active_at_generation`](Self::with_active_at_generation),
    /// also passing the cue's **identity**: a store-wide publish sequence,
    /// unique per published cue for the life of the store (a generation
    /// change or a same-window replacement yields a new one), so a reader can
    /// tell a held cue from its successor without comparing payloads.
    pub fn with_active_entry_at_generation<R>(
        &self,
        now: MediaTime,
        generation: u64,
        project: impl FnOnce(u64, &C) -> R,
    ) -> Option<R> {
        let window = self.window.load();
        if window.generation != generation {
            return None;
        }
        window
            .entries
            .iter()
            .rev()
            .find(|e| e.start <= now && now < e.end)
            .map(|e| project(e.seq, &e.cue))
    }
}

impl<C: Clone> Default for CaptionCueStore<C> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Build a `MediaTime` from a nanosecond count (test ergonomics).
    fn mt(ns: i64) -> MediaTime {
        MediaTime::from_nanos(ns)
    }

    #[test]
    fn clearing_drops_only_the_named_generations_cues() {
        let at = MediaTime::from_nanos;
        let store = CaptionCueStore::new();
        let old = store.generation();
        store.publish(at(0), at(10), "old");
        store.clear_generation(old);
        assert_eq!(store.active_at(at(5)), None);
        store.begin_generation(old + 1);
        store.publish(at(0), at(10), "new");
        store.clear_generation(old);
        assert_eq!(store.active_at(at(5)), Some("new"));
    }

    #[test]
    fn active_entry_identity_is_unique_across_replacement_and_generation() {
        let store = CaptionCueStore::<&str>::new();
        let id = |s: &CaptionCueStore<&str>, g| {
            s.with_active_entry_at_generation(mt(15), g, |seq, _| seq)
        };
        store.publish(mt(10), mt(30), "a");
        let first = id(&store, 1).unwrap();
        assert_eq!(id(&store, 1), Some(first), "a held cue keeps its identity");
        store.publish(mt(10), mt(30), "a");
        let replaced = id(&store, 1).unwrap();
        assert_ne!(replaced, first, "a same-window replacement is a new cue");
        store.begin_generation(2);
        store.publish_for_generation(2, mt(10), mt(30), "a");
        let next = id(&store, 2).unwrap();
        assert!(
            next != first && next != replaced,
            "a new generation is a new cue"
        );
    }

    #[test]
    fn source_replacement_clears_old_cues_and_refuses_detached_writer() {
        let store = CaptionCueStore::<&str>::new();
        store.publish_for_generation(1, mt(10), mt(30), "old");
        assert_eq!(store.active_at_generation(mt(20), 1), Some("old"));
        store.begin_generation(2);
        assert_eq!(store.active_at_generation(mt(20), 1), None);
        assert_eq!(store.active_at_generation(mt(20), 2), None);
        store.publish_for_generation(1, mt(10), mt(30), "stale writer");
        assert_eq!(store.active_at_generation(mt(20), 2), None);
        store.publish_for_generation(2, mt(15), mt(25), "new");
        assert_eq!(store.active_at_generation(mt(20), 2), Some("new"));
        assert_eq!(store.active_at_generation(mt(25), 2), None);
    }

    /// Publishes per store in the cross-instance test.
    const XS_PUBLISHES: i64 = 100_000;

    /// Store `a`'s cue for publish `n` is `4n + 1`; store `b`'s is `4n + 3`.
    const fn cue_a(n: i64) -> i64 {
        4 * n + 1
    }

    /// What one `active_at(0)` read of store `a` may legally return: `a`'s cue
    /// for some publish `n` in `0..=XS_PUBLISHES`, never older than `prev`.
    /// `b`'s cue (tag `3`), `None` (an empty seed), or an out-of-range cue all
    /// fail (#134 review: no relative-only checks).
    fn check_cue_a(cue: Option<i64>, prev: i64) -> Result<i64, String> {
        let cue = cue.ok_or("store `a` returned no cue (a foreign/empty snapshot)")?;
        if cue.rem_euclid(4) != 1 {
            return Err(format!("store `a` returned a foreign cue {cue} (tag)"));
        }
        let n = cue.div_euclid(4);
        if !(0..=XS_PUBLISHES).contains(&n) {
            return Err(format!("store `a` returned a foreign cue {cue} (range)"));
        }
        if n < prev {
            return Err(format!("cue regressed: {n} < {prev}"));
        }
        Ok(n)
    }

    #[test]
    fn cue_validator_rejects_foreign_cues() {
        assert_eq!(check_cue_a(Some(cue_a(0)), 0), Ok(0));
        assert_eq!(check_cue_a(Some(cue_a(9)), 3), Ok(9));
        for n in [0, 1, 9, XS_PUBLISHES] {
            assert!(check_cue_a(Some(4 * n + 3), 0).is_err(), "`b`'s cue");
        }
        assert!(check_cue_a(None, 0).is_err(), "an empty seed is foreign");
        assert!(check_cue_a(Some(cue_a(XS_PUBLISHES + 1)), 0).is_err());
        assert!(check_cue_a(Some(cue_a(-1)), 0).is_err());
        assert!(check_cue_a(Some(cue_a(3)), 9).is_err(), "regression");
    }

    /// Regression for #134 (upstream vorner/arc-swap#210): two independent
    /// stores published in lock-step with same-size snapshots, so the
    /// allocation freed from `a` is reused for `b`'s next one. Both are seeded
    /// before the readers start, so every read must pass [`check_cue_a`].
    #[test]
    #[allow(clippy::expect_used, clippy::panic)]
    fn active_at_never_returns_another_stores_cue() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let a = Arc::new(CaptionCueStore::<i64>::with_capacity(1));
        let b = Arc::new(CaptionCueStore::<i64>::with_capacity(1));
        let publish = |n: i64| {
            a.publish(mt(0), mt(1), cue_a(n));
            b.publish(mt(0), mt(1), 4 * n + 3);
        };
        publish(0);
        let done = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..2)
            .map(|_| {
                let (a, done) = (Arc::clone(&a), Arc::clone(&done));
                std::thread::spawn(move || {
                    let mut prev = 0;
                    while !done.load(Ordering::Acquire) {
                        prev =
                            check_cue_a(a.active_at(mt(0)), prev).unwrap_or_else(|e| panic!("{e}"));
                    }
                })
            })
            .collect();
        for n in 1..=XS_PUBLISHES {
            publish(n);
        }
        done.store(true, Ordering::Release);
        for r in readers {
            r.join().expect("reader panicked");
        }
        assert_eq!(check_cue_a(a.active_at(mt(0)), 0), Ok(XS_PUBLISHES));
    }

    /// A payload that counts its clones: the projecting read must not clone.
    #[derive(Debug)]
    struct Counted {
        clones: Arc<std::sync::atomic::AtomicUsize>,
        bytes: Vec<u8>,
    }

    impl Clone for Counted {
        fn clone(&self) -> Self {
            self.clones
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Self {
                clones: Arc::clone(&self.clones),
                bytes: self.bytes.clone(),
            }
        }
    }

    #[test]
    fn projecting_read_borrows_without_cloning_the_cue() {
        let clones = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let store = CaptionCueStore::new();
        store.publish(
            mt(0),
            mt(10),
            Counted {
                clones: Arc::clone(&clones),
                bytes: vec![7; 1 << 20],
            },
        );
        let before = clones.load(std::sync::atomic::Ordering::Relaxed);
        let len = store.with_active_at_generation(mt(5), store.generation(), |c| c.bytes.len());
        assert_eq!(len, Some(1 << 20));
        assert_eq!(
            clones.load(std::sync::atomic::Ordering::Relaxed),
            before,
            "no clone"
        );
        assert_eq!(
            store.with_active_at_generation(mt(5), store.generation() + 1, |c| c.bytes.len()),
            None,
            "another generation sees nothing"
        );
        assert_eq!(
            store.with_active_at_generation(mt(10), store.generation(), |_| ()),
            None
        );
        // The cloning read still clones (once).
        assert!(store.active_at(mt(5)).is_some());
        assert_eq!(
            clones.load(std::sync::atomic::Ordering::Relaxed),
            before + 1
        );
    }

    #[test]
    fn active_at_returns_the_cue_covering_now_with_a_half_open_window() {
        let store = CaptionCueStore::new();
        store.publish(mt(1_000), mt(3_000), "hello");
        assert_eq!(store.active_at(mt(500)), None); // before start
        assert_eq!(store.active_at(mt(1_000)), Some("hello")); // start inclusive
        assert_eq!(store.active_at(mt(2_999)), Some("hello"));
        assert_eq!(store.active_at(mt(3_000)), None); // end exclusive
    }

    #[test]
    fn read_ahead_future_cue_does_not_hide_the_currently_active_one() {
        // The reader publishes a future cue ahead of display; a single "latest"
        // slot would wrongly show it. The store must still return the present cue
        // at `now` and the future cue only once `now` reaches its window.
        let store = CaptionCueStore::new();
        store.publish(mt(1_000), mt(2_000), "now");
        store.publish(mt(5_000), mt(6_000), "future");
        assert_eq!(store.active_at(mt(1_500)), Some("now"));
        assert_eq!(store.active_at(mt(3_000)), None); // gap between cues
        assert_eq!(store.active_at(mt(5_500)), Some("future"));
    }

    #[test]
    fn overlapping_cues_prefer_the_latest_starting() {
        let store = CaptionCueStore::new();
        store.publish(mt(0), mt(10_000), "wide");
        store.publish(mt(2_000), mt(4_000), "narrow");
        assert_eq!(store.active_at(mt(3_000)), Some("narrow")); // latest start wins
        assert_eq!(store.active_at(mt(5_000)), Some("wide")); // narrow has ended
    }

    #[test]
    fn empty_or_inverted_windows_are_ignored() {
        let store = CaptionCueStore::new();
        store.publish(mt(1_000), mt(1_000), "empty");
        store.publish(mt(3_000), mt(2_000), "inverted");
        assert_eq!(store.active_at(mt(1_000)), None);
        assert_eq!(store.active_at(mt(2_500)), None);
    }

    #[test]
    fn capacity_drops_the_oldest_and_never_grows() {
        let store = CaptionCueStore::with_capacity(2);
        store.publish(mt(0), mt(1_000), "a");
        store.publish(mt(2_000), mt(3_000), "b");
        store.publish(mt(4_000), mt(5_000), "c"); // evicts the oldest ("a")
        assert_eq!(store.active_at(mt(500)), None); // "a" dropped
        assert_eq!(store.active_at(mt(2_500)), Some("b"));
        assert_eq!(store.active_at(mt(4_500)), Some("c"));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        /// A single cue is returned exactly within its half-open window and never
        /// outside it, for any probe time.
        #[test]
        fn a_cue_is_never_returned_outside_its_window(
            start in 0i64..1_000_000,
            len in 1i64..100_000,
            probe in -10_000i64..2_000_000,
        ) {
            let store = CaptionCueStore::new();
            let end = start.saturating_add(len);
            store.publish(mt(start), mt(end), 1u32);
            let got = store.active_at(mt(probe));
            if probe >= start && probe < end {
                prop_assert_eq!(got, Some(1u32));
            } else {
                prop_assert_eq!(got, None);
            }
        }
    }
}
