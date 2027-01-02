//! Which sources are being recorded (#95): starts and ends a
//! [`Recorder`](crate::iso_recorder::Recorder) per source for the control API.

use multiview_clocksys::SpawnAs as _;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use multiview_config::{Source, SourceKind};
use multiview_control::source_recording::{RecordingState, SourceRecorder, SourceRecordingView};
use multiview_control::SourceDemandLease;

use crate::iso_recorder::{Recorder, State};

/// The folder all recordings go into. Set by who runs the server and by nobody else:
/// without it nothing is recorded, and a source's own folder has to be inside it.
pub const ROOT_ENV: &str = "MULTIVIEW_RECORDING_ROOT";

/// The most sources recorded at once.
const MOST: usize = 32;

enum Entry {
    /// Being armed: its folder is looked at. The number tells one attempt from the next.
    Arming(u64),
    Running {
        recorder: Arc<Recorder>,
        /// Keeps the source running for as long as it is recorded.
        _lease: Option<Box<dyn SourceDemandLease>>,
    },
    /// Disarmed, but its writer is still at the disk.
    Ending(Arc<Recorder>),
    Refused(String),
}

/// The recordings of one run.
pub struct Recordings {
    root: Option<PathBuf>,
    entries: Mutex<HashMap<String, Entry>>,
}

fn slot() -> &'static Mutex<Option<Arc<Recordings>>> {
    static SLOT: OnceLock<Mutex<Option<Arc<Recordings>>>> = OnceLock::new();
    SLOT.get_or_init(Mutex::default)
}

/// Install (or with `None` clear) the recordings of this run for the control API.
pub fn install(recordings: Option<Arc<Recordings>>) {
    *slot().lock().unwrap_or_else(PoisonError::into_inner) = recordings;
}

/// The recordings of this run, if it can record.
#[must_use]
pub fn installed() -> Option<Arc<Recordings>> {
    slot()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

impl Recordings {
    /// Recordings below `root`; `None` records nothing.
    #[must_use]
    pub fn new(root: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            root,
            entries: Mutex::default(),
        })
    }

    /// Recordings below the folder [`ROOT_ENV`] names.
    #[must_use]
    pub fn from_environment() -> Arc<Self> {
        let root = std::env::var_os(ROOT_ENV).filter(|root| !root.is_empty());
        Self::new(root.map(PathBuf::from))
    }

    fn entries(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Start the recordings that the configuration arms, on a thread of their own.
    pub fn start_armed(self: &Arc<Self>, sources: &[Source]) {
        let armed: Vec<Source> = sources
            .iter()
            .filter(|source| source.iso.as_ref().is_some_and(|iso| iso.armed))
            .cloned()
            .collect();
        if armed.is_empty() {
            return;
        }
        let this = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("multiview-iso-start".to_owned())
            .spawn_as(multiview_clocksys::ThreadClass::Media, move || {
                for source in armed {
                    if let Err(reason) = this.arm(&source) {
                        tracing::warn!(source = %source.id, %reason, "iso recording: armed in the configuration, but nothing is recorded");
                        this.entries()
                            .entry(source.id.clone())
                            .or_insert(Entry::Refused(reason));
                    }
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "iso recording: the armed recordings could not be started");
        }
    }

    /// End every recording, all at once.
    pub fn stop_all(&self) {
        let entries = std::mem::take(&mut *self.entries());
        let recorders: Vec<_> = entries
            .into_values()
            .filter_map(|entry| match entry {
                Entry::Running { recorder, .. } | Entry::Ending(recorder) => Some(recorder),
                Entry::Arming(_) | Entry::Refused(_) => None,
            })
            .collect();
        for unfinished in Recorder::stop_all(&recorders) {
            tracing::warn!(source = %unfinished, "iso recording: the last file was left incomplete");
        }
    }

    fn start(&self, source: &Source) -> Result<Recorder, String> {
        let root = self
            .root
            .as_deref()
            .ok_or("no recording folder is set on this server")?;
        let settings = source
            .iso
            .as_ref()
            .ok_or("the source has no recording settings")?;
        if !supported(&source.kind) {
            return Err("this kind of source cannot be recorded yet".to_owned());
        }
        if settings.hevc {
            Recorder::start_hevc(source, root, settings)
        } else {
            Recorder::start(&source.id, root, settings)
        }
    }
}

/// Sources whose connection the recorder can copy.
const fn supported(kind: &SourceKind) -> bool {
    matches!(
        kind,
        SourceKind::Rtsp { .. }
            | SourceKind::Hls { .. }
            | SourceKind::Ts { .. }
            | SourceKind::Srt { .. }
            | SourceKind::Rtmp { .. }
    )
}

impl SourceRecorder for Recordings {
    fn arm(&self, source: &Source) -> Result<(), String> {
        static ATTEMPT: AtomicU64 = AtomicU64::new(0);
        let attempt = ATTEMPT.fetch_add(1, Ordering::Relaxed);
        {
            let mut entries = self.entries();
            entries
                .retain(|_, entry| !matches!(entry, Entry::Ending(recorder) if recorder.ended()));
            match entries.get(&source.id) {
                Some(Entry::Running { .. }) => return Ok(()),
                Some(Entry::Arming(_)) => return Err("it is being armed already".to_owned()),
                Some(Entry::Ending(_)) => {
                    return Err("the disk has not finished its last recording".to_owned());
                }
                Some(Entry::Refused(_)) | None => {}
            }
            let taken = entries
                .values()
                .filter(|entry| !matches!(entry, Entry::Refused(_)))
                .count();
            if taken >= MOST {
                return Err(format!("{MOST} sources are being recorded already"));
            }
            entries.insert(source.id.clone(), Entry::Arming(attempt));
        }
        // Outside the lock: the disk may not answer.
        let started = self.start(source);
        let mut entries = self.entries();
        // Disarmed or shut down in the meantime, and perhaps armed again since.
        if !matches!(entries.get(&source.id), Some(Entry::Arming(now)) if *now == attempt) {
            return Err("it was ended before it began".to_owned());
        }
        match started {
            Ok(recorder) => {
                // HEVC owns its HLS connection. Do not wake an unused layout decoder.
                let lease = if source.iso.as_ref().is_some_and(|iso| iso.hevc) {
                    None
                } else {
                    crate::source_demand::installed_control_demand()
                        .and_then(|demand| demand.session_lease(&source.id, "recording"))
                };
                entries.insert(
                    source.id.clone(),
                    Entry::Running {
                        recorder: Arc::new(recorder),
                        _lease: lease,
                    },
                );
                tracing::info!(source = %source.id, "iso recording: armed");
                Ok(())
            }
            Err(reason) => {
                entries.remove(&source.id);
                Err(reason)
            }
        }
    }

    fn disarm(&self, id: &str) {
        let recorder = {
            let mut entries = self.entries();
            match entries.remove(id) {
                Some(Entry::Running { recorder, .. } | Entry::Ending(recorder)) => {
                    entries.insert(id.to_owned(), Entry::Ending(Arc::clone(&recorder)));
                    recorder
                }
                Some(Entry::Arming(_) | Entry::Refused(_)) | None => return,
            }
        };
        // Outside the lock: the disk may not answer.
        let finished = recorder.stop();
        tracing::info!(source = %id, finished, "iso recording: ended");
        let mut entries = self.entries();
        if finished
            && matches!(entries.get(id), Some(Entry::Ending(now)) if Arc::ptr_eq(now, &recorder))
        {
            entries.remove(id);
        }
    }

    fn status(&self, id: &str) -> SourceRecordingView {
        let idle = SourceRecordingView::idle(id);
        match self.entries().get(id) {
            None => idle,
            Some(Entry::Arming(_)) => SourceRecordingView {
                state: RecordingState::Waiting,
                ..idle
            },
            Some(Entry::Refused(reason)) => SourceRecordingView {
                state: RecordingState::Refused,
                last_error: Some(reason.clone()),
                ..idle
            },
            Some(Entry::Ending(recorder)) if recorder.ended() => idle,
            Some(Entry::Running { recorder, .. } | Entry::Ending(recorder)) => {
                let status = recorder.status();
                SourceRecordingView {
                    id: idle.id,
                    state: match status.state {
                        State::Waiting => RecordingState::Waiting,
                        State::Recording => RecordingState::Recording,
                        State::DiskFull => RecordingState::DiskFull,
                        State::Failing => RecordingState::Failing,
                        State::Stuck => RecordingState::Stuck,
                        State::Stopped => RecordingState::Idle,
                    },
                    files: status.files,
                    bytes: status.bytes,
                    lost_packets: status.lost_packets,
                    audio_tracks: status.audio_tracks,
                    last_error: status.last_error,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::*;

    fn source(id: &str, extra: &serde_json::Value) -> Source {
        let mut body = serde_json::json!({
            "id": id, "kind": "hls", "url": "https://example.test/live.m3u8",
            "iso": {"segment": {"duration_seconds": 60}, "retention": {"max_segments": 5},
                    "disk": {"min_free_gib": 1, "stop_at_pct": 99}},
        });
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        serde_json::from_value(body).unwrap()
    }

    #[test]
    fn a_recording_is_armed_and_ended() {
        let dir = tempfile::tempdir().unwrap();
        let recordings = Recordings::new(Some(dir.path().to_path_buf()));
        let cam = source("rec-arm", &serde_json::json!({}));
        assert_eq!(recordings.status("rec-arm").state, RecordingState::Idle);
        recordings.arm(&cam).unwrap();
        recordings.arm(&cam).expect("a second time changes nothing");
        assert_eq!(recordings.status("rec-arm").state, RecordingState::Waiting);
        recordings.disarm("rec-arm");
        assert_eq!(recordings.status("rec-arm").state, RecordingState::Idle);
        recordings.arm(&cam).expect("it can be armed again");
        recordings.stop_all();
        assert_eq!(recordings.status("rec-arm").state, RecordingState::Idle);
    }

    #[test]
    fn what_cannot_be_recorded_is_refused_with_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        let recordings = Recordings::new(Some(dir.path().to_path_buf()));
        let refused =
            |recordings: &Recordings, source: &Source| recordings.arm(source).unwrap_err();
        let bars = source("rec-bars", &serde_json::json!({"kind": "bars"}));
        assert!(refused(&recordings, &bars).contains("kind of source"));
        let mut without = source("rec-none", &serde_json::json!({}));
        without.iso = None;
        assert!(refused(&recordings, &without).contains("no recording settings"));
        let mut outside = source("rec-out", &serde_json::json!({}));
        outside.iso.as_mut().unwrap().location = Some("/etc".to_owned());
        assert!(refused(&recordings, &outside).contains("inside"));
        assert!(refused(
            &Recordings::new(None),
            &source("rec-root", &serde_json::json!({}))
        )
        .contains("no recording folder"));
        assert_eq!(recordings.status("rec-out").state, RecordingState::Idle);
    }

    /// Disarmed on a disk that does not answer: not idle, and no second writer.
    #[test]
    fn a_recording_whose_disk_does_not_answer_is_not_called_ended() {
        let dir = tempfile::tempdir().unwrap();
        let recordings = Recordings::new(Some(dir.path().to_path_buf()));
        let cam = source("rec-stuck", &serde_json::json!({}));
        let (recorder, release) = Recorder::start_stuck("rec-stuck");
        recordings.entries().insert(
            "rec-stuck".to_owned(),
            Entry::Running {
                recorder: Arc::new(recorder),
                _lease: None,
            },
        );
        recordings.disarm("rec-stuck");
        assert_eq!(recordings.status("rec-stuck").state, RecordingState::Stuck);
        let refused = recordings.arm(&cam).unwrap_err();
        assert!(refused.contains("has not finished"), "{refused}");
        release();
        assert_eq!(recordings.status("rec-stuck").state, RecordingState::Idle);
        recordings.arm(&cam).expect("free again");
        recordings.stop_all();
    }

    /// An armed recording that does not run is never silent.
    #[test]
    fn a_configured_recording_that_cannot_run_says_so() {
        let recordings = Recordings::new(None);
        let mut cam = source("rec-config", &serde_json::json!({}));
        cam.iso.as_mut().unwrap().armed = true;
        recordings.start_armed(&[cam]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while recordings.status("rec-config").state != RecordingState::Refused {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let view = recordings.status("rec-config");
        assert!(view.last_error.unwrap().contains("no recording folder"));
    }
}
