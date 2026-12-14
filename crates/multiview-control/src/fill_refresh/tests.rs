//! Scheduler state-machine tests: injected unix-second clock, fake backend.
use super::*;
use std::collections::HashMap;

/// (player, load key, job, artifact, then).
type LoadCall = (String, String, u64, String, LoadThen);

#[derive(Default)]
struct Fake {
    /// Every submit: (principal key id, idempotency key, fill id).
    submits: Mutex<Vec<(String, String, String)>>,
    /// Idempotency key -> job id (replay returns the same job).
    keys: Mutex<HashMap<String, u64>>,
    jobs: Mutex<HashMap<u64, JobPoll>>,
    /// Every load: (player, load key, job, artifact, then).
    loads: Mutex<Vec<LoadCall>>,
    load_result: Mutex<Option<LoadPoll>>,
    ops: Mutex<HashMap<u64, LoadPoll>>,
    submit_error: Mutex<Option<String>>,
}
impl Fake {
    fn set_job(&self, job: u64, state: JobPoll) {
        self.jobs.lock().unwrap().insert(job, state);
    }
    fn submits(&self) -> Vec<(String, String, String)> {
        self.submits.lock().unwrap().clone()
    }
    fn loads(&self) -> Vec<LoadCall> {
        self.loads.lock().unwrap().clone()
    }
}
impl RefreshBackend for Fake {
    fn submit(&self, p: &Principal, key: &str, body: &CaptureBody) -> ControlResult<u64> {
        if let Some(e) = self.submit_error.lock().unwrap().clone() {
            return Err(ControlError::Conflict(e));
        }
        self.submits
            .lock()
            .unwrap()
            .push((p.key_id.clone(), key.to_owned(), body.fill_id.clone()));
        let mut keys = self.keys.lock().unwrap();
        let next = u64::try_from(keys.len()).unwrap() + 1;
        let job = *keys.entry(key.to_owned()).or_insert(next);
        self.jobs
            .lock()
            .unwrap()
            .entry(job)
            .or_insert(JobPoll::Pending);
        Ok(job)
    }
    fn job(&self, _: &Principal, job: u64) -> ControlResult<JobPoll> {
        self.jobs
            .lock()
            .unwrap()
            .get(&job)
            .cloned()
            .ok_or(ControlError::EngineBusy)
    }
    fn load(
        &self,
        _: &Principal,
        player: &str,
        key: &str,
        job: u64,
        artifact: &str,
        then: LoadThen,
    ) -> ControlResult<(u64, LoadPoll)> {
        self.loads.lock().unwrap().push((
            player.to_owned(),
            key.to_owned(),
            job,
            artifact.to_owned(),
            then,
        ));
        let state = self
            .load_result
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(LoadPoll::Pending);
        self.ops.lock().unwrap().insert(job, state.clone());
        Ok((job, state))
    }
    fn load_state(&self, _: &Principal, _: &str, op: u64) -> ControlResult<LoadPoll> {
        self.ops
            .lock()
            .unwrap()
            .get(&op)
            .cloned()
            .ok_or(ControlError::EngineBusy)
    }
}

fn body(fill: &str, player: &str) -> CaptureBody {
    serde_json::from_value(serde_json::json!({
        "fill_id": fill, "target_player": player,
        "view": {"lat":-33.9,"lon":150.4,"zoom":8,"overlay":"radar","width":1280,"height":720,"fps":10,"frames":60,"public":true},
        "terms": {"accepted": true, "version": WINDY_TERMS_VERSION}
    }))
    .unwrap()
}
fn spec(fill: &str, player: &str, minutes: u32) -> FillSpec {
    FillSpec {
        fill_id: fill.to_owned(),
        player: player.to_owned(),
        minutes,
        then: LoadThen::Resume,
        body: body(fill, player),
        owner: FillOwner::Declared,
        source: FillSource::Config,
    }
}
fn no_keys() -> PrincipalResolver {
    Arc::new(|_| None)
}
fn entry<'a>(s: &'a Scheduler, fill: &str) -> &'a Entry {
    &s.entries[fill]
}
const T0: u64 = 1_800_000_000;

#[test]
fn due_times_sit_on_a_stable_staggered_slot_grid() {
    let mut s = Scheduler::default();
    s.upsert(spec("radar", "vt-1", 5), T0, FirstDue::CurrentSlot)
        .unwrap();
    let due = entry(&s, "radar").next_due;
    assert!(
        due <= T0 && T0 - due < 300,
        "current slot starts at or before now"
    );
    assert_eq!(
        due % 300,
        offset_secs("radar", 300),
        "stable per-fill stagger"
    );
    let mut next = Scheduler::default();
    next.upsert(spec("radar", "vt-1", 5), T0, FirstDue::NextSlot)
        .unwrap();
    assert_eq!(entry(&next, "radar").next_due, due + 300);
    // The same slot is computed from anywhere inside it.
    assert_eq!(slot_at("radar", 5, due).0, slot_at("radar", 5, due + 299).0);
    assert_eq!(
        slot_at("radar", 5, due).0 + 1,
        slot_at("radar", 5, due + 300).0
    );
}

#[test]
fn upsert_rejects_out_of_range_intervals_and_foreign_bodies() {
    let mut s = Scheduler::default();
    assert!(s
        .upsert(spec("a", "vt-1", 0), T0, FirstDue::CurrentSlot)
        .is_err());
    assert!(s
        .upsert(spec("a", "vt-1", 1441), T0, FirstDue::CurrentSlot)
        .is_err());
    let mut wrong = spec("a", "vt-1", 5);
    wrong.body = body("other", "vt-1");
    assert!(s.upsert(wrong, T0, FirstDue::CurrentSlot).is_err());
    let mut wrong_player = spec("a", "vt-1", 5);
    wrong_player.body = body("a", "vt-2");
    assert!(s.upsert(wrong_player, T0, FirstDue::CurrentSlot).is_err());
}

#[test]
fn success_loads_the_new_artifact_and_schedules_the_next_slot() {
    let fake = Fake::default();
    let mut s = Scheduler::default();
    s.upsert(spec("radar", "vt-1", 5), T0, FirstDue::CurrentSlot)
        .unwrap();
    let slot_start = entry(&s, "radar").next_due;
    s.tick(T0, &fake, &no_keys());
    assert_eq!(fake.submits().len(), 1);
    assert_eq!(fake.submits()[0].0, "media-fill:radar");
    assert_eq!(
        fake.loads(),
        Vec::<LoadCall>::new(),
        "nothing touches the player before capture succeeds"
    );
    fake.set_job(
        1,
        JobPoll::Succeeded {
            artifact: "art-1".into(),
        },
    );
    s.tick(T0 + 5, &fake, &no_keys());
    let loads = fake.loads();
    assert_eq!(loads.len(), 1);
    assert_eq!(loads[0].0, "vt-1");
    assert_eq!(loads[0].2, 1);
    assert_eq!(loads[0].3, "art-1");
    assert_eq!(loads[0].4, LoadThen::Resume);
    assert_eq!(
        entry(&s, "radar").phase,
        Phase::Loading {
            job: 1,
            artifact: "art-1".into(),
            op: 1,
            deadline: T0 + 5 + LOAD_DEADLINE_SECS
        }
    );
    assert!(
        entry(&s, "radar").last_artifact_id.is_none(),
        "success is the native ACK, not admission"
    );
    fake.ops.lock().unwrap().insert(1, LoadPoll::Completed);
    s.tick(T0 + 10, &fake, &no_keys());
    let e = entry(&s, "radar");
    assert_eq!(e.phase, Phase::Idle);
    assert_eq!(e.last_artifact_id.as_deref(), Some("art-1"));
    assert_eq!(e.last_success_at, Some(T0 + 10));
    // Next due is the slot after the one the run completed in (never in the past).
    assert_eq!(e.next_due, slot_at("radar", 5, T0 + 10).1 + 300);
    assert!(e.next_due > T0 + 10 && e.next_due >= slot_start + 300);
    let st = &s.status()[0];
    assert!(!st.in_flight);
    assert_eq!(st.last_artifact_id.as_deref(), Some("art-1"));
    assert!(st.last_error.is_none());
}

#[test]
fn single_flight_no_second_job_while_one_runs() {
    let fake = Fake::default();
    let mut s = Scheduler::default();
    s.upsert(spec("radar", "vt-1", 1), T0, FirstDue::CurrentSlot)
        .unwrap();
    s.tick(T0, &fake, &no_keys());
    // Several intervals pass while the job is still pending (inside the deadline).
    for dt in [60, 120, 180, 240] {
        s.tick(T0 + dt, &fake, &no_keys());
    }
    assert_eq!(
        fake.submits().len(),
        1,
        "a running fill is never started again"
    );
    assert!(s.status()[0].in_flight);
}

#[test]
fn failure_keeps_old_clip_records_error_and_backs_off_bounded() {
    let fake = Fake::default();
    let mut s = Scheduler::default();
    s.upsert(spec("radar", "vt-1", 2), T0, FirstDue::CurrentSlot)
        .unwrap();
    // First a good run establishes the "old clip".
    s.tick(T0, &fake, &no_keys());
    *fake.load_result.lock().unwrap() = Some(LoadPoll::Completed);
    fake.set_job(
        1,
        JobPoll::Succeeded {
            artifact: "old".into(),
        },
    );
    s.tick(T0 + 1, &fake, &no_keys());
    assert_eq!(entry(&s, "radar").last_artifact_id.as_deref(), Some("old"));
    let mut now = entry(&s, "radar").next_due;
    // Now every capture fails.
    let mut backoffs = Vec::new();
    for _ in 0..4 {
        s.tick(now, &fake, &no_keys());
        let job = entry(&s, "radar").last_job.unwrap();
        fake.set_job(job, JobPoll::Failed("capture failed".into()));
        now += 1;
        s.tick(now, &fake, &no_keys());
        let e = entry(&s, "radar");
        backoffs.push(e.next_due - now);
        now = e.next_due;
    }
    assert_eq!(fake.loads().len(), 1, "a failed run never loads anything");
    let e = entry(&s, "radar");
    assert_eq!(e.last_artifact_id.as_deref(), Some("old"), "old clip kept");
    assert_eq!(e.last_error.as_deref(), Some("capture failed"));
    assert_eq!(e.failures, 4);
    assert_eq!(
        backoffs,
        vec![30, 60, 120, 120],
        "exponential, capped at the interval"
    );
}

#[test]
fn submit_refusal_and_deadlines_fail_the_run_without_loading() {
    let fake = Fake::default();
    let mut s = Scheduler::default();
    s.upsert(spec("radar", "vt-1", 10), T0, FirstDue::CurrentSlot)
        .unwrap();
    *fake.submit_error.lock().unwrap() = Some("queue full".into());
    s.tick(T0, &fake, &no_keys());
    assert_eq!(entry(&s, "radar").phase, Phase::Idle);
    assert!(entry(&s, "radar")
        .last_error
        .as_deref()
        .unwrap()
        .contains("queue full"));
    *fake.submit_error.lock().unwrap() = None;
    let now = entry(&s, "radar").next_due;
    s.tick(now, &fake, &no_keys());
    s.tick(now + CAPTURE_DEADLINE_SECS, &fake, &no_keys());
    assert_eq!(
        entry(&s, "radar").last_error.as_deref(),
        Some("capture deadline exceeded")
    );
    assert_eq!(fake.loads(), Vec::<LoadCall>::new());
}

#[test]
fn restart_inside_a_slot_replays_the_same_capture_key() {
    let first = Fake::default();
    let mut s = Scheduler::default();
    s.upsert(spec("radar", "vt-1", 5), T0, FirstDue::CurrentSlot)
        .unwrap();
    s.tick(T0, &first, &no_keys());
    // "Restart": a fresh scheduler, at the last second of the same slot.
    let restart_at = slot_at("radar", 5, T0).1 + 299;
    assert!(restart_at >= T0);
    let mut restarted = Scheduler::default();
    restarted
        .upsert(spec("radar", "vt-1", 5), restart_at, FirstDue::CurrentSlot)
        .unwrap();
    restarted.tick(restart_at, &first, &no_keys());
    let submits = first.submits();
    assert_eq!(submits.len(), 2);
    assert_eq!(
        submits[0].1, submits[1].1,
        "same (fill, slot) => same idempotency key"
    );
    assert_eq!(
        entry(&restarted, "radar").last_job,
        entry(&s, "radar").last_job,
        "the ledger replays the same job"
    );
    // The next slot uses a different key; a changed body uses a different key.
    let sp = spec("radar", "vt-1", 5);
    let (slot, _) = slot_at("radar", 5, T0);
    assert_ne!(capture_key(&sp, slot, 0), capture_key(&sp, slot + 1, 0));
    let mut changed = sp.clone();
    changed.body.view.zoom = 9;
    assert_ne!(capture_key(&sp, slot, 0), capture_key(&changed, slot, 0));
    assert_eq!(load_key(&sp, 7), load_key(&sp, 7));
}

#[test]
fn global_concurrency_is_bounded() {
    let fake = Fake::default();
    let mut s = Scheduler::new(1);
    for i in 0..5 {
        s.upsert(
            spec(&format!("f{i}"), &format!("vt-{i}"), 1),
            T0,
            FirstDue::CurrentSlot,
        )
        .unwrap();
    }
    s.tick(T0 + 60, &fake, &no_keys());
    assert_eq!(fake.submits().len(), 1);
    assert_eq!(s.in_flight(), 1);
    s.tick(T0 + 65, &fake, &no_keys());
    assert_eq!(
        fake.submits().len(),
        1,
        "no second fill starts while the cap is used"
    );
    // Finish it; the next earliest-due fill starts on the following tick.
    *fake.load_result.lock().unwrap() = Some(LoadPoll::Completed);
    fake.set_job(
        1,
        JobPoll::Succeeded {
            artifact: "a".into(),
        },
    );
    s.tick(T0 + 70, &fake, &no_keys());
    assert_eq!(fake.submits().len(), 2);
    assert_eq!(s.in_flight(), 1);
    let mut wide = Scheduler::new(2);
    for i in 0..5 {
        wide.upsert(
            spec(&format!("f{i}"), &format!("vt-{i}"), 1),
            T0,
            FirstDue::CurrentSlot,
        )
        .unwrap();
    }
    let fake2 = Fake::default();
    wide.tick(T0 + 60, &fake2, &no_keys());
    assert_eq!(fake2.submits().len(), 2);
}

#[test]
fn fill_count_is_bounded() {
    let mut s = Scheduler::default();
    for i in 0..MAX_FILLS {
        s.upsert(
            spec(&format!("f{i}"), &format!("vt-{i}"), 5),
            T0,
            FirstDue::NextSlot,
        )
        .unwrap();
    }
    assert!(s
        .upsert(spec("extra", "vt-x", 5), T0, FirstDue::NextSlot)
        .is_err());
    // Replacing an existing fill is still allowed at capacity.
    assert!(s
        .upsert(spec("f0", "vt-0", 7), T0, FirstDue::NextSlot)
        .is_ok());
}

#[test]
fn key_owned_fill_runs_as_its_key_and_stops_when_revoked_or_rescoped() {
    let fake = Fake::default();
    let mut s = Scheduler::default();
    let mut sp = spec("radar", "vt-1", 5);
    sp.owner = FillOwner::Key("op".into());
    sp.source = FillSource::Api;
    s.upsert(sp, T0, FirstDue::CurrentSlot).unwrap();
    let scoped = Arc::new(Mutex::new(Some(vec![
        "radar".to_owned(),
        "vt-1".to_owned(),
    ])));
    let scope = Arc::clone(&scoped);
    let resolve: PrincipalResolver = Arc::new(move |key| {
        (key == "op").then(|| Principal {
            key_id: "op".into(),
            role: Role::Operator,
            scoped_object_ids: scope.lock().unwrap().clone(),
            scoped_output_ids: None,
            scoped_discovery_domains: None,
        })
    });
    s.tick(T0, &fake, &resolve);
    assert_eq!(
        fake.submits()[0].0,
        "op",
        "runs as the registering key, not escalated"
    );
    // Re-scope away from the player: the in-flight run fails closed, no load.
    *scoped.lock().unwrap() = Some(vec!["radar".to_owned()]);
    fake.set_job(
        1,
        JobPoll::Succeeded {
            artifact: "a".into(),
        },
    );
    s.tick(T0 + 5, &fake, &resolve);
    assert_eq!(fake.loads(), Vec::<LoadCall>::new());
    assert!(entry(&s, "radar")
        .last_error
        .as_deref()
        .unwrap()
        .contains("forbidden"));
    // A revoked key never submits.
    let none = no_keys();
    let now = entry(&s, "radar").next_due;
    s.tick(now, &fake, &none);
    assert_eq!(fake.submits().len(), 1);
}

#[test]
fn declared_principal_is_least_privilege() {
    let p = declared_principal("radar", "vt-1");
    assert_eq!(p.role, Role::Operator);
    assert!(authorize_object(&p, "radar").is_ok());
    assert!(authorize_object(&p, "vt-1").is_ok());
    assert!(authorize_object(&p, "vt-2").is_err());
    assert!(crate::auth::authorize_output(&p, "program").is_err());
}

#[test]
fn removed_fill_never_loads_its_in_flight_capture() {
    let fake = Fake::default();
    let mut s = Scheduler::default();
    s.upsert(spec("radar", "vt-1", 5), T0, FirstDue::CurrentSlot)
        .unwrap();
    s.tick(T0, &fake, &no_keys());
    assert!(s.remove("radar"));
    fake.set_job(
        1,
        JobPoll::Succeeded {
            artifact: "a".into(),
        },
    );
    s.tick(T0 + 5, &fake, &no_keys());
    assert_eq!(fake.loads(), Vec::<LoadCall>::new());
    assert!(s.status().is_empty());
}

#[test]
fn config_fill_maps_to_a_capture_body() {
    let toml = r#"
id = "syd-radar"
player = "vt-1"
kind = "web_capture"
template = "windy"
refresh = { mode = "interval", minutes = 5 }
[view]
width = 1920
height = 1080
[view.params]
overlay = "radar"
lat = -33.946
lon = 150.370
zoom = 10
[terms]
user = "operator@example.com"
accepted_at = "2026-11-07T00:00:00Z"
template = "windy"
terms_version = "2023-09-01"
"#;
    let fill: multiview_config::MediaFill = toml::from_str(toml).unwrap();
    let sp = spec_from_config(&fill).unwrap();
    assert_eq!(sp.minutes, 5);
    assert_eq!(sp.owner, FillOwner::Declared);
    assert_eq!(sp.body.fill_id, "syd-radar");
    assert_eq!(sp.body.target_player.as_deref(), Some("vt-1"));
    assert_eq!(sp.body.view.zoom, 10);
    assert_eq!(sp.body.view.width, 1920);
    assert_eq!(sp.body.view.capture, Some(CaptureMode::Steps));
    assert!(sp.body.view.public);
    let history = toml.replace(
        "zoom = 10",
        "zoom = 10\nhistory_minutes = 120\nforecast_minutes = 0",
    );
    let requested = |src: &str| spec_from_config(&toml::from_str(src).unwrap());
    assert!(requested(&history).is_err());
    let premium = history.replace("zoom = 10", "zoom = 10\npremium = true");
    assert!(!requested(&premium).unwrap().body.view.public);
    assert!(requested(&premium.replace("premium = true", "premium = 1")).is_err());
    let forecast_toml = toml.replace(
        "overlay = \"radar\"",
        "overlay = \"temp\"\nmodel = \"ecmwf\"\nhistory_minutes = 0\nforecast_minutes = 180",
    );
    let forecast: multiview_config::MediaFill = toml::from_str(&forecast_toml).unwrap();
    let mapped = spec_from_config(&forecast).unwrap();
    assert_eq!(mapped.body.view.model.as_deref(), Some("ecmwf"));
    assert_eq!(mapped.body.view.history_minutes, Some(0));
    assert_eq!(mapped.body.view.forecast_minutes, Some(180));
    for bad in ["-1", "4294967296", "1.5", "\"60\""] {
        let invalid = forecast_toml.replace(
            "forecast_minutes = 180",
            &format!("forecast_minutes = {bad}"),
        );
        let invalid: multiview_config::MediaFill = toml::from_str(&invalid).unwrap();
        assert!(spec_from_config(&invalid).is_err());
    }
    let mut one_shot = fill.clone();
    one_shot.refresh = multiview_config::FillRefresh::OneShot;
    assert!(spec_from_config(&one_shot).is_err());
}

#[test]
fn terminal_failure_retries_in_the_same_slot_with_a_new_job() {
    let fake = Fake::default();
    let mut s = Scheduler::default();
    // A long interval: the back-off retry lands inside the same slot.
    s.upsert(spec("radar", "vt-1", 60), T0, FirstDue::CurrentSlot)
        .unwrap();
    let slot_start = entry(&s, "radar").next_due;
    let now = slot_start.max(T0);
    s.tick(now, &fake, &no_keys());
    fake.set_job(1, JobPoll::Failed("capture failed".into()));
    s.tick(now + 1, &fake, &no_keys());
    let retry = entry(&s, "radar").next_due;
    assert_eq!(retry, now + 1 + BACKOFF_BASE_SECS);
    assert_eq!(
        slot_at("radar", 60, retry).0,
        slot_at("radar", 60, now).0,
        "same slot"
    );
    s.tick(retry, &fake, &no_keys());
    let submits = fake.submits();
    assert_eq!(submits.len(), 2);
    assert_ne!(
        submits[0].1, submits[1].1,
        "a definite failure gets a new identity"
    );
    assert_eq!(
        entry(&s, "radar").last_job,
        Some(2),
        "a NEW job is admitted, not the failed replay"
    );
    // The retry succeeds and loads the new artifact.
    *fake.load_result.lock().unwrap() = Some(LoadPoll::Completed);
    fake.set_job(
        2,
        JobPoll::Succeeded {
            artifact: "fresh".into(),
        },
    );
    s.tick(retry + 5, &fake, &no_keys());
    assert_eq!(
        entry(&s, "radar").last_artifact_id.as_deref(),
        Some("fresh")
    );
    // Identities stay deterministic: a restart re-derives the same keys.
    let sp = spec("radar", "vt-1", 60);
    let (slot, _) = slot_at("radar", 60, now);
    assert_eq!(submits[0].1, capture_key(&sp, slot, 0));
    assert_eq!(submits[1].1, capture_key(&sp, slot, 1));
}

#[test]
fn uncertain_outcome_retries_the_same_identity() {
    let fake = Fake::default();
    let mut s = Scheduler::default();
    s.upsert(spec("radar", "vt-1", 60), T0, FirstDue::CurrentSlot)
        .unwrap();
    let now = entry(&s, "radar").next_due.max(T0);
    s.tick(now, &fake, &no_keys());
    fake.set_job(1, JobPoll::Uncertain("capture uncertain".into()));
    s.tick(now + 1, &fake, &no_keys());
    let retry = entry(&s, "radar").next_due;
    s.tick(retry, &fake, &no_keys());
    let submits = fake.submits();
    assert_eq!(submits.len(), 2);
    assert_eq!(
        submits[0].1, submits[1].1,
        "never a second browser for an unknown outcome"
    );
}

#[test]
fn replacement_during_capture_is_staged_until_the_run_ends() {
    let fake = Fake::default();
    let mut s = Scheduler::default();
    s.upsert(spec("radar", "vt-1", 5), T0, FirstDue::CurrentSlot)
        .unwrap();
    s.tick(T0, &fake, &no_keys());
    // Replace with a different player, landing intent and owner mid-capture.
    let mut next = spec("radar", "vt-2", 10);
    next.then = LoadThen::Cue;
    next.owner = FillOwner::Key("op".into());
    next.source = FillSource::Api;
    s.upsert(next, T0 + 1, FirstDue::NextSlot).unwrap();
    assert!(s.status()[0].update_pending);
    assert_eq!(
        s.status()[0].player,
        "vt-1",
        "the run keeps its admitted spec"
    );
    assert_eq!(
        s.players("radar").unwrap(),
        vec!["vt-1".to_owned(), "vt-2".to_owned()]
    );
    *fake.load_result.lock().unwrap() = Some(LoadPoll::Completed);
    fake.set_job(
        1,
        JobPoll::Succeeded {
            artifact: "a".into(),
        },
    );
    s.tick(T0 + 5, &fake, &no_keys());
    let loads = fake.loads();
    assert_eq!(loads.len(), 1);
    assert_eq!(
        loads[0].0, "vt-1",
        "the old capture never lands on the new player"
    );
    assert_eq!(
        loads[0].4,
        LoadThen::Resume,
        "nor with the new landing intent"
    );
    let st = &s.status()[0];
    assert!(!st.update_pending);
    assert_eq!(st.player, "vt-2");
    assert_eq!(st.minutes, 10);
    assert_eq!(st.source, FillSource::Api);
    assert!(!st.persistent);
}

#[test]
fn replacement_during_load_is_staged_until_the_run_ends() {
    let fake = Fake::default();
    let mut s = Scheduler::default();
    s.upsert(spec("radar", "vt-1", 5), T0, FirstDue::CurrentSlot)
        .unwrap();
    s.tick(T0, &fake, &no_keys());
    fake.set_job(
        1,
        JobPoll::Succeeded {
            artifact: "a".into(),
        },
    );
    s.tick(T0 + 5, &fake, &no_keys());
    assert_eq!(s.status()[0].phase, "loading");
    s.upsert(spec("radar", "vt-2", 5), T0 + 6, FirstDue::NextSlot)
        .unwrap();
    // The load is polled on the ORIGINAL player and its failure is the old run's.
    fake.ops
        .lock()
        .unwrap()
        .insert(1, LoadPoll::Failed("native load failed".into()));
    s.tick(T0 + 10, &fake, &no_keys());
    let st = &s.status()[0];
    assert_eq!(st.player, "vt-2");
    assert!(!st.update_pending);
    assert!(!st.in_flight);
    assert_eq!(fake.loads().len(), 1);
    assert_eq!(fake.loads()[0].0, "vt-1");
}

#[test]
fn idle_replacement_applies_immediately() {
    let mut s = Scheduler::default();
    s.upsert(spec("radar", "vt-1", 5), T0, FirstDue::NextSlot)
        .unwrap();
    s.upsert(spec("radar", "vt-2", 5), T0, FirstDue::NextSlot)
        .unwrap();
    assert_eq!(s.status()[0].player, "vt-2");
    assert!(!s.status()[0].update_pending);
    assert_eq!(s.players("radar").unwrap(), vec!["vt-2".to_owned()]);
}

fn api_spec(fill: &str, player: &str, minutes: u32) -> FillSpec {
    FillSpec {
        owner: FillOwner::Key("key-ops".into()),
        source: FillSource::Api,
        ..spec(fill, player, minutes)
    }
}
#[allow(clippy::unnecessary_wraps)]
fn any_player(_: &FillSpec) -> Result<(), String> {
    Ok(())
}
/// The one evidence file `<store>.<kind>-<now>-<random>/<store>` in `dir`.
fn evidence(dir: &std::path::Path, kind: &str, now: u64) -> std::path::PathBuf {
    let prefix = format!("{STORE_FILE}.{kind}-{now}-");
    let mut found: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&prefix)
        })
        .collect();
    assert_eq!(found.len(), 1, "{found:?}");
    found.pop().unwrap().join(STORE_FILE)
}
fn store_dir() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(STORE_FILE);
    (dir, path)
}

#[test]
fn an_api_schedule_survives_a_restart_and_is_due_at_once() {
    let (_dir, path) = store_dir();
    let mut before = Scheduler::default();
    before.attach_store(path.clone(), T0, &any_player);
    before
        .put_api(api_spec("vt-vt-1-windy", "vt-1", 5), T0, FirstDue::NextSlot)
        .unwrap();
    assert!(before.status()[0].persistent);
    drop(before);

    // A restart much later: the schedule is back, with its owner and intent,
    // and due in the slot containing boot so the idle player refills now.
    let boot = T0 + 7_777;
    let mut after = Scheduler::default();
    after.attach_store(path, boot, &any_player);
    let e = entry(&after, "vt-vt-1-windy");
    assert_eq!(e.spec.player, "vt-1");
    assert_eq!(e.spec.minutes, 5);
    assert_eq!(e.spec.then, LoadThen::Resume);
    assert_eq!(e.spec.source, FillSource::Api);
    assert_eq!(e.spec.owner, FillOwner::Key("key-ops".into()));
    assert!(e.next_due <= boot && boot < e.next_due + 300);
    let fake = Fake::default();
    let keys: PrincipalResolver = Arc::new(|k| {
        (k == "key-ops").then(|| Principal {
            key_id: k.to_owned(),
            role: Role::Operator,
            scoped_object_ids: None,
            scoped_output_ids: None,
            scoped_discovery_domains: None,
        })
    });
    after.tick(boot, &fake, &keys);
    assert_eq!(
        fake.submits().len(),
        1,
        "the restored schedule runs at boot"
    );
    assert_eq!(fake.submits()[0].0, "key-ops", "as its registering key");
}

#[test]
fn a_deleted_api_schedule_stays_deleted_after_a_restart() {
    let (_dir, path) = store_dir();
    let mut s = Scheduler::default();
    s.attach_store(path.clone(), T0, &any_player);
    s.put_api(api_spec("a", "vt-1", 5), T0, FirstDue::NextSlot)
        .unwrap();
    s.put_api(api_spec("b", "vt-2", 5), T0, FirstDue::NextSlot)
        .unwrap();
    assert!(s.delete_api("a").unwrap());
    assert!(!s.delete_api("a").unwrap());
    let mut after = Scheduler::default();
    after.attach_store(path, T0 + 60, &any_player);
    let ids: Vec<_> = after.status().into_iter().map(|st| st.fill_id).collect();
    assert_eq!(ids, ["b"]);
}

#[test]
fn a_replacement_staged_behind_a_running_capture_is_what_gets_stored() {
    let (_dir, path) = store_dir();
    let fake = Fake::default();
    let keys: PrincipalResolver = Arc::new(|k| {
        Some(Principal {
            key_id: k.to_owned(),
            role: Role::Operator,
            scoped_object_ids: None,
            scoped_output_ids: None,
            scoped_discovery_domains: None,
        })
    });
    let mut s = Scheduler::default();
    s.attach_store(path.clone(), T0, &any_player);
    s.put_api(api_spec("radar", "vt-1", 5), T0, FirstDue::CurrentSlot)
        .unwrap();
    s.tick(T0, &fake, &keys);
    assert!(s.in_flight() > 0);
    s.put_api(api_spec("radar", "vt-1", 15), T0 + 1, FirstDue::NextSlot)
        .unwrap();
    let mut after = Scheduler::default();
    after.attach_store(path, T0 + 2, &any_player);
    assert_eq!(entry(&after, "radar").spec.minutes, 15);
}

#[test]
fn a_failed_store_write_rejects_the_change_and_keeps_the_running_schedule() {
    let (dir, path) = store_dir();
    let mut s = Scheduler::default();
    s.attach_store(path, T0, &any_player);
    s.put_api(api_spec("radar", "vt-1", 5), T0, FirstDue::NextSlot)
        .unwrap();
    // The state directory disappears: nothing can be stored any more.
    std::fs::remove_dir_all(dir.path()).unwrap();
    let err = s
        .put_api(api_spec("radar", "vt-1", 30), T0, FirstDue::NextSlot)
        .unwrap_err();
    assert!(matches!(err, ControlError::Repository(_)));
    assert_eq!(entry(&s, "radar").spec.minutes, 5, "not applied unsaved");
    assert!(s.delete_api("radar").is_err());
    assert!(s.entries.contains_key("radar"), "not removed unsaved");
}

#[test]
fn a_corrupt_store_is_set_aside_not_overwritten() {
    let (dir, path) = store_dir();
    std::fs::write(&path, b"{not json").unwrap();
    let mut s = Scheduler::default();
    s.attach_store(path.clone(), T0, &any_player);
    assert!(s.status().is_empty());
    let kept = evidence(dir.path(), "corrupt", T0);
    assert_eq!(std::fs::read(&kept).unwrap(), b"{not json");
    s.put_api(api_spec("radar", "vt-1", 5), T0, FirstDue::NextSlot)
        .unwrap();
    assert!(path.exists());
}

#[test]
fn a_config_fill_wins_over_a_stored_api_schedule_of_the_same_id() {
    let (_dir, path) = store_dir();
    let mut s = Scheduler::default();
    s.attach_store(path.clone(), T0, &any_player);
    s.put_api(api_spec("radar", "vt-9", 5), T0, FirstDue::NextSlot)
        .unwrap();
    let mut after = Scheduler::default();
    after
        .upsert(spec("radar", "vt-1", 10), T0, FirstDue::CurrentSlot)
        .unwrap();
    after.attach_store(path, T0, &any_player);
    let e = entry(&after, "radar");
    assert_eq!(e.spec.source, FillSource::Config);
    assert_eq!(e.spec.player, "vt-1");
}

#[test]
fn without_a_store_api_schedules_are_refused_not_kept_in_memory() {
    let mut s = Scheduler::default();
    let err = s
        .put_api(api_spec("radar", "vt-1", 5), T0, FirstDue::NextSlot)
        .unwrap_err();
    assert!(matches!(err, ControlError::Conflict(_)));
    assert!(s.status().is_empty());
}

#[test]
fn an_unreadable_store_is_set_aside_before_any_write() {
    let (dir, path) = store_dir();
    // A directory where the file belongs: reading it fails (EISDIR).
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("evidence"), b"keep").unwrap();
    let mut s = Scheduler::default();
    s.attach_store(path.clone(), T0, &any_player);
    let kept = evidence(dir.path(), "corrupt", T0);
    assert_eq!(std::fs::read(kept.join("evidence")).unwrap(), b"keep");
    s.put_api(api_spec("radar", "vt-1", 5), T0, FirstDue::NextSlot)
        .unwrap();
    assert!(path.is_file());
}

// Blocks the rename with directory permissions, which only unix enforces so.
#[cfg(unix)]
#[test]
fn a_store_that_cannot_be_set_aside_is_not_attached_and_not_overwritten() {
    use std::os::unix::fs::PermissionsExt as _;
    let (dir, path) = store_dir();
    std::fs::write(&path, b"{not json").unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
    // Root ignores directory permissions; the rename would then succeed.
    let rename_blocked = std::fs::File::create(dir.path().join("probe")).is_err();
    let mut s = Scheduler::default();
    s.attach_store(path.clone(), T0, &any_player);
    let refused = s.put_api(api_spec("radar", "vt-1", 5), T0, FirstDue::NextSlot);
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    if rename_blocked {
        assert!(matches!(refused, Err(ControlError::Conflict(_))));
        assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
    }
}

#[test]
fn stored_records_that_no_longer_validate_are_kept_aside_not_restored() {
    let (dir, path) = store_dir();
    let mut s = Scheduler::default();
    s.attach_store(path.clone(), T0, &any_player);
    for (fill, player) in [("good", "vt-1"), ("gone", "vt-gone"), ("stale", "vt-1")] {
        s.put_api(api_spec(fill, player, 5), T0, FirstDue::NextSlot)
            .unwrap();
    }
    // Tamper "stale" into an old-terms record that still deserializes.
    let mut doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for f in doc["fills"].as_array_mut().unwrap() {
        if f["fill_id"] == "stale" {
            f["capture"]["terms"]["version"] = "windy-1999-01-01".into();
        }
    }
    std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();

    let mut after = Scheduler::default();
    let live = |spec: &FillSpec| {
        if spec.player == "vt-gone" {
            Err("target player vt-gone no longer exists".to_owned())
        } else {
            Ok(())
        }
    };
    after.attach_store(path, T0 + 60, &live);
    let ids: Vec<_> = after.status().into_iter().map(|st| st.fill_id).collect();
    assert_eq!(ids, ["good"]);
    let rejected: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence(dir.path(), "rejected", T0 + 60)).unwrap())
            .unwrap();
    let mut kept: Vec<_> = rejected["fills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["fill_id"].as_str().unwrap().to_owned())
        .collect();
    kept.sort();
    assert_eq!(kept, ["gone", "stale"]);
}

#[test]
fn a_write_visible_but_not_synced_is_applied_but_never_acknowledged_as_saved() {
    fn renamed_then_sync_failed(
        path: &std::path::Path,
        text: &str,
    ) -> Result<(), crate::boot_model::AtomicWriteError> {
        std::fs::write(path, text).unwrap();
        Err(crate::boot_model::AtomicWriteError::AfterRename(
            std::io::Error::other("fsync"),
        ))
    }
    let (_dir, path) = store_dir();
    let mut s = Scheduler::default();
    s.attach_store(path.clone(), T0, &any_player);
    s.put_api(api_spec("a", "vt-1", 5), T0, FirstDue::NextSlot)
        .unwrap();
    s.write = renamed_then_sync_failed;
    let put = s.put_api(api_spec("b", "vt-1", 5), T0, FirstDue::NextSlot);
    assert!(
        matches!(put, Err(ControlError::CommitIndeterminate(_))),
        "an un-synced write is never answered as saved"
    );
    let del = s.delete_api("a");
    assert!(matches!(del, Err(ControlError::CommitIndeterminate(_))));
    // Applied in memory, so memory matches what a restart would load...
    let live: Vec<_> = s.status().into_iter().map(|st| st.fill_id).collect();
    assert_eq!(live, ["b"]);
    // ...but not reported durable while the sync is unconfirmed.
    assert!(s.status().iter().all(|st| !st.persistent));
    s.resync();
    assert!(s.status().iter().all(|st| !st.persistent), "still failing");
    let mut after = Scheduler::default();
    after.attach_store(path, T0 + 60, &any_player);
    let restored: Vec<_> = after.status().into_iter().map(|st| st.fill_id).collect();
    assert_eq!(restored, live, "a restart applies exactly what was running");

    // Once a sync succeeds (the scheduler retries every tick), it is durable.
    s.write = crate::boot_model::write_atomic_checked;
    s.resync();
    assert!(s.status().iter().all(|st| st.persistent));
}

#[test]
fn quarantine_never_overwrites_earlier_evidence() {
    let (dir, path) = store_dir();
    // Two corrupt stores found in the same boot second (or after a clock
    // step back) must both be kept.
    for body in [&b"{first"[..], &b"{second"[..]] {
        std::fs::write(&path, body).unwrap();
        let mut s = Scheduler::default();
        s.attach_store(path.clone(), T0, &any_player);
    }
    let prefix = format!("{STORE_FILE}.corrupt-{T0}-");
    let mut kept: Vec<Vec<u8>> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&prefix)
        })
        .map(|p| std::fs::read(p.join(STORE_FILE)).unwrap())
        .collect();
    kept.sort();
    assert_eq!(kept, [b"{first".to_vec(), b"{second".to_vec()]);
}

/// Every racer asks for the same evidence names in the same order, so they
/// collide on purpose.
fn colliding_names() -> impl FnMut() -> String {
    let mut next = 0;
    move || {
        next += 1;
        next.to_string()
    }
}

/// Eight threads keep evidence at once with colliding names, each placing its
/// own content with `place(id, to)`. Every racer must keep its own.
fn race_keep_evidence(
    kind: &str,
    place: impl Fn(usize, &std::path::Path) -> std::io::Result<()> + Sync,
) {
    const RACERS: usize = 8;
    for _ in 0..50 {
        let (_dir, path) = store_dir();
        let start = std::sync::Barrier::new(RACERS);
        let kept: Vec<_> = std::thread::scope(|scope| {
            let racers: Vec<_> = (0..RACERS)
                .map(|id| {
                    let (start, path, place) = (&start, &path, &place);
                    scope.spawn(move || {
                        start.wait();
                        let kept =
                            keep_evidence(path, kind, T0, colliding_names(), |to| place(id, to));
                        (id, kept.unwrap())
                    })
                })
                .collect();
            racers.into_iter().map(|r| r.join().unwrap()).collect()
        });
        for (id, path) in kept {
            assert_eq!(std::fs::read_to_string(path).unwrap(), id.to_string());
        }
    }
}

#[test]
fn concurrent_corrupt_quarantines_all_keep_their_evidence() {
    let sources = tempfile::tempdir().unwrap();
    race_keep_evidence("corrupt", |id, to| {
        let from = sources.path().join(format!("source-{id}"));
        std::fs::write(&from, id.to_string())?;
        rename_no_replace(&from, to)
    });
}

#[test]
fn concurrent_rejected_records_all_keep_their_evidence() {
    race_keep_evidence("rejected", |id, to| write_no_replace(to, &id.to_string()));
}

/// A file planted at the final evidence path after the directory is reserved
/// (the window between `mkdir` and placement) is never replaced: placement
/// fails, and the planted file and the source are both intact.
#[test]
fn a_file_planted_after_the_reservation_is_never_replaced() {
    for kind in ["corrupt", "rejected"] {
        let (_dir, path) = store_dir();
        std::fs::write(&path, b"store").unwrap();
        let kept = keep_evidence(&path, kind, T0, colliding_names(), |to| {
            std::fs::write(to, b"planted").unwrap();
            if kind == "corrupt" {
                rename_no_replace(&path, to)
            } else {
                write_no_replace(to, "rejected records")
            }
        });
        let err = kept.unwrap_err();
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::AlreadyExists,
            "{kind}: {err}"
        );
        let planted = path
            .with_file_name(format!("{STORE_FILE}.{kind}-{T0}-1"))
            .join(STORE_FILE);
        assert_eq!(std::fs::read(planted).unwrap(), b"planted", "{kind}");
        assert_eq!(std::fs::read(&path).unwrap(), b"store", "{kind}");
    }
}

/// A store that is a directory (unreadable as a file) is moved aside whole,
/// and an existing target is refused.
#[test]
fn rename_no_replace_moves_a_directory_and_refuses_an_existing_target() {
    let dir = tempfile::tempdir().unwrap();
    let (from, to, taken) = (
        dir.path().join("a"),
        dir.path().join("b"),
        dir.path().join("c"),
    );
    std::fs::create_dir(&from).unwrap();
    std::fs::write(from.join("x"), b"keep").unwrap();
    std::fs::write(&taken, b"earlier").unwrap();
    let err = rename_no_replace(&from, &taken).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&taken).unwrap(), b"earlier");
    rename_no_replace(&from, &to).unwrap();
    assert_eq!(std::fs::read(to.join("x")).unwrap(), b"keep");
}

#[test]
fn quarantine_refuses_rather_than_replacing_a_taken_name() {
    let (dir, path) = store_dir();
    std::fs::write(&path, b"new").unwrap();
    let taken = dir.path().join(format!("{STORE_FILE}.corrupt-{T0}-x"));
    std::fs::write(&taken, b"earlier").unwrap();
    let kept = keep_evidence(
        &path,
        "corrupt",
        T0,
        || "x".into(),
        |to| rename_no_replace(&path, to),
    );
    assert!(kept.is_err());
    assert_eq!(std::fs::read(&taken).unwrap(), b"earlier");
    assert_eq!(std::fs::read(&path).unwrap(), b"new");
}
