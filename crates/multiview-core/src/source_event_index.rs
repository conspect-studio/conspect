//! Immutable, bounded per-source selection index for off-clock construction.
//!
//! Lookup binary-searches precomputed winners and never scans events, allocates,
//! or clones identities. The selected event remains available for pure projection.
use crate::source_event::{
    EventBoundary, EventLifecycle, PresentationClock, SourceEvent, SourceEventKey,
    SourceEventObservation, SourceEventTracker,
};
use std::mem::size_of;

/// Explicit build bounds. Exceeding any bound rejects the entire index.
#[derive(Debug, Clone, Copy)]
pub struct IndexLimits {
    /// Maximum events copied into the index.
    pub max_events: usize,
    /// Maximum candidate positions before deduplication, including the sentinel.
    pub max_change_points: usize,
    /// Maximum estimated bytes including events, segments, point and tree scratch.
    pub max_bytes: usize,
}
impl Default for IndexLimits {
    fn default() -> Self {
        Self {
            max_events: 256,
            max_change_points: 769,
            max_bytes: 4 * 1024 * 1024,
        }
    }
}

/// Why an index could not be built; callers must fail closed, never scan at lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexBuildError {
    /// The snapshot exceeds a configured cap.
    CapacityExceeded {
        /// Name of the exceeded cap.
        limit: &'static str,
    },
    /// Arithmetic or representation could not be bounded safely.
    InvalidBounds,
}

/// Borrowed result for one selected position.
#[derive(Debug, Clone, Copy)]
pub struct EventSelection<'a> {
    event: &'a SourceEvent,
}
impl<'a> EventSelection<'a> {
    /// Selected retained event. Its identity can be borrowed without cloning.
    #[must_use]
    pub fn event(&self) -> &'a SourceEvent {
        self.event
    }
    /// Selected occurrence identity.
    #[must_use]
    pub fn key(&self) -> &'a SourceEventKey {
        &self.event.key
    }
}

/// A fresh immutable index generation for exactly one source and epoch.
#[derive(Debug, Clone)]
pub struct SourceEventIndex {
    source_id: String,
    epoch: u64,
    events: Vec<SourceEvent>,
    segments: Vec<(i64, Option<usize>)>,
}
impl SourceEventIndex {
    /// Build off the output clock from the tracker’s current latest-boundary view.
    /// Active events win over nearest future starts, then present markers.
    /// Ties use occurrence key order. Rebuild after a revision; an existing
    /// snapshot never observes later tracker changes.
    ///
    /// # Errors
    /// Returns an error for an empty source ID, overflow, or exhausted budget.
    pub fn build(
        tracker: &SourceEventTracker,
        source_id: &str,
        epoch: u64,
        limits: IndexLimits,
    ) -> Result<Self, IndexBuildError> {
        if source_id.is_empty() {
            return Err(IndexBuildError::InvalidBounds);
        }
        let matching = || {
            tracker
                .events()
                .filter(|e| e.key.source_id == source_id && e.key.epoch == epoch)
        };
        // Only lifecycle transitions can change a winner: among future
        // starts the earliest is nearest at every position before it starts.
        // Count first, so even an over-budget snapshot never clones evidence.
        let mut count = 0;
        let mut candidates = 1usize;
        let mut bytes = size_of::<Self>().saturating_add(source_id.len());
        for event in matching() {
            if count == limits.max_events {
                return Err(IndexBuildError::CapacityExceeded { limit: "events" });
            }
            count += 1;
            candidates = candidates
                .checked_add(transitions(event).count())
                .ok_or(IndexBuildError::InvalidBounds)?;
            bytes = bytes
                .checked_add(event_owned_bytes(event))
                .ok_or(IndexBuildError::InvalidBounds)?;
        }
        if candidates > limits.max_change_points {
            return Err(IndexBuildError::CapacityExceeded {
                limit: "change_points",
            });
        }
        // One leaf per event and one internal rank per sibling pair. Tracker
        // iteration is key-ordered, so a smaller leaf breaks ties by key.
        let leaves = count
            .checked_next_power_of_two()
            .ok_or(IndexBuildError::InvalidBounds)?;
        let nodes = leaves
            .checked_mul(2)
            .ok_or(IndexBuildError::InvalidBounds)?;
        let scratch = nodes
            .checked_mul(size_of::<Rank>())
            .ok_or(IndexBuildError::InvalidBounds)?;
        let point_bytes = candidates
            .checked_mul(size_of::<(i64, usize)>() + size_of::<(i64, Option<usize>)>())
            .ok_or(IndexBuildError::InvalidBounds)?;
        if bytes
            .checked_add(point_bytes)
            .and_then(|n| n.checked_add(scratch))
            .is_none_or(|n| n > limits.max_bytes)
        {
            return Err(IndexBuildError::CapacityExceeded { limit: "bytes" });
        }
        let mut events = Vec::with_capacity(count);
        events.extend(matching().cloned());
        let segments = sweep(&events, source_id, epoch, candidates, leaves, nodes);
        Ok(Self {
            source_id: source_id.to_owned(),
            epoch,
            events,
            segments,
        })
    }

    /// Select by the actual frame position. Mismatched source/epoch returns no event.
    /// No allocation, string cloning, or event scan is performed.
    #[must_use]
    pub fn select(
        &self,
        source_id: &str,
        epoch: u64,
        position_ns: i64,
    ) -> Option<EventSelection<'_>> {
        if source_id != self.source_id || epoch != self.epoch {
            return None;
        }
        let i = self
            .segments
            .partition_point(|(position, _)| *position <= position_ns)
            .saturating_sub(1);
        let event = self.events.get(self.segments.get(i)?.1?)?;
        Some(EventSelection { event })
    }

    /// Borrow the key-ordered evidence backing this generation for off-clock readers.
    #[must_use]
    pub fn events(&self) -> &[SourceEvent] {
        &self.events
    }

    /// Number of retained events in this generation.
    #[must_use]
    pub fn event_count(&self) -> usize {
        self.events.len()
    }
    /// Number of precomputed selection segments.
    #[must_use]
    pub fn change_point_count(&self) -> usize {
        self.segments.len()
    }
}

fn transitions(event: &SourceEvent) -> impl Iterator<Item = i64> + '_ {
    event
        .observations()
        .flat_map(|o| match o.boundary {
            EventBoundary::Start {
                pts_ns,
                duration_ns,
            } => [
                pts_ns,
                pts_ns
                    .zip(duration_ns)
                    .and_then(|(start, d)| start.checked_add(d)),
            ],
            EventBoundary::End { pts_ns } => [pts_ns, None],
            _ => [None, None],
        })
        .flatten()
}

fn key_bytes(key: &SourceEventKey) -> usize {
    key.source_id.len()
        + key.event_id.len()
        + match &key.origin {
            crate::source_event::EventOrigin::VendorMarker { vendor } => vendor.len(),
            _ => 0,
        }
}

fn event_owned_bytes(event: &SourceEvent) -> usize {
    // At most five distinct boundaries; budget a whole std BTreeMap leaf
    // (11 slots plus header/padding), not just the populated observations.
    let leaf = 12 * size_of::<(u8, SourceEventObservation)>();
    size_of::<SourceEvent>()
        + leaf
        + key_bytes(&event.key)
        + event
            .observations()
            .map(|o| {
                key_bytes(&o.key)
                    + o.asset_id.as_ref().map_or(0, String::len)
                    + o.correlation_id.as_ref().map_or(0, String::len)
                    + o.descriptor.as_ref().map_or(0, |d| {
                        d.name.len()
                            + d.type_id.as_ref().map_or(0, String::len)
                            + d.detail.as_ref().map_or(0, String::len)
                    })
            })
            .sum::<usize>()
}

type Rank = (u8, i64, usize);
const NONE: Rank = (u8::MAX, 0, usize::MAX);

// Leaves are [leaves, 2 * leaves); all point indices come from events.
// Every parent >= 1 has both children strictly below the checked node count.
#[expect(
    clippy::indexing_slicing,
    reason = "checked complete binary tree bounds above; chunk_by groups are nonempty"
)]
fn sweep(
    events: &[SourceEvent],
    source: &str,
    epoch: u64,
    candidates: usize,
    leaves: usize,
    nodes: usize,
) -> Vec<(i64, Option<usize>)> {
    let mut tree = vec![NONE; nodes];
    let mut points = Vec::with_capacity(candidates);
    let mut clock = PresentationClock::Fresh {
        source_id: source.to_owned(),
        epoch,
        position_ns: i64::MIN,
    };
    for (i, event) in events.iter().enumerate() {
        tree[leaves + i] = rank(event, &clock, i);
        points.extend(
            transitions(event)
                .filter(|&p| p != i64::MIN)
                .map(|p| (p, i)),
        );
    }
    for parent in (1..leaves).rev() {
        tree[parent] = tree[parent * 2].min(tree[parent * 2 + 1]);
    }
    let winner = |r: Rank| (r != NONE).then_some(r.2);
    let mut segments = Vec::with_capacity(candidates);
    segments.push((i64::MIN, winner(tree[1])));
    points.sort_unstable();
    points.dedup();
    // A position can end one event and start another. Publish only after
    // every leaf changing at this exact timestamp has been refreshed.
    for group in points.chunk_by(|a, b| a.0 == b.0) {
        let position = group[0].0;
        if let PresentationClock::Fresh { position_ns, .. } = &mut clock {
            *position_ns = position;
        }
        for &(_, i) in group {
            let mut node = leaves + i;
            tree[node] = rank(&events[i], &clock, i);
            while node > 1 {
                node /= 2;
                let updated = tree[node * 2].min(tree[node * 2 + 1]);
                if tree[node] == updated {
                    break;
                }
                tree[node] = updated;
            }
        }
        let next = winner(tree[1]);
        if segments
            .last()
            .is_none_or(|&(_, previous)| previous != next)
        {
            segments.push((position, next));
        }
    }
    segments
}

fn rank(event: &SourceEvent, clock: &PresentationClock, i: usize) -> Rank {
    priority(event, clock).map_or(NONE, |(kind, start)| (kind, start, i))
}

fn priority(event: &SourceEvent, clock: &PresentationClock) -> Option<(u8, i64)> {
    match event.project(clock).lifecycle {
        EventLifecycle::Active => Some((0, 0)),
        EventLifecycle::Announced => {
            // All announced starts lie in the future. Absolute start order
            // equals distance order without refreshing unchanged leaves.
            event.observations().find_map(|o| match o.boundary {
                EventBoundary::Start {
                    pts_ns: Some(start),
                    ..
                } => Some((1, start)),
                _ => None,
            })
        }
        EventLifecycle::Observed
            if !event
                .observations()
                .any(|o| matches!(o.boundary, EventBoundary::MarkerAbsent)) =>
        {
            Some((2, 0))
        }
        _ => None,
    }
}
