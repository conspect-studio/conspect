//! The engine side of a cast stream's life: the cast take onto a cast
//! output (operation id `cast:<uuid>`, never persisted), the bounded wait for
//! its outcome, and the end of an output's last stream (deactivate after the
//! linger, take back to Program when the cast API moved it).
//!
//! No lock is held across an `.await`: the wait polls the routing snapshot
//! (a wait-free load) and a non-blocking event subscription.

use std::collections::HashMap;
use std::time::Duration;

use crate::cast_engine::CastEngine;
use crate::output_routing::{OutputTakeRequest, RoutedFeed, TakeSubmitError, CAST_TAKE_PREFIX};
use crate::state::AppState;

/// The longest a stream creation waits for the outcome of one take that the
/// engine does not show as pending.
pub const TAKE_WAIT: Duration = Duration::from_secs(3);
/// The longest a stream creation re-issues its take for a feed that has no
/// picture yet (#745): the engine refuses a take after 50 ticks, but opening
/// an idle source can take longer.
pub const FEED_WAIT: Duration = Duration::from_secs(10);
/// What the last re-issued take may use on top of [`FEED_WAIT`]: a stream
/// creation answers within the sum (12 s).
pub const LAST_TAKE_GRACE: Duration = Duration::from_secs(2);
/// The least time between two takes of one stream creation, so an engine that
/// refuses at once is not flooded (50 ticks take longer at any usual cadence).
const RETAKE_INTERVAL: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(25);

/// The output's current picture feed from the engine readback (`None` when
/// the engine has published none for it).
#[must_use]
pub fn live_feed(state: &AppState, config_id: &str) -> Option<RoutedFeed> {
    let control = state.output_routing.as_ref()?;
    let snapshot = control.routing.snapshot()?;
    let live = snapshot.outputs.get(config_id)?;
    if live.pending.is_some() {
        return None;
    }
    live.current_feed()
}

/// The engine outcome of a take whose feed had no current picture.
pub const FEED_NOT_FRESH: &str = "refused:feed-not-fresh";

/// The outcome of a take that another take replaced.
const SUPERSEDED: &str = "superseded";

/// How a cast take ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TakeResult {
    /// The output shows the feed.
    Applied,
    /// The output shows the feed, but someone else's take put it there.
    AlreadyShown,
    /// The engine refused or superseded it: its outcome text.
    Refused(String),
    /// No outcome in time.
    TimedOut,
    /// The stream's owner may not read the feed or the output any more.
    Forbidden,
    /// The take could not be enqueued.
    NotEnqueued(TakeSubmitError),
}

/// A fresh cast operation id.
#[must_use]
pub fn cast_operation_id() -> String {
    format!("{CAST_TAKE_PREFIX}{}", uuid::Uuid::new_v4())
}

/// Enqueue a cast take of `config_id` to `feed` (no wait). `principal` is
/// the key id the take is charged to.
///
/// # Errors
/// [`TakeSubmitError`] when it cannot be enqueued (or no routing exists).
pub fn submit_take(
    state: &AppState,
    operation_id: &str,
    config_id: &str,
    feed: &RoutedFeed,
    layout: Option<crate::output_routing::LayoutBody>,
    principal: &str,
) -> Result<(), TakeSubmitError> {
    let Some(control) = state.output_routing.as_ref() else {
        return Err(TakeSubmitError::Unroutable);
    };
    // ABUSE-1: the cast API's own feed moves (a take for a new stream, the
    // take back to Program) re-check every live token on the output first.
    super::reauth::before_change(
        state,
        config_id,
        Some(operation_id),
        Some(feed),
        layout.as_ref().map(|body| body.0.as_ref()),
        None,
        principal,
    );
    control.routing.try_take(OutputTakeRequest {
        operation_id: operation_id.to_owned(),
        output: config_id.to_owned(),
        video: Some(feed.clone()),
        audio: None,
        layout,
        principal: principal.to_owned(),
    })
}

/// Take `config_id` to `feed`, re-issuing a take refused only because the
/// feed has no picture yet for up to `feed_wait` ([`FEED_WAIT`]; zero: one
/// take). The engine keeps its refusal rule for every take and never waits
/// for this: only the caller's request does. It gives up when someone else
/// took the output between two of its takes, and when the owner of `stream`
/// lost a grant the feed needs (checked before each re-issued take). When
/// someone else's take put the awaited feed on the output, that is a success
/// without another take. Answers within `feed_wait` + [`LAST_TAKE_GRACE`] (at
/// least [`TAKE_WAIT`]).
pub async fn take_when_fresh(
    state: &AppState,
    stream: &str,
    config_id: &str,
    feed: &RoutedFeed,
    layout: Option<crate::output_routing::LayoutBody>,
    principal: &str,
    feed_wait: Duration,
) -> TakeResult {
    let started = tokio::time::Instant::now();
    let until = started + (feed_wait + LAST_TAKE_GRACE).max(TAKE_WAIT);
    let before = shown(state, config_id).map(|(bus, _)| bus);
    let mut refused = false;
    let wanted = feed.bus_name();
    // Our refused take did not put it there.
    let already_shown = || {
        let theirs = shown(state, config_id).is_some_and(|now| now == (wanted.clone(), None));
        if theirs {
            state.cast_streams.release_moved(config_id, feed);
        }
        theirs
    };
    // Someone else took the output, or is taking it. The readback can still
    // show our own refused take as pending. It names no operation, so a
    // pending take to the same feed by someone else looks the same.
    let superseded = || {
        shown(state, config_id).is_some_and(|(bus, pending)| {
            let moved = before.as_ref().is_some_and(|before| *before != bus) && bus != wanted;
            moved || pending.is_some_and(|pending| pending != wanted)
        })
    };
    // The answer when the time is up: another take is the reason, if any.
    let gave_up = || {
        let outcome = if superseded() {
            SUPERSEDED
        } else {
            FEED_NOT_FRESH
        };
        TakeResult::Refused(outcome.to_owned())
    };
    loop {
        let taken = tokio::time::Instant::now();
        let result = take_and_wait(state, config_id, feed, layout.clone(), principal, until).await;
        if refused && result == TakeResult::TimedOut {
            // Out of time on a later take: the feed is what was slow.
            return gave_up();
        }
        let slow = matches!(&result, TakeResult::Refused(outcome) if outcome == FEED_NOT_FRESH);
        if slow && already_shown() {
            return TakeResult::AlreadyShown;
        }
        if !slow {
            return result;
        }
        if started.elapsed() >= feed_wait {
            return gave_up();
        }
        refused = true;
        tokio::time::sleep_until(taken + RETAKE_INTERVAL).await;
        let body = layout.as_ref().map(|body| body.0.as_ref());
        if !super::reauth::may_take(state, stream, config_id, feed, body) {
            return TakeResult::Forbidden;
        }
        if already_shown() {
            return TakeResult::AlreadyShown;
        }
        if superseded() {
            return TakeResult::Refused(SUPERSEDED.to_owned());
        }
    }
}

/// The bus output `config_id` shows and the one a pending take moves it to.
fn shown(state: &AppState, config_id: &str) -> Option<(String, Option<String>)> {
    let snapshot = state.output_routing.as_ref()?.routing.snapshot()?;
    let live = snapshot.outputs.get(config_id)?;
    let pending = live.pending.as_ref().map(|(bus, _)| bus.clone());
    Some((live.bus.clone(), pending))
}

/// Take `config_id` to `feed` and wait for the outcome: the `route.output`
/// event of this operation, or the readback showing the feed with no take
/// pending. Bounded by [`TAKE_WAIT`], or by `until` while the engine still
/// works on the take (a feed that came late still needs its encoder).
async fn take_and_wait(
    state: &AppState,
    config_id: &str,
    feed: &RoutedFeed,
    layout: Option<crate::output_routing::LayoutBody>,
    principal: &str,
    until: tokio::time::Instant,
) -> TakeResult {
    let op = cast_operation_id();
    // Subscribe before the enqueue, so the outcome cannot be missed.
    let mut events = state.engine.subscribe();
    if let Err(error) = submit_take(state, &op, config_id, feed, layout, principal) {
        return TakeResult::NotEnqueued(error);
    }
    // It may land from now on, also after this request ended. An applied take
    // of someone else to the same feed releases it again.
    state.cast_streams.mark_moved(config_id, feed, false);
    let deadline = tokio::time::Instant::now() + TAKE_WAIT;
    loop {
        while let Ok(event) = events.try_recv() {
            if let multiview_events::Event::RouteOutput(outcome) = &*event.event {
                if outcome.operation_id == op {
                    return if outcome.outcome == "applied" {
                        TakeResult::Applied
                    } else {
                        TakeResult::Refused(outcome.outcome.clone())
                    };
                }
            }
        }
        if live_feed(state, config_id).as_ref() == Some(feed) {
            return TakeResult::Applied;
        }
        let now = tokio::time::Instant::now();
        let working = || {
            shown(state, config_id)
                .and_then(|(_, pending)| pending)
                .is_some_and(|pending| pending == feed.bus_name())
        };
        if now >= until || (now >= deadline && !working()) {
            return TakeResult::TimedOut;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Finish the outputs whose last stream ended: deactivate each and, when the
/// cast API moved its feed, take it back to Program (no wait).
///
/// Only a feed the cast API put there is taken back: an output that shows, or
/// is being taken to, someone else's feed is left alone. An output already on
/// Program, or without a readback, is taken to Program as well: that cuts
/// nobody's picture, and it registers the move with the labeller. The sink is
/// deactivated in every case.
pub fn finish(state: &AppState, ended: &[super::Ended]) {
    for end in ended {
        if let Some(engine) = state.cast_engine.as_ref() {
            if let Err(error) = engine.deactivate(&end.config_id) {
                tracing::debug!(%error, output = %end.output, "cast: deactivate failed");
            }
        }
        if !end.moved.is_empty() {
            let theirs = shown(state, &end.config_id).is_some_and(|(bus, pending)| {
                super::registry::foreign(&end.moved, &pending.unwrap_or(bus))
            });
            if theirs {
                continue;
            }
            let op = cast_operation_id();
            if let Err(error) = submit_take(
                state,
                &op,
                &end.config_id,
                &RoutedFeed::Program,
                None,
                "cast",
            ) {
                tracing::warn!(?error, output = %end.output, "cast: take back to Program not enqueued");
            }
        }
    }
}

/// Run a sweep now and finish what it ended (the lazy sweep of every API
/// call and the 5 s timer).
pub fn sweep_now(state: &AppState) {
    let sinks = super::reauth::sinks(state);
    let routing = state
        .output_routing
        .as_ref()
        .and_then(|control| control.routing.snapshot());
    let ended = state
        .cast_streams
        .sweep_with(sinks.as_ref(), routing.as_ref());
    finish(state, &ended);
}

/// The periodic re-check of every live token under its owner's CURRENT
/// grants (the sweep's backstop: a re-scoped or revoked key, a feed change
/// no take path saw), audited to `cast`.
pub fn recheck_now(state: &AppState) {
    super::reauth::recheck_all(state, "cast");
}

/// One minted-label report: the output, what changed, and whether it was the
/// last report of a run that ended (or of an output that left it).
type MintedReport = (String, super::identity::MintedChange, bool);

/// The sweep's memory for minted-label reports.
#[derive(Debug, Default)]
struct MintedState {
    /// One watch per output of the running engine.
    watches: HashMap<String, super::identity::MintedWatch>,
    /// Ended outputs dropped by the handoff's overflow, as last reported.
    dropped: u64,
}

/// Log each cast output whose engine-minted set (or count of unrequested
/// changes) moved since the last sweep: a minted label refuses every push
/// rung on the output, so the reason must be visible. Runs here, on the
/// control plane, so the bake consumer never snapshots or logs.
///
/// The running outputs are read BEFORE the ended ones are drained. Teardown
/// hands a run over before it empties the outputs, so a run missing from that
/// read is already in this drain: it is finished once, never first as gone
/// and again at the next sweep. Then ended runs: teardown hands each run's
/// labels over ([`CastEngine::take_ended`]), so a run that ended since the last sweep is
/// reported (marked `ended`) even when it started after it. A watch whose
/// output is not in the running engine with the labels it holds is read one
/// last time the same way and dropped, so nothing of an ended run is kept
/// past one sweep. Returns what it logged.
fn report_minted(engine: Option<&dyn CastEngine>, state: &mut MintedState) -> Vec<MintedReport> {
    use super::identity::MintedWatch;
    let live: Vec<(String, std::sync::Arc<super::identity::OutputLabels>)> =
        engine.map_or_else(Vec::new, |engine| {
            engine
                .outputs()
                .into_iter()
                .filter_map(|output| {
                    let labels = engine.labels(&output.id)?;
                    Some((output.id, labels))
                })
                .collect()
        });
    let (ended, dropped) =
        engine.map_or_else(|| (Vec::new(), state.dropped), CastEngine::take_ended);
    let mut reports = Vec::new();
    for (id, labels) in &ended {
        let change = match state.watches.remove(id) {
            Some(watch) if watch.watches(labels) => watch.finish(),
            other => {
                if let Some(change) = other.and_then(MintedWatch::finish) {
                    reports.push((id.clone(), change, true));
                }
                MintedWatch::unwatched(labels)
            }
        };
        if let Some(change) = change {
            reports.push((id.clone(), change, true));
        }
    }
    let gone: Vec<String> = state
        .watches
        .iter()
        .filter(|(id, watch)| {
            !live
                .iter()
                .any(|(live_id, labels)| live_id == *id && watch.watches(labels))
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in gone {
        if let Some(change) = state.watches.remove(&id).and_then(MintedWatch::finish) {
            reports.push((id, change, true));
        }
    }
    for (id, labels) in live {
        // Already reported as ended (teardown ran during this sweep).
        if ended
            .iter()
            .any(|(_, done)| std::sync::Arc::ptr_eq(done, &labels))
        {
            continue;
        }
        let watch = state.watches.entry(id.clone()).or_default();
        if let Some(change) = watch.observe(&labels) {
            reports.push((id, change, false));
        }
    }
    for (output, change, ended) in &reports {
        tracing::info!(
            output = %output,
            minted = ?change.minted,
            unrequested = change.unrequested,
            reason = change.reason.map(super::identity::UnrequestedReason::as_str),
            ended,
            "cast labels: engine-minted components changed (a minted component refuses MoQ/WebRTC/SRT until a requested take re-labels it)"
        );
    }
    if dropped != state.dropped {
        tracing::warn!(
            dropped = dropped.wrapping_sub(state.dropped),
            max = super::identity::MAX_ENDED_OUTPUTS,
            "cast labels: ended outputs were not reported (more ended between two sweeps than the handoff keeps)"
        );
        state.dropped = dropped;
    }
    reports
}

/// Start the one 5 s sweep task (idempotent per registry).
pub(crate) fn spawn_sweeper(state: &AppState) {
    if !state.cast_streams.claim_sweeper() {
        return;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let weak = std::sync::Arc::downgrade(&state.cast_streams);
    let state = state.clone();
    let restore_state = state.clone();
    let restore_weak = weak.clone();
    runtime.spawn(async move {
        while restore_weak.strong_count() > 2 {
            crate::routes::cast_sessions::maintain::reconcile(&restore_state).await;
            tokio::time::sleep(super::SWEEP_PERIOD).await;
        }
    });
    runtime.spawn(async move {
        let mut tick = tokio::time::interval(super::SWEEP_PERIOD);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut minted = MintedState::default();
        loop {
            tick.tick().await;
            if weak.strong_count() <= 2 {
                // Only this task's own state clone holds the registry.
                return;
            }
            sweep_now(&state);
            // Backstop (ABUSE-1): what an output carries now, under each
            // owner's current grants (a re-scoped or revoked key, a feed
            // change no take path saw).
            recheck_now(&state);
            let _ = report_minted(state.cast_engine.as_deref(), &mut minted);
            crate::routes::cast_sessions::reap_streamless_sessions(&state);
        }
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::{report_minted, MintedState};
    use crate::cast_engine::{CastEngine, CastEngineError, CastOutputStatus};
    use crate::cast_streams::identity::{
        engine_minted, Component, EndedOutput, EndedRuns, OutputLabels, UnrequestedReason,
    };

    /// A fake engine: the running outputs and the teardown handoff, as the
    /// CLI adapter publishes them.
    #[derive(Default)]
    struct Run {
        live: Mutex<Vec<EndedOutput>>,
        ended: EndedRuns,
        /// Tear the run down just before the sweep's n-th engine call from
        /// now (0: the next one).
        end_before_call: Mutex<Option<usize>>,
    }

    impl Run {
        fn called(&self) {
            let mut after = self.end_before_call.lock().unwrap();
            match *after {
                Some(0) => {
                    *after = None;
                    drop(after);
                    self.end();
                }
                Some(n) => *after = Some(n - 1),
                None => {}
            }
        }

        fn start(&self, outputs: &[(&str, &Arc<OutputLabels>)]) {
            *self.live.lock().unwrap() = outputs
                .iter()
                .map(|(id, labels)| ((*id).to_owned(), Arc::clone(labels)))
                .collect();
        }

        /// Teardown: hand the run over, then empty the slot.
        fn end(&self) {
            let run = std::mem::take(&mut *self.live.lock().unwrap());
            self.ended.push(&run);
        }
    }

    impl CastEngine for Run {
        fn outputs(&self) -> Vec<CastOutputStatus> {
            self.called();
            let run = self.live.lock().unwrap();
            run.iter()
                .map(|(id, _)| CastOutputStatus {
                    id: id.clone(),
                    dir: std::path::PathBuf::new(),
                    active: false,
                    ready: false,
                    generation: 0,
                    video_segments: 0,
                    dropped_packets: 0,
                    last_error: None,
                    disabled: false,
                    width: 16,
                    height: 16,
                    fps_num: 25,
                    fps_den: 1,
                })
                .collect()
        }
        fn activate(&self, _: &str, _: bool) -> Result<u64, CastEngineError> {
            Err(CastEngineError::NotRunning)
        }
        fn deactivate(&self, _: &str) -> Result<(), CastEngineError> {
            Ok(())
        }
        fn labels(&self, id: &str) -> Option<Arc<OutputLabels>> {
            self.called();
            let run = self.live.lock().unwrap();
            run.iter()
                .find(|(known, _)| known == id)
                .map(|(_, labels)| Arc::clone(labels))
        }
        fn take_ended(&self) -> (Vec<EndedOutput>, u64) {
            self.called();
            self.ended.drain()
        }
    }

    /// An unrequested audio fallback, published as the labeller does.
    fn mint(labels: &OutputLabels, at: u64) {
        labels.begin_unrequested();
        labels.record(&Component::Audio, at, engine_minted(7));
        labels.end_unrequested(1, UnrequestedReason::AudioFallback);
    }

    fn fresh() -> Arc<OutputLabels> {
        let labels = Arc::new(OutputLabels::new());
        labels.record(&Component::Audio, 0, 7);
        labels
    }

    /// Review 740b (HIGH): a run that starts AND ends between two sweeps is
    /// reported at the next sweep, from the teardown handoff, then released.
    #[test]
    fn a_run_that_starts_and_ends_between_sweeps_is_reported() {
        let run = Run::default();
        let mut state = MintedState::default();
        assert_eq!(report_minted(Some(&run), &mut state), Vec::new());
        let a = fresh();
        run.start(&[("a", &a)]);
        mint(&a, 10);
        run.end();
        let reports = report_minted(Some(&run), &mut state);
        assert_eq!(reports.len(), 1, "{reports:?}");
        let (id, change, ended) = &reports[0];
        assert_eq!((id.as_str(), *ended), ("a", true));
        assert_eq!(change.minted, vec![Component::Audio]);
        assert_eq!(
            (change.unrequested, change.reason),
            (1, Some(UnrequestedReason::AudioFallback))
        );
        assert!(state.watches.is_empty());
        assert_eq!(Arc::strong_count(&a), 1, "released");
        assert_eq!(report_minted(Some(&run), &mut state), Vec::new(), "once");
        // A clean run that ends says nothing.
        let b = fresh();
        run.start(&[("b", &b)]);
        run.end();
        assert_eq!(report_minted(Some(&run), &mut state), Vec::new());
    }

    /// A watched run changes after one sweep and ends before the next: its
    /// last change is reported once (as ended), not its whole history again.
    #[test]
    fn a_watched_run_that_ends_reports_its_last_change_once() {
        let run = Run::default();
        let mut state = MintedState::default();
        let a = fresh();
        run.start(&[("a", &a)]);
        mint(&a, 5);
        assert_eq!(report_minted(Some(&run), &mut state).len(), 1);
        mint(&a, 10);
        run.end();
        let reports = report_minted(Some(&run), &mut state);
        assert_eq!(reports.len(), 1, "{reports:?}");
        assert_eq!((reports[0].1.unrequested, reports[0].2), (2, true));
        assert_eq!(Arc::strong_count(&a), 1);
    }

    /// Review 740c (MEDIUM): teardown at any point of a sweep (before each
    /// of its engine calls) reports the run's last change exactly once.
    #[test]
    fn a_teardown_during_a_sweep_is_reported_exactly_once() {
        // A sweep calls outputs(), labels() and take_ended(); 3: after it.
        for point in 0..4 {
            let run = Run::default();
            let mut state = MintedState::default();
            let a = fresh();
            run.start(&[("a", &a)]);
            mint(&a, 5);
            assert_eq!(report_minted(Some(&run), &mut state).len(), 1);
            mint(&a, 10);
            *run.end_before_call.lock().unwrap() = Some(point);
            let mut reports = report_minted(Some(&run), &mut state);
            if point == 3 {
                run.end();
            }
            reports.extend(report_minted(Some(&run), &mut state));
            reports.extend(report_minted(Some(&run), &mut state));
            let totals: Vec<u64> = reports.iter().map(|r| r.1.unrequested).collect();
            assert_eq!(totals, vec![2], "teardown at {point}: {reports:?}");
            assert!(state.watches.is_empty(), "teardown at {point}");
            assert_eq!(Arc::strong_count(&a), 1, "teardown at {point}");
        }
    }

    /// Runs replace each other between sweeps (same output id): each ended
    /// run is reported, then the new one is watched.
    #[test]
    fn runs_replaced_between_sweeps_are_each_reported() {
        let run = Run::default();
        let mut state = MintedState::default();
        let (one, two, three) = (fresh(), fresh(), fresh());
        run.start(&[("a", &one)]);
        let _ = report_minted(Some(&run), &mut state);
        mint(&one, 5);
        run.end();
        run.start(&[("a", &two)]);
        mint(&two, 1);
        run.end();
        run.start(&[("a", &three)]);
        mint(&three, 1);
        let reports = report_minted(Some(&run), &mut state);
        let ended: Vec<bool> = reports.iter().map(|(_, _, ended)| *ended).collect();
        assert_eq!(ended, vec![true, true, false], "{reports:?}");
        assert_eq!((Arc::strong_count(&one), Arc::strong_count(&two)), (1, 1));
    }

    /// More ended outputs than the handoff keeps: the newest are reported
    /// and the loss is counted, never blocking teardown.
    #[test]
    fn an_overflowing_handoff_reports_the_newest_and_counts_the_rest() {
        use crate::cast_streams::identity::MAX_ENDED_OUTPUTS;
        let run = Run::default();
        let mut state = MintedState::default();
        for n in 0..MAX_ENDED_OUTPUTS + 2 {
            let labels = fresh();
            mint(&labels, 1);
            let id = format!("o{n}");
            run.start(&[(id.as_str(), &labels)]);
            run.end();
        }
        let reports = report_minted(Some(&run), &mut state);
        assert_eq!(reports.len(), MAX_ENDED_OUTPUTS);
        assert_eq!(reports[0].0, "o2");
        assert_eq!(state.dropped, 2);
    }

    /// The handoff and the final read never wait on a control-plane writer
    /// holding the labels' lock, nor on a labeller pass cut short mid-publish.
    #[test]
    fn teardown_and_the_final_read_never_wait() {
        let run = Run::default();
        let mut state = MintedState::default();
        let a = fresh();
        run.start(&[("a", &a)]);
        a.begin_unrequested();
        a.record(&Component::Audio, 3, engine_minted(7));
        let (held, is_held) = std::sync::mpsc::channel();
        let (done, wait_done) = std::sync::mpsc::channel::<()>();
        let stalled = {
            let a = Arc::clone(&a);
            std::thread::spawn(move || {
                a.with_writers_stalled(|| {
                    held.send(()).unwrap();
                    wait_done
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .is_ok()
                })
            })
        };
        is_held.recv().unwrap();
        run.end();
        let reports = report_minted(Some(&run), &mut state);
        done.send(()).unwrap();
        assert!(stalled.join().unwrap(), "done while the writer held");
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].1.minted, vec![Component::Audio]);
    }

    /// No engine at all: watches are finished and dropped.
    #[test]
    fn no_engine_drops_every_watch() {
        let run = Run::default();
        let mut state = MintedState::default();
        let a = fresh();
        run.start(&[("a", &a)]);
        let _ = report_minted(Some(&run), &mut state);
        mint(&a, 2);
        let reports = report_minted(None, &mut state);
        assert_eq!((reports.len(), reports[0].2), (1, true));
        assert!(state.watches.is_empty());
        assert_eq!(Arc::strong_count(&a), 2, "only the run itself holds it");
    }
}
