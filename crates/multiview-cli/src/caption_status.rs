//! Why a source that asks for captions can show none (#1025).
//!
//! Captions are best-effort: when the linked `FFmpeg` has no decoder for them the
//! picture carries on and only the log said why. This keeps the current reason
//! per source so the control plane can report it. The ingest thread writes it
//! when it opens the source; the health and source-status routes read it. The
//! output clock does neither (invariants #1 and #10).
//!
//! Each entry belongs to one source lifecycle. A worker left over from before an
//! edit still holds the old number, so it can neither set nor clear a reason.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use multiview_ffmpeg::{CaptionSource, FfmpegError};

struct Entry {
    lifecycle: u64,
    reason: Option<String>,
}

fn registry() -> MutexGuard<'static, HashMap<String, Entry>> {
    static REASONS: OnceLock<Mutex<HashMap<String, Entry>>> = OnceLock::new();
    REASONS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Start `lifecycle` of source `id` with no known problem. An older lifecycle
/// than the current one changes nothing.
pub fn begin(id: &str, lifecycle: u64) {
    let mut map = registry();
    if map.get(id).is_none_or(|entry| entry.lifecycle <= lifecycle) {
        let reason = None;
        map.insert(id.to_owned(), Entry { lifecycle, reason });
    }
}

/// Record why captions are unavailable, or `None` once a decoder opened.
/// Ignored unless `lifecycle` is the source's current one.
pub fn record(id: &str, lifecycle: u64, reason: Option<String>) {
    if let Some(entry) = registry().get_mut(id) {
        if entry.lifecycle == lifecycle {
            entry.reason = reason;
        }
    }
}

/// Forget source `id` (it was removed).
pub fn forget(id: &str) {
    registry().remove(id);
}

/// Why source `id` can show no captions, when that is known.
#[must_use]
pub fn reason(id: &str) -> Option<String> {
    registry().get(id).and_then(|entry| entry.reason.clone())
}

/// The name an operator knows a caption format by.
const fn format_name(source: &CaptionSource) -> &'static str {
    match source {
        CaptionSource::Teletext { .. } => "DVB teletext",
        CaptionSource::DvbSubtitle => "DVB subtitles",
        CaptionSource::EmbeddedCc { .. } => "CEA-608 closed captions",
        CaptionSource::WebVtt => "WebVTT",
        CaptionSource::SubRip => "SubRip",
        CaptionSource::MovText => "MP4 timed text",
        CaptionSource::Ass => "ASS",
        _ => "these captions",
    }
}

/// The reason for a decoder that did not open. Fixed text only: the underlying
/// error stays in the log.
#[must_use]
pub fn decoder_reason(source: &CaptionSource, error: &FfmpegError) -> String {
    let format = format_name(source);
    match error {
        FfmpegError::CodecNotFound(_) => {
            format!("this build of FFmpeg has no decoder for {format}")
        }
        _ => format!("the {format} decoder did not start"),
    }
}

/// The reason for a subtitle track the chosen caption setting cannot use.
/// `codec` is `FFmpeg`'s own name for the track's format.
#[must_use]
pub fn track_reason(codec: &str) -> String {
    format!("the subtitle track is {codec}, which this caption setting cannot show")
}

/// The reason when no subtitle track is the one asked for.
#[must_use]
pub const fn missing_track_reason() -> &'static str {
    "no matching subtitle track was found"
}

/// The reason for an embedded-caption field that cannot be shown.
#[must_use]
pub fn field_reason() -> String {
    "the chosen caption field cannot be decoded; CEA-608 fields cc1 to cc4 can".to_owned()
}

/// Record that source `id` asks for one particular caption track and nothing was
/// connected for it. Keeps a more specific reason already recorded. `auto` is not
/// a fault: many sources carry no captions.
pub fn nothing_connected(source: &multiview_config::Source, lifecycle: u64) {
    use multiview_config::{schema::CaptionSelector, SourceKind};
    let chosen = matches!(
        source.captions,
        Some(
            CaptionSelector::TeletextPage { .. }
                | CaptionSelector::Track { .. }
                | CaptionSelector::Sidecar { .. }
        )
    );
    if !chosen || reason(&source.id).is_some() {
        return;
    }
    let reason = match source.kind {
        _ if matches!(source.captions, Some(CaptionSelector::Sidecar { .. })) => {
            "caption files chosen on a source are not read yet"
        }
        SourceKind::Hls { .. } => missing_track_reason(),
        _ => "caption tracks inside this kind of source are not read yet",
    };
    record(&source.id, lifecycle, Some(reason.to_owned()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_lasts_until_a_decoder_opens_or_the_source_goes() {
        let id = "caption-status-lasts";
        begin(id, 1);
        assert_eq!(reason(id), None);
        record(id, 1, Some("no decoder".to_owned()));
        assert_eq!(reason(id).as_deref(), Some("no decoder"));
        record(id, 1, None);
        assert_eq!(reason(id), None);
        record(id, 1, Some("again".to_owned()));
        forget(id);
        assert_eq!(reason(id), None);
        record(id, 1, Some("late".to_owned()));
        assert_eq!(
            reason(id),
            None,
            "a worker outliving its source adds nothing"
        );
    }

    #[test]
    fn a_worker_from_before_an_edit_changes_nothing() {
        let id = "caption-status-fence";
        begin(id, 5);
        begin(id, 6);
        record(id, 5, Some("old".to_owned()));
        assert_eq!(reason(id), None);
        record(id, 6, Some("current".to_owned()));
        record(id, 5, None);
        begin(id, 5);
        assert_eq!(reason(id).as_deref(), Some("current"));
        begin(id, 7);
        assert_eq!(reason(id), None, "an edit starts clean");
        forget(id);
    }

    #[test]
    fn a_chosen_track_that_connects_to_nothing_is_reported_but_auto_is_not() {
        let source = |id: &str, captions: serde_json::Value| -> multiview_config::Source {
            serde_json::from_value(serde_json::json!({
                "id": id, "kind": "rtsp", "url": "rtsp://[::1]/live", "captions": captions
            }))
            .expect("source")
        };
        let page = serde_json::json!({"mode": "teletext_page", "page": 801});
        let chosen = source("caption-status-chosen", page);
        begin(&chosen.id, 1);
        nothing_connected(&chosen, 1);
        assert_eq!(
            reason(&chosen.id).as_deref(),
            Some("caption tracks inside this kind of source are not read yet")
        );
        record(&chosen.id, 1, Some("specific".to_owned()));
        nothing_connected(&chosen, 1);
        assert_eq!(reason(&chosen.id).as_deref(), Some("specific"));

        let file = serde_json::json!({"mode": "sidecar", "path": "/captions/a.srt"});
        let sidecar = source("caption-status-sidecar", file);
        begin(&sidecar.id, 1);
        nothing_connected(&sidecar, 1);
        assert_eq!(
            reason(&sidecar.id).as_deref(),
            Some("caption files chosen on a source are not read yet")
        );
        forget(&sidecar.id);

        let auto = source("caption-status-auto", serde_json::json!({"mode": "auto"}));
        begin(&auto.id, 1);
        nothing_connected(&auto, 1);
        assert_eq!(reason(&auto.id), None);
        forget(&chosen.id);
        forget(&auto.id);
    }

    #[test]
    fn a_missing_decoder_is_named_the_way_operators_know_it() {
        let missing = FfmpegError::CodecNotFound("libzvbi_teletextdec");
        assert_eq!(
            decoder_reason(&CaptionSource::Teletext { page: Some(801) }, &missing),
            "this build of FFmpeg has no decoder for DVB teletext"
        );
    }
}
