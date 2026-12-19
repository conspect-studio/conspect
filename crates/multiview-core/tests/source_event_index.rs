use multiview_core::source_event::*;
use multiview_core::source_event_index::*;

fn key(source: &str, epoch: u64, origin: EventOrigin, id: &str) -> SourceEventKey {
    SourceEventKey {
        source_id: source.into(),
        epoch,
        origin,
        event_id: id.into(),
    }
}
fn observation(
    key: SourceEventKey,
    boundary: EventBoundary,
    revision: u64,
) -> SourceEventObservation {
    SourceEventObservation {
        key,
        revision,
        boundary,
        correlation_id: None,
        asset_id: None,
        descriptor: None,
    }
}
fn clock(source: &str, epoch: u64, position_ns: i64) -> PresentationClock {
    PresentationClock::Fresh {
        source_id: source.into(),
        epoch,
        position_ns,
    }
}

#[test]
fn indexed_winner_matches_full_projection_for_reordered_pts_and_revisions() {
    let mut tracker = SourceEventTracker::new(TrackerLimits::default());
    let source = "s";
    let first = key(source, 4, EventOrigin::Scte35, "first");
    let second = key(source, 4, EventOrigin::TimedId3, "second");
    for event in [
        observation(
            first.clone(),
            EventBoundary::Start {
                pts_ns: Some(10),
                duration_ns: Some(30),
            },
            1,
        ),
        observation(first.clone(), EventBoundary::End { pts_ns: Some(50) }, 1),
        observation(
            second.clone(),
            EventBoundary::Start {
                pts_ns: Some(20),
                duration_ns: None,
            },
            1,
        ),
    ] {
        assert_eq!(tracker.observe(event), ObservationOutcome::Applied);
    }

    let index = SourceEventIndex::build(&tracker, source, 4, IndexLimits::default()).unwrap();
    for position in [i64::MIN, 0, 10, 19, 20, 49, 50, 100, 20, 11] {
        let c = clock(source, 4, position);
        let expected = tracker
            .events()
            .filter_map(|event| winner_priority(event, &c).map(|p| (p, &event.key)))
            .min_by(|(pa, ka), (pb, kb)| pa.cmp(pb).then_with(|| ka.cmp(kb)));
        let actual = index.select(source, 4, position);
        assert_eq!(
            actual.map(|selection| selection.key()),
            expected.map(|(_, key)| key)
        );
    }
}

#[test]
fn index_is_source_epoch_bound_and_capacity_errors_are_explicit() {
    let mut tracker = SourceEventTracker::new(TrackerLimits::default());
    tracker.observe(observation(
        key("s", 1, EventOrigin::Scte35, "x"),
        EventBoundary::Start {
            pts_ns: Some(i64::MAX),
            duration_ns: None,
        },
        1,
    ));
    let too_small = IndexLimits {
        max_events: 1,
        max_change_points: 1,
        max_bytes: 1,
    };
    assert!(matches!(
        SourceEventIndex::build(&tracker, "s", 1, too_small),
        Err(IndexBuildError::CapacityExceeded { .. })
    ));
    let index = SourceEventIndex::build(&tracker, "s", 1, IndexLimits::default()).unwrap();
    assert!(index.select("other", 1, i64::MAX).is_none());
    assert!(index.select("s", 2, i64::MAX).is_none());
    assert_eq!(index.select("s", 1, i64::MAX).unwrap().key().event_id, "x");
}

#[test]
fn priority_has_active_then_nearest_future_then_present_marker_then_key() {
    let mut tracker = SourceEventTracker::new(TrackerLimits::default());
    let marker = key(
        "s",
        1,
        EventOrigin::VendorMarker { vendor: "v".into() },
        "marker",
    );
    for event in [
        observation(
            key("s", 1, EventOrigin::External, "far"),
            EventBoundary::Start {
                pts_ns: Some(100),
                duration_ns: None,
            },
            1,
        ),
        observation(
            key("s", 1, EventOrigin::External, "near"),
            EventBoundary::Start {
                pts_ns: Some(20),
                duration_ns: None,
            },
            1,
        ),
        observation(marker.clone(), EventBoundary::MarkerObserved, 1),
    ] {
        tracker.observe(event);
    }
    let index = SourceEventIndex::build(&tracker, "s", 1, IndexLimits::default()).unwrap();
    assert_eq!(index.select("s", 1, 10).unwrap().key().event_id, "near");
    assert_eq!(index.select("s", 1, 30).unwrap().key().event_id, "near");
}

#[test]
fn nearest_future_ties_use_occurrence_key_order() {
    let mut tracker = SourceEventTracker::new(TrackerLimits::default());
    for id in ["z", "a"] {
        tracker.observe(observation(
            key("s", 1, EventOrigin::External, id),
            EventBoundary::Start {
                pts_ns: Some(20),
                duration_ns: None,
            },
            1,
        ));
    }
    let index = SourceEventIndex::build(&tracker, "s", 1, IndexLimits::default()).unwrap();
    assert_eq!(index.select("s", 1, 10).unwrap().key().event_id, "a");
}

// Reproduce the old runtime's priority, including lifecycle filtering. The index must
// return the exact SourceEvent so the consumer can still call its pure projection.
fn winner_priority(event: &SourceEvent, clock: &PresentationClock) -> Option<(u8, u64)> {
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

#[test]
fn revisions_do_not_mutate_retained_generations() {
    let mut tracker = SourceEventTracker::new(TrackerLimits::default());
    let id = key("s", 1, EventOrigin::External, "cue");
    let marker = key(
        "s",
        1,
        EventOrigin::VendorMarker {
            vendor: "example".into(),
        },
        "marker",
    );
    let start = |pts_ns| EventBoundary::Start {
        pts_ns: Some(pts_ns),
        duration_ns: Some(10),
    };
    for o in [
        observation(id.clone(), start(-5), 1),
        observation(marker.clone(), EventBoundary::MarkerObserved, 1),
        observation(key("other", 1, EventOrigin::External, "other"), start(0), 1),
        observation(key("s", 2, EventOrigin::External, "future"), start(0), 1),
    ] {
        assert_eq!(tracker.observe(o), ObservationOutcome::Applied);
    }
    let build = |tracker: &SourceEventTracker| {
        SourceEventIndex::build(tracker, "s", 1, IndexLimits::default()).unwrap()
    };
    let original = build(&tracker);
    assert_eq!(original.event_count(), 2);
    assert_eq!(original.select("s", 1, 4).unwrap().key(), &id);
    assert_eq!(original.select("s", 1, 5).unwrap().key(), &marker);
    let mut revision = observation(id.clone(), start(0), 2);
    revision.descriptor = Some(MarkerDescriptor {
        name: "spot".into(),
        type_id: Some("test".into()),
        detail: Some("revised".into()),
    });
    assert_eq!(tracker.observe(revision), ObservationOutcome::Applied);
    let revised = build(&tracker);
    let event = revised.select("s", 1, 5).unwrap().event();
    assert_eq!(
        event.descriptor().unwrap().detail.as_deref(),
        Some("revised")
    );
    assert_eq!(
        event.project(&clock("s", 1, 5)).lifecycle,
        EventLifecycle::Active
    );
    tracker.observe(observation(marker, EventBoundary::MarkerAbsent, 2));
    tracker.observe(observation(id, EventBoundary::Cancel, 3));
    assert!(build(&tracker).select("s", 1, 5).is_none());
    assert_eq!(original.select("s", 1, 5).unwrap().key().event_id, "marker");
}

#[test]
fn empty_and_padded_tree_handle_extreme_boundaries() {
    let mut tracker = SourceEventTracker::new(TrackerLimits::default());
    let build = |t: &SourceEventTracker| {
        SourceEventIndex::build(t, "s", 1, IndexLimits::default()).unwrap()
    };
    assert!(build(&tracker).select("s", 1, 0).is_none());
    for (id, start) in [("c", i64::MIN), ("a", i64::MAX), ("b", 0)] {
        assert_eq!(
            tracker.observe(observation(
                key("s", 1, EventOrigin::External, id),
                EventBoundary::Start {
                    pts_ns: Some(start),
                    duration_ns: None
                },
                1
            )),
            ObservationOutcome::Applied
        );
    }
    let index = build(&tracker);
    for (position, id) in [(i64::MIN, "c"), (-1, "c"), (0, "b"), (i64::MAX, "a")] {
        assert_eq!(index.select("s", 1, position).unwrap().key().event_id, id);
    }
}

#[test]
fn dense_boundaries_do_not_allocate_a_clock_per_position() {
    let build = |stride: i64| {
        let mut tracker = SourceEventTracker::new(TrackerLimits::default());
        for n in 0..256 {
            let id = key("s", 1, EventOrigin::External, &format!("{:03}", 255 - n));
            let start = (n - 128) * stride;
            assert_eq!(
                tracker.observe(observation(
                    id.clone(),
                    EventBoundary::Start {
                        pts_ns: Some(start),
                        duration_ns: Some(2)
                    },
                    1
                )),
                ObservationOutcome::Applied
            );
            assert_eq!(
                tracker.observe(observation(
                    id,
                    EventBoundary::End {
                        pts_ns: Some(start + 3)
                    },
                    1
                )),
                ObservationOutcome::Applied
            );
        }
        let now = std::time::Instant::now();
        let mut built = None;
        let allocs = allocation_counter::measure(|| {
            built =
                Some(SourceEventIndex::build(&tracker, "s", 1, IndexLimits::default()).unwrap());
        });
        eprintln!(
            "stride {stride}: {:?}, {} allocations",
            now.elapsed(),
            allocs.count_total
        );
        let index = built.unwrap();
        for t in (-520..=520).rev().chain([i64::MIN, i64::MAX]) {
            let c = clock("s", 1, t);
            let winner = tracker
                .events()
                .filter_map(|e| winner_priority(e, &c).map(|p| (p, &e.key)))
                .min();
            assert_eq!(
                index.select("s", 1, t).map(|s| s.key()),
                winner.map(|(_, k)| k)
            );
        }
        allocs.count_total
    };
    let coincident = build(0);
    assert_eq!(build(4), coincident);
    assert_eq!(build(1), coincident);
}

#[test]
fn each_limit_rejects_before_copying_events_and_lookup_never_allocates() {
    let mut tracker = SourceEventTracker::new(TrackerLimits::default());
    for n in 0..128 {
        let start = EventBoundary::Start {
            pts_ns: Some(n * 10),
            duration_ns: Some(5),
        };
        assert_eq!(
            tracker.observe(observation(
                key("s", 1, EventOrigin::External, &n.to_string()),
                start,
                1
            )),
            ObservationOutcome::Applied
        );
    }
    let defaults = IndexLimits::default();
    for (limit, limits) in [
        (
            "events",
            IndexLimits {
                max_events: 127,
                ..defaults
            },
        ),
        (
            "change_points",
            IndexLimits {
                max_change_points: 256,
                ..defaults
            },
        ),
        (
            "bytes",
            IndexLimits {
                max_bytes: 1,
                ..defaults
            },
        ),
    ] {
        let used = allocation_counter::measure(|| {
            assert_eq!(
                SourceEventIndex::build(&tracker, "s", 1, limits).unwrap_err(),
                IndexBuildError::CapacityExceeded { limit }
            );
        });
        assert_eq!(used.count_total, 0);
    }
    let index = SourceEventIndex::build(
        &tracker,
        "s",
        1,
        IndexLimits {
            max_change_points: 257,
            ..defaults
        },
    )
    .unwrap();
    assert_eq!(index.change_point_count(), 129);
    let used = allocation_counter::measure(|| {
        for n in (0..128).rev() {
            let selected = index.select("s", 1, n * 10).unwrap();
            assert_eq!(selected.key().event_id.parse::<i64>().unwrap(), n);
            assert!(index.select("s", 2, n).is_none());
        }
        assert!(index.select("s", 1, i64::MAX).is_none());
        assert_eq!(index.select("s", 1, i64::MIN).unwrap().key().event_id, "0");
    });
    assert_eq!(used.count_total, 0);
}
