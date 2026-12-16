//! Reserved host picture history for the media fabric.

use super::{ColorInfo, Nv12Image};
use multiview_core::{
    fabric::{Bus, CompileError, Execution, Graph, Inputs, Plane, Tap},
    presentation::PresentationWindow,
    time::Rational,
};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

/// Shared hard ceiling on detached history payloads across writer lifetimes.
#[derive(Debug)]
pub struct PictureBudget {
    limit: usize,
    used: Arc<AtomicUsize>,
    parent: Option<Arc<AtomicUsize>>,
}

#[derive(Debug)]
pub(super) struct Charge {
    used: Arc<AtomicUsize>,
    parent: Option<Arc<AtomicUsize>>,
    bytes: usize,
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::Release);
        if let Some(parent) = &self.parent {
            parent.fetch_sub(self.bytes, Ordering::Release);
        }
    }
}

impl PictureBudget {
    /// Create an independent domain. Share one instance across competing writers.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            used: Arc::default(),
            parent: None,
        }
    }

    /// Meter a subset independently under the same physical ceiling. Calling
    /// this on a subset creates a sibling, never another independent limit.
    #[must_use]
    pub fn subset(&self) -> Self {
        Self {
            limit: self.limit,
            used: Arc::default(),
            parent: Some(Arc::clone(self.parent.as_ref().unwrap_or(&self.used))),
        }
    }

    /// Payload bytes charged, including partially constructed or retiring pools.
    #[must_use]
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }

    fn charge(&self, bytes: usize) -> Option<Arc<Charge>> {
        let total_used = self.parent.as_ref().unwrap_or(&self.used);
        let mut used = total_used.load(Ordering::Acquire);
        loop {
            let total = used
                .checked_add(bytes)
                .filter(|total| *total <= self.limit)?;
            match total_used.compare_exchange_weak(used, total, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(current) => used = current,
            }
        }
        if self.parent.is_some() {
            self.used.fetch_add(bytes, Ordering::AcqRel);
        }
        Some(Arc::new(Charge {
            used: self.used.clone(),
            parent: self.parent.clone(),
            bytes,
        }))
    }

    /// Reserve before allocation against both this domain and the caller's
    /// per-pool allowance. A failed allocation returns the entire charge.
    #[must_use]
    pub fn reserve(
        &self,
        format: PictureFormat,
        count: usize,
        allowance: usize,
    ) -> Option<PicturePool> {
        let bytes = format.bytes()?.checked_mul(count)?;
        if bytes > allowance || count == 0 {
            return None;
        }
        PicturePool::allocate(format, count, bytes, &self.charge(bytes)?)
    }
}

/// Fixed representation of one history writer. A format change needs a new plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PictureFormat {
    /// Even pixel width.
    pub width: u32,
    /// Even pixel height.
    pub height: u32,
    /// Tags of the already converted signal. Storage never retags or scales.
    pub color: ColorInfo,
    /// Reserve a full-resolution straight alpha plane.
    pub alpha: bool,
}

impl PictureFormat {
    fn pixels(self) -> Option<usize> {
        if self.width == 0 || self.height == 0 || self.width % 2 != 0 || self.height % 2 != 0 {
            return None;
        }
        usize::try_from(self.width)
            .ok()?
            .checked_mul(usize::try_from(self.height).ok()?)
    }

    /// Exact detached payload per frame, including the optional alpha plane.
    #[must_use]
    pub fn bytes(self) -> Option<usize> {
        let pixels = self.pixels()?;
        pixels
            .checked_add(pixels / 2)?
            .checked_add(if self.alpha { pixels } else { 0 })
    }

    fn allocate(self, charge: &Arc<Charge>) -> Option<Arc<Nv12Image>> {
        let plane = |len| {
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(len).ok()?;
            bytes.resize(len, 0);
            Some(bytes)
        };
        let n = self.pixels()?;
        let mut image = Nv12Image::new(
            self.width,
            self.height,
            plane(n)?,
            plane(n / 2)?,
            self.color,
        )
        .ok()?;
        if self.alpha {
            image.alpha_plane = Some(plane(n)?);
        }
        image.history_charge = Some(Arc::clone(charge));
        Some(Arc::new(image))
    }
}

/// Per-writer counters, local to one execution revision.
#[derive(Clone, Copy, Debug, Default)]
pub struct HistoryWork {
    /// Admitted picture payload including the writable spare.
    pub reserved_bytes: usize,
    /// Bytes actually copied, including chroma and any alpha.
    pub copied_bytes: u64,
    /// Commits reusing the last immutable publication.
    pub reused: u64,
    /// No exclusive spare; the writer committed a gap.
    pub exhausted: u64,
    /// Incompatible input; the writer committed a gap.
    pub incompatible: u64,
}

/// Fixed detached payload pool for a single writer. Reader references never
/// retain a decoder lease or converted input ring. Construct off clock.
pub struct PicturePool {
    format: PictureFormat,
    frames: Vec<Arc<Nv12Image>>,
    last: Option<usize>,
    work: HistoryWork,
}

impl PicturePool {
    fn allocate(
        format: PictureFormat,
        count: usize,
        reserved_bytes: usize,
        charge: &Arc<Charge>,
    ) -> Option<Self> {
        let mut frames = Vec::new();
        frames.try_reserve_exact(count).ok()?;
        for _ in 0..count {
            frames.push(format.allocate(charge)?);
        }
        Some(Self {
            format,
            frames,
            last: None,
            work: HistoryWork {
                reserved_bytes,
                ..HistoryWork::default()
            },
        })
    }

    /// Snapshot of work for this pool only.
    #[must_use]
    pub fn work(&self) -> HistoryWork {
        self.work
    }

    /// Reuse an unchanged publication or copy once into an exclusive spare.
    /// Missing is a gap, never permission to return a different publication.
    pub fn commit(&mut self, src: &Nv12Image) -> Option<Arc<Nv12Image>> {
        if src.width != self.format.width
            || src.height != self.format.height
            || src.color != self.format.color
            || src.alpha_plane.is_some() != self.format.alpha
        {
            self.work.incompatible = self.work.incompatible.saturating_add(1);
            return None;
        }
        if let Some(previous) = self.last.and_then(|i| self.frames.get(i)) {
            if src.publication_id.is_some() && previous.publication_id == src.publication_id {
                self.work.reused = self.work.reused.saturating_add(1);
                return Some(Arc::clone(previous));
            }
        }
        let count = self.frames.len();
        let start = self.last.map_or(0, |i| i + 1);
        for offset in 0..count {
            let i = (start + offset) % count;
            let frame = self.frames.get_mut(i)?;
            let Some(dst) = Arc::get_mut(frame) else {
                continue;
            };
            dst.y_plane.copy_from_slice(&src.y_plane);
            dst.uv_plane.copy_from_slice(&src.uv_plane);
            if let (Some(out), Some(input)) = (&mut dst.alpha_plane, &src.alpha_plane) {
                out.copy_from_slice(input);
            }
            // As for Clone, preserve the immutable sample identity, never
            // the decoder's lease or its return path.
            dst.publication_id = src.publication_id;
            self.last = Some(i);
            self.work.copied_bytes = self.work.copied_bytes.saturating_add(
                u64::try_from(self.work.reserved_bytes / count).unwrap_or(u64::MAX),
            );
            return Some(Arc::clone(frame));
        }
        self.work.exhausted = self.work.exhausted.saturating_add(1);
        None
    }
}

/// Single-owner execution of an authorized video graph using private NV12
/// history. No growth, decoder retention, waiting or locks in the store path.
pub struct PictureHistory {
    run: Execution<Arc<Nv12Image>>,
    stores: BTreeMap<Bus, PicturePool>,
}

impl PictureHistory {
    /// Admit all payloads before allocating any surfaces. The byte limit
    /// includes one writable spare per distinct writer. Call off clock.
    ///
    /// # Errors
    /// Refuses invalid graphs, non-picture taps, unknown or invalid formats,
    /// excess payload and failed plane reservations.
    pub fn compile(
        graph: &Graph,
        cadence: Rational,
        budget: usize,
        resolve: impl FnMut(&Bus) -> Option<PictureFormat>,
    ) -> Result<Self, CompileError> {
        Self::compile_in(graph, cadence, budget, resolve, &PictureBudget::new(budget))
    }

    /// As [`Self::compile`], atomically charging all graph writers together
    /// against a shared domain before allocating any planes.
    ///
    /// # Errors
    /// Also rejects if other graphs or outstanding readers leave too little room.
    pub fn compile_in(
        graph: &Graph,
        cadence: Rational,
        budget: usize,
        mut resolve: impl FnMut(&Bus) -> Option<PictureFormat>,
        domain: &PictureBudget,
    ) -> Result<Self, CompileError> {
        if graph
            .order()?
            .iter()
            .any(|bus| bus.plane != Plane::Video || matches!(bus.tap, Tap::Original | Tap::Encoded))
        {
            return Err(CompileError::HistoryBytes);
        }
        let mut remaining = budget;
        let mut plans = BTreeMap::new();
        let mut slots = 0_usize;
        for (writer, depth) in graph.history_depths()? {
            let format = resolve(writer).ok_or(CompileError::HistoryBytes)?;
            let retained = usize::from(depth.get());
            slots = slots
                .checked_add(retained)
                .ok_or(CompileError::HistoryBudget)?;
            let count = retained + 1;
            let bytes = format
                .bytes()
                .and_then(|b| b.checked_mul(count))
                .ok_or(CompileError::HistoryBytes)?;
            remaining = remaining
                .checked_sub(bytes)
                .ok_or(CompileError::HistoryBytes)?;
            plans.insert(writer, (format, count, bytes));
        }
        let run = graph.compile_reserved(cadence, slots, budget, |writer| {
            plans.get(writer)?.0.bytes()
        })?;
        let charge = domain
            .charge(budget - remaining)
            .ok_or(CompileError::HistoryBytes)?;
        let mut stores = BTreeMap::new();
        for (writer, (format, count, reserved_bytes)) in plans {
            let pool = PicturePool::allocate(format, count, reserved_bytes, &charge)
                .ok_or(CompileError::HistoryBytes)?;
            stores.insert(writer.clone(), pool);
        }
        Ok(Self { run, stores })
    }

    /// Execute one absolute output interval. A missing history input is a
    /// gap; the consumer renders its initial slate. Rejects stale windows.
    pub fn tick(
        &mut self,
        window: PresentationWindow,
        render: impl FnMut(&Bus, Inputs<'_, Arc<Nv12Image>>) -> Option<Arc<Nv12Image>>,
    ) -> bool {
        self.run.tick_with_store(window, render, |writer, image| {
            self.stores.get_mut(writer)?.commit(image)
        })
    }

    /// Work performed by this exact writer, not multiplied by reader count.
    #[must_use]
    pub fn work(&self, writer: &Bus) -> Option<HistoryWork> {
        self.stores.get(writer).map(|s| s.work)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multiview_core::fabric::Producer;

    fn source(id: &str) -> Bus {
        Bus::local(Producer::Source { id: id.into() }, Plane::Video)
    }

    fn connect(graph: &mut Graph, writer: &Bus, id: &str, depth: u16) -> Bus {
        let delay = Bus::local(
            Producer::Delay {
                id: id.into(),
                ticks: depth.try_into().unwrap(),
            },
            Plane::Video,
        );
        let sink = Bus::local(Producer::Output { id: id.into() }, Plane::Video);
        graph.connect(&delay, writer).unwrap();
        graph.connect(&sink, &delay).unwrap();
        sink
    }

    fn window(tick: u64) -> PresentationWindow {
        PresentationWindow::new(tick, Rational::new(30000, 1001), 0).unwrap()
    }

    fn format() -> PictureFormat {
        PictureFormat {
            width: 4,
            height: 2,
            color: ColorInfo::default(),
            alpha: false,
        }
    }

    #[test]
    fn subset_meters_are_distinct_but_share_the_physical_ceiling() {
        let all = PictureBudget::new(36);
        let first = all.subset();
        let second = first.subset();
        let a = first.reserve(format(), 2, 24).unwrap();
        assert!(second.reserve(format(), 2, 24).is_none());
        let b = second.reserve(format(), 1, 12).unwrap();
        assert_eq!((all.used(), first.used(), second.used()), (36, 24, 12));
        drop(a);
        assert_eq!((all.used(), first.used(), second.used()), (12, 0, 12));
        drop(b);
        assert_eq!(all.used(), 0);
    }

    #[test]
    fn concurrent_history_opens_cannot_spend_the_same_spare() {
        let budget = PictureBudget::new(24);
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    barrier.wait();
                    let held = budget.reserve(format(), 2, 24);
                    barrier.wait();
                    let used = budget.used();
                    barrier.wait();
                    drop(held);
                    assert_eq!(used, 24);
                });
            }
        });
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn shared_budget_counts_retired_history_until_the_last_picture_drops() {
        let budget = PictureBudget::new(48);
        let mut pool = budget.reserve(format(), 2, 24).unwrap();
        let image = Nv12Image::solid(4, 2, 32, 128, 128, format().color).unwrap();
        let reader = pool.commit(&image).unwrap();
        let mut graph = Graph::default();
        connect(&mut graph, &source("a"), "wall", 1);
        let run = PictureHistory::compile_in(
            &graph,
            Rational::new(25, 1),
            24,
            |_| Some(format()),
            &budget,
        )
        .unwrap();
        assert_eq!(budget.used(), 48);
        drop(pool);
        assert!(budget.reserve(format(), 1, 12).is_none());
        let detached = reader.as_ref().clone();
        drop(reader);
        assert_eq!(budget.used(), 24);
        assert_eq!(detached.y_plane()[0], 32);
        assert!(budget.reserve(format(), 2, 23).is_none());
        let next = budget.reserve(format(), 2, 24).unwrap();
        assert_eq!(budget.used(), 48);
        drop((run, next));
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn feedback_uses_prior_picture_or_initial_slate_after_a_generation_fence() {
        let mut graph = Graph::default();
        let wall = Bus::local(
            Producer::Layout {
                id: "studio".into(),
            },
            Plane::Video,
        );
        let monitor = connect(&mut graph, &wall, "monitor", 1);
        graph.connect(&wall, &monitor).unwrap();
        let cadence = Rational::new(30000, 1001);
        let mut run = PictureHistory::compile(&graph, cadence, 24, |_| Some(format())).unwrap();
        let mut image = Arc::new(Nv12Image::solid(4, 2, 16, 128, 128, format().color).unwrap());
        for tick in 0..1000 {
            let window = PresentationWindow::new(tick, cadence, tick / 100).unwrap();
            let mut rendered = false;
            assert!(run.tick(window, |bus, inputs| {
                if bus == &monitor {
                    return inputs.iter().next()?.1.cloned();
                }
                assert_eq!(bus, &wall);
                let previous = inputs.get(&monitor).map_or(16, |frame| frame.y_plane()[0]);
                assert_eq!(u64::from(previous), 16 + tick % 100);
                Arc::get_mut(&mut image)
                    .unwrap()
                    .planes_mut()
                    .0
                    .fill(previous + 1);
                rendered = true;
                Some(image.clone())
            }));
            assert!(rendered);
            assert!(!run.tick(window, |_, _| None));
        }
        let work = run.work(&wall).unwrap();
        assert_eq!((work.exhausted, work.copied_bytes), (0, 12_000));
    }

    #[test]
    fn refuses_packet_writers_and_unresolved_surface_sizes() {
        let cadence = Rational::new(25, 1);
        for tap in [Tap::Original, Tap::Encoded, Tap::Auto] {
            let mut graph = Graph::default();
            let mut writer = source("camera");
            writer.tap = tap;
            connect(&mut graph, &writer, "tap", 1);
            let resolve = |_: &Bus| (writer.tap != Tap::Auto).then(format);
            assert!(PictureHistory::compile(&graph, cadence, usize::MAX, resolve).is_err());
        }
    }

    #[test]
    fn pinned_reader_cannot_stall_or_mutate_another_writer() {
        let mut graph = Graph::default();
        let (a, b) = (source("a"), source("b"));
        let stalled = connect(&mut graph, &a, "stalled", 1);
        let healthy = connect(&mut graph, &b, "healthy", 1);
        let cadence = Rational::new(30000, 1001);
        assert!(PictureHistory::compile(&graph, cadence, 47, |_| Some(format())).is_err());
        let mut run = PictureHistory::compile(&graph, cadence, 48, |_| Some(format())).unwrap();
        let mut held = Vec::new();
        let mut image = Arc::new(Nv12Image::solid(4, 2, 16, 128, 128, format().color).unwrap());
        for tick in 0_u64..10_000 {
            if tick == 9000 {
                assert_eq!(
                    held.iter()
                        .map(|f: &Arc<Nv12Image>| f.y_plane()[0])
                        .collect::<Vec<_>>(),
                    [0, 1]
                );
                held.clear();
            }
            Arc::get_mut(&mut image).unwrap().planes_mut().0[0] = tick.to_le_bytes()[0];
            assert!(run.tick(window(tick), |bus, inputs| {
                if bus == &a || bus == &b {
                    return Some(image.clone());
                }
                let sample = inputs.iter().next().unwrap().1;
                if bus == &stalled && (1..=2).contains(&tick) {
                    held.push(sample.unwrap().clone());
                }
                let expected = tick
                    .checked_sub(1)
                    .filter(|t| bus == &healthy || !(2..9000).contains(t));
                assert_eq!(
                    sample.map(|frame| frame.y_plane()[0]),
                    expected.map(|t| t.to_le_bytes()[0])
                );
                None
            }));
        }
        assert_eq!(run.work(&a).unwrap().exhausted, 8998);
        assert_eq!(run.work(&b).unwrap().exhausted, 0);
        assert_eq!(run.work(&b).unwrap().copied_bytes, 120_000);
    }

    #[test]
    fn alpha_and_format_changes_never_substitute_stale_pixels() {
        let mut graph = Graph::default();
        let writer = source("fill");
        connect(&mut graph, &writer, "delay", 1);
        let cadence = Rational::new(30000, 1001);
        let build = |bytes| {
            PictureHistory::compile(&graph, cadence, bytes, |_| {
                Some(PictureFormat {
                    alpha: true,
                    ..format()
                })
            })
        };
        assert!(build(39).is_err());
        let mut run = build(40).unwrap();
        let pool = Arc::new(super::super::AlphaPlanePool::default());
        let raw = Nv12Image::solid(4, 2, 16, 128, 128, format().color).unwrap();
        for tick in 0_u64..6 {
            let frame = Arc::new(match tick {
                1 => raw.clone(),
                2 => pool
                    .attach(
                        Nv12Image::solid(2, 4, 16, 128, 128, format().color).unwrap(),
                        &[8; 8],
                    )
                    .unwrap(),
                _ => pool
                    .attach(raw.clone(), &[tick.to_le_bytes()[0]; 8])
                    .unwrap(),
            });
            assert!(run.tick(window(tick), |bus, inputs| {
                if bus == &writer {
                    return Some(frame.clone());
                }
                let image = inputs.iter().next().unwrap().1;
                let expected = tick.checked_sub(1).filter(|t| !matches!(t, 1 | 2));
                assert_eq!(
                    image.map(|f| f.alpha_plane().unwrap()[0]),
                    expected.map(|t| t.to_le_bytes()[0])
                );
                None
            }));
            drop(frame);
            assert_eq!(pool.retained(), 1);
        }
        let work = run.work(&writer).unwrap();
        assert_eq!((work.incompatible, work.copied_bytes), (2, 80));
    }

    #[test]
    fn repeated_input_and_parallel_taps_share_one_detached_host_copy() {
        let mut graph = Graph::default();
        let writer = source("camera");
        let near = connect(&mut graph, &writer, "one", 1);
        let far = connect(&mut graph, &writer, "two", 2);
        let build = |budget| {
            PictureHistory::compile(&graph, Rational::new(30000, 1001), budget, |_| {
                Some(format())
            })
        };
        // Two retained and one writable. No allocation on partial admission.
        assert!(matches!(build(35), Err(CompileError::HistoryBytes)));
        let mut run = build(36).unwrap();
        let mut image = Arc::new(Nv12Image::solid(4, 2, 17, 110, 145, format().color).unwrap());
        let initial = image.publication_id();
        for tick in 0..10 {
            if tick == 4 {
                Arc::get_mut(&mut image).unwrap().planes_mut().0[0] = 51;
            }
            assert!(run.tick(window(tick), |bus, inputs| {
                if bus == &writer {
                    return Some(image.clone());
                }
                assert!(bus == &near || bus == &far);
                let expected = tick.checked_sub(if bus == &near { 1 } else { 2 });
                let delayed = inputs.iter().next().unwrap().1;
                assert_eq!(delayed.is_some(), expected.is_some());
                if let (Some(frame), Some(at)) = (delayed, expected) {
                    assert!(!Arc::ptr_eq(frame, &image));
                    assert_eq!(
                        frame.publication_id(),
                        if at < 4 {
                            initial
                        } else {
                            image.publication_id()
                        }
                    );
                    assert_eq!(frame.y_plane()[0], if at < 4 { 17 } else { 51 });
                    assert_eq!(frame.uv_plane(), &[110, 145, 110, 145]);
                }
                None
            }));
            assert_eq!(Arc::strong_count(&image), 1);
        }
        let work = run.work(&writer).unwrap();
        assert_eq!(
            (work.reserved_bytes, work.copied_bytes, work.reused),
            (36, 24, 8)
        );
    }
}
