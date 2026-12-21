//! HLS / LL-HLS playlist generation (pure text).
//!
//! Per ADR-0007, Multiview is CMAF-first and builds the Apple Low-Latency HLS tag
//! layer in-house (`FFmpeg`'s `hls` muxer cannot emit it). This module owns the
//! **text generation** only:
//!
//! - [`MediaPlaylist`] — a media playlist with a sliding window, discontinuity
//!   handling, and the full LL-HLS tag set (`EXT-X-PART`, `EXT-X-PART-INF`,
//!   `EXT-X-SERVER-CONTROL`, `EXT-X-PRELOAD-HINT`, `EXT-X-RENDITION-REPORT`).
//! - [`MasterPlaylist`] — a multivariant playlist of [`VariantStream`]s.
//! - [`LivePlaylist`] — the HLS-0/HLS-1 rolling **live** driver (ADR-0032):
//!   windows + atomically publishes the `.m3u8` on each closed segment and prunes
//!   the evicted `.ts` from disk. The only part of this module that performs I/O
//!   (filesystem only — no native dependency).
//! - [`http`] — the **delivery surface** (ADR-0032 §6, DEV-D1): an axum router
//!   serving an output directory's playlists/segments/init with explicit
//!   Content-Type, the Cache-Control tiers, Range/206, and Origin-reflecting
//!   CORS (a Cast receiver fetches cross-origin from a Google origin; every
//!   browser player benefits identically). Pure Rust, default build.
//!
//! - [`cmaf`] / [`cast`] / [`cast_check`] — the pure-Rust CMAF box writer, the
//!   Cast packager built on it (HLS with fMP4 segments, separate video and
//!   audio renditions, 2 s segments, 10-segment window) and the strict
//!   validator that reads such a directory back as a player would.
//!
//! The LL-HLS CMAF segmenter and the blocking-reload LL-HLS origin (held GETs) live
//! behind the off-by-default transport features; they feed segment/part
//! metadata into these builders and will mount behind [`http`]'s CORS layer.
//!
//! `EXT-X-PROGRAM-DATE-TIME` (ADR-M010, DEV-C1) is stamped from the shared
//! outbound presentation epoch ([`crate::epoch::SharedEpoch`]): segment first-
//! sample wall time = `epoch.wall_at(first PTS)`, rendered by the pure integer
//! [`format_program_date_time`] — the same anchor the control WS publishes.
pub mod cast;
pub mod cast_check;
pub mod cmaf;
pub mod http;
mod live;
mod master;
mod media;
pub mod on_demand;
mod pdt;
pub mod subtitle;

pub use live::{default_writer, BackgroundFile, LivePlaylist, ManifestWriter, PublishFence};
#[cfg(feature = "ffmpeg")]
pub(crate) use live::{media_segment_references, media_segment_uris};
pub use master::{AudioRendition, MasterPlaylist, SubtitleMedia, VariantStream};
pub use media::{MediaPlaylist, Part, Segment, SegmentType, ServerControl};
pub use pdt::format_program_date_time;
pub use subtitle::{
    bound_cue_lines, subtitle_feed, BoundedLines, SubtitleCue, SubtitleFeed, SubtitleFeedReceiver,
    SubtitleRendition, SubtitleStats,
};
