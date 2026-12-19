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
    /// Maximum estimated bytes including event data, winner table and point scratch.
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
        let point_bytes = candidates
            .checked_mul(size_of::<i64>() + size_of::<(i64, Option<usize>)>())
            .ok_or(IndexBuildError::InvalidBounds)?;
        if bytes
            .checked_add(point_bytes)
            .is_none_or(|n| n > limits.max_bytes)
        {
            return Err(IndexBuildError::CapacityExceeded { limit: "bytes" });
        }
        let mut events = Vec::with_capacity(count);
        let mut points = Vec::with_capacity(candidates);
        points.push(i64::MIN);
        for event in matching() {
            points.extend(transitions(event));
            events.push(event.clone());
        }
        points.sort_unstable();
        points.dedup();
        let mut segments = Vec::with_capacity(points.len());
        for position in points {
            let winner = choose(&events, source_id, epoch, position);
            if segments
                .last()
                .is_none_or(|&(_, previous)| previous != winner)
            {
                segments.push((position, winner));
            }
        }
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

fn choose(events: &[SourceEvent], source: &str, epoch: u64, position: i64) -> Option<usize> {
    let clock = PresentationClock::Fresh {
        source_id: source.to_owned(),
        epoch,
        position_ns: position,
    };
    events
        .iter()
        .enumerate()
        .filter_map(|(i, event)| priority(event, &clock).map(|p| (p, &event.key, i)))
        .min_by(|(pa, ka, _), (pb, kb, _)| pa.cmp(pb).then_with(|| ka.cmp(kb)))
        .map(|(_, _, i)| i)
}
fn priority(event: &SourceEvent, clock: &PresentationClock) -> Option<(u8, u64)> {
    match event.project(clock).lifecycle {
        EventLifecycle::Active => Some((0, 0)),
        EventLifecycle::Announced => {
            let PresentationClock::Fresh { position_ns, .. } = clock else {
                return None;
            };
            event.observations().find_map(|o| match o.boundary {
                EventBoundary::Start {
                    pts_ns: Some(start),
                    ..
                } => Some((1, start.abs_diff(*position_ns))),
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
