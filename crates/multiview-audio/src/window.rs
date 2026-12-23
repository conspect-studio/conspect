//! The immutable PCM window behind [`AudioStore`](crate::store::AudioStore).
//!
//! An incremental publish shares every page it does not touch with the previous
//! window, so its cost follows the new samples and not the window length. See
//! `docs/architecture/audio-window-pages.md`.

use std::sync::Arc;

/// Frames per page. Pages start at multiples of this on the absolute frame axis.
const PAGE_FRAMES: i64 = 2_048;

/// One page of interleaved PCM, always `PAGE_FRAMES` frames long.
type Page = Arc<Vec<f32>>;

#[derive(Debug)]
enum Pcm {
    /// One buffer holding exactly the window: the pooled replace path.
    Flat(Vec<f32>),
    /// Consecutive pages from page number `first`. `None` was never written and
    /// reads as silence. The first page may still hold evicted frames below the
    /// window's base; every read is clamped to the window.
    Pages {
        first: i64,
        pages: Vec<Option<Page>>,
    },
}

/// An immutable snapshot of the bounded sample window.
///
/// It covers absolute frames `[base, head)`. Only the writer builds one, and
/// nothing changes it after publication, so a reader that loads one is
/// race-free.
#[derive(Debug)]
pub(crate) struct Window {
    base: i64,
    head: i64,
    pcm: Pcm,
    /// Sorted, non-overlapping published spans, excluding zero-filled holes.
    covered: Vec<(i64, i64)>,
}

impl Window {
    pub(crate) const fn empty() -> Self {
        Self {
            base: 0,
            head: 0,
            pcm: Pcm::Flat(Vec::new()),
            covered: Vec::new(),
        }
    }

    /// Absolute index of the first frame held.
    pub(crate) const fn base(&self) -> i64 {
        self.base
    }

    /// Absolute index just past the last frame held.
    pub(crate) const fn head(&self) -> i64 {
        self.head
    }

    pub(crate) fn covered(&self) -> &[(i64, i64)] {
        &self.covered
    }

    /// Frames of PCM storage allocated for this window.
    pub(crate) fn backing_frames(&self, channels: usize) -> usize {
        let samples = match &self.pcm {
            Pcm::Flat(samples) => samples.capacity(),
            Pcm::Pages { pages, .. } => pages.iter().flatten().map(|p| p.capacity()).sum(),
        };
        samples / channels.max(1)
    }

    /// Where the first stored sample lives (buffer-reuse tests only).
    pub(crate) fn backing_ptr(&self) -> *const f32 {
        match &self.pcm {
            Pcm::Flat(samples) => samples.as_ptr(),
            Pcm::Pages { pages, .. } => pages
                .iter()
                .flatten()
                .next()
                .map_or(std::ptr::null(), |p| p.as_ptr()),
        }
    }

    /// Whether this is the replace path's single buffer, which can be refilled.
    pub(crate) const fn is_flat(&self) -> bool {
        matches!(self.pcm, Pcm::Flat(_))
    }

    /// Make this window exactly `samples` at `base`, reusing its flat buffer.
    pub(crate) fn replace(&mut self, base: i64, samples: &[f32], channels: usize) {
        self.base = base;
        self.head = base.saturating_add(frames_in(samples, channels));
        if let Pcm::Flat(buffer) = &mut self.pcm {
            buffer.clear();
            buffer.extend_from_slice(samples);
        } else {
            self.pcm = Pcm::Flat(samples.to_vec());
        }
        self.covered.clear();
        self.covered.push((self.base, self.head));
    }

    /// The window after writing `samples` at frame `at`: the union of both, a
    /// hole between them silent, the oldest frames beyond `capacity` dropped, and
    /// the new samples winning where they overlap. Dropping happens before any
    /// storage is allocated, so a far-off `at` never sizes it.
    pub(crate) fn placed(
        &self,
        at: i64,
        samples: &[f32],
        channels: usize,
        capacity: usize,
    ) -> Self {
        let end = at.saturating_add(frames_in(samples, channels));
        let head = self.head.max(end);
        let capacity = i64::try_from(capacity).unwrap_or(i64::MAX);
        let base = self.base.min(at).max(head.saturating_sub(capacity));
        let first = base.div_euclid(PAGE_FRAMES);
        let last = head.saturating_sub(1).div_euclid(PAGE_FRAMES);
        let mut pages: Vec<Option<Page>> = (first..=last).map(|n| self.page(n)).collect();
        if let Pcm::Flat(old) = &self.pcm {
            write(&mut pages, first, base, self.base, old, channels);
        }
        write(&mut pages, first, base, at, samples, channels);
        Self {
            base,
            head,
            pcm: Pcm::Pages { first, pages },
            covered: joined(&self.covered, (at, end), base, head),
        }
    }

    /// The page numbered `number`, shared, if this window has it.
    fn page(&self, number: i64) -> Option<Page> {
        let Pcm::Pages { first, pages } = &self.pcm else {
            return None;
        };
        let index = usize::try_from(number.checked_sub(*first)?).ok()?;
        pages.get(index).cloned().flatten()
    }

    /// Visit the stored samples of `[start, end)` in order, each run with the
    /// absolute index of its first frame. Absent pages are skipped.
    pub(crate) fn runs(
        &self,
        start: i64,
        end: i64,
        channels: usize,
        mut visit: impl FnMut(i64, &[f32]),
    ) {
        let end = end.min(self.head);
        let mut at = start.max(self.base);
        while at < end {
            let (samples, origin, limit) = match &self.pcm {
                Pcm::Flat(samples) => (Some(samples), self.base, end),
                Pcm::Pages { first, pages } => {
                    let number = at.div_euclid(PAGE_FRAMES);
                    let origin = number.saturating_mul(PAGE_FRAMES);
                    let page = usize::try_from(number.saturating_sub(*first))
                        .ok()
                        .and_then(|index| pages.get(index))
                        .and_then(Option::as_deref);
                    (page, origin, origin.saturating_add(PAGE_FRAMES).min(end))
                }
            };
            let range = offset(at, origin, channels)..offset(limit, origin, channels);
            if let Some(run) = samples.and_then(|s| s.get(range)) {
                visit(at, run);
            }
            at = limit;
        }
    }

    /// Copy the stored part of the span starting at `start` into `out`, and leave
    /// the rest of `out` as it is.
    pub(crate) fn copy_to(&self, start: i64, out: &mut [f32], channels: usize) {
        let end = start.saturating_add(frames_in(out, channels));
        self.runs(start, end, channels, |at, run| {
            let from = offset(at, start, channels);
            if let Some(slot) = out.get_mut(from..from.saturating_add(run.len())) {
                slot.copy_from_slice(run);
            }
        });
    }
}

/// Whole frames in `samples`.
fn frames_in(samples: &[f32], channels: usize) -> i64 {
    i64::try_from(samples.len() / channels.max(1)).unwrap_or(i64::MAX)
}

/// Sample offset of `frame` in a buffer that starts at frame `origin`.
fn offset(frame: i64, origin: i64, channels: usize) -> usize {
    usize::try_from(frame.saturating_sub(origin))
        .unwrap_or(0)
        .saturating_mul(channels)
}

/// Write `samples`, whose first frame is `at`, into `pages`, which start at page
/// `first`. Frames below `base` are skipped. A page another window shares is
/// copied before it changes; a page the samples fill is built from them.
fn write(
    pages: &mut [Option<Page>],
    first: i64,
    base: i64,
    at: i64,
    samples: &[f32],
    channels: usize,
) {
    let end = at.saturating_add(frames_in(samples, channels));
    let mut from = at.max(base);
    while from < end {
        let number = from.div_euclid(PAGE_FRAMES);
        let origin = number.saturating_mul(PAGE_FRAMES);
        let to = origin.saturating_add(PAGE_FRAMES).min(end);
        let page = usize::try_from(number.saturating_sub(first))
            .ok()
            .and_then(|index| pages.get_mut(index));
        let new = samples.get(offset(from, at, channels)..offset(to, at, channels));
        if let (Some(page), Some(new)) = (page, new) {
            if to.saturating_sub(from) == PAGE_FRAMES {
                *page = Some(Arc::new(new.to_vec()));
            } else {
                let page = page
                    .get_or_insert_with(|| Arc::new(vec![0.0; offset(PAGE_FRAMES, 0, channels)]));
                let range = offset(from, origin, channels)..offset(to, origin, channels);
                if let Some(slot) = Arc::make_mut(page).get_mut(range) {
                    slot.copy_from_slice(new);
                }
            }
        }
        from = to;
    }
}

/// `spans` with `added`, clamped to `[base, head)`, sorted, touching spans joined.
fn joined(spans: &[(i64, i64)], added: (i64, i64), base: i64, head: i64) -> Vec<(i64, i64)> {
    let mut clamped: Vec<(i64, i64)> = Vec::with_capacity(spans.len().saturating_add(1));
    clamped.extend(
        spans
            .iter()
            .copied()
            .chain(std::iter::once(added))
            .map(|(start, end)| (start.max(base), end.min(head)))
            .filter(|(start, end)| start < end),
    );
    clamped.sort_unstable();
    clamped.dedup_by(|next, last| {
        let touches = next.0 <= last.1;
        if touches {
            last.1 = last.1.max(next.1);
        }
        touches
    });
    clamped
}

#[cfg(test)]
#[path = "window_tests.rs"]
mod tests;
