//! Bounded, transient previews for successful manual Windy captures.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use std::{fs::File, io::Read, path::Path, sync::Arc};

/// Maximum combined decoded JPEG bytes in one transient preview.
pub const MAX_PREVIEW_BYTES: usize = 1536 * 1024;
/// Maximum number of preview frames in one transient preview.
pub const MAX_PREVIEW_FRAMES: usize = 24;

/// One compressed thumbnail and its playback interval.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PreviewFrame {
    /// Base64-encoded JPEG image bytes.
    pub image_base64: String,
    /// Duration represented by this thumbnail, in milliseconds.
    pub duration_ms: u32,
    /// Radar timestamp for step-mode frames; absent for real-time captures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radar_timestamp_ms: Option<u64>,
    /// Weather validity time, distinct from capture and playback time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weather_timestamp_ms: Option<u64>,
}

/// Bounded transient preview for one committed manual capture.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Preview {
    /// Trusted completion facts, never accepted from the preview file.
    #[serde(skip)]
    pub windy: Option<Box<crate::artifact::WindyFacts>>,
    /// Ordered sampled frames.
    pub frames: Vec<PreviewFrame>,
}

impl Preview {
    /// Load one untrusted host-produced file with strict type and size checks.
    #[must_use]
    pub fn read(path: &Path) -> Option<Arc<Self>> {
        use rustix::fs::{open, Mode, OFlags};
        use std::os::unix::fs::MetadataExt;
        let file = File::from(
            open(
                path,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .ok()?,
        );
        let meta = file.metadata().ok()?;
        let len = usize::try_from(meta.len()).ok()?;
        if !meta.is_file() || meta.nlink() != 1 || len > MAX_PREVIEW_BYTES * 2 {
            return None;
        }
        let mut bytes = Vec::with_capacity(len);
        file.take(u64::try_from(MAX_PREVIEW_BYTES * 2 + 1).ok()?)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > MAX_PREVIEW_BYTES * 2 {
            return None;
        }
        let preview: Self = serde_json::from_slice(&bytes).ok()?;
        if preview.frames.is_empty() || preview.frames.len() > MAX_PREVIEW_FRAMES {
            return None;
        }
        let mut total = 0usize;
        for frame in &preview.frames {
            if frame.duration_ms == 0
                || frame.image_base64.len() > 350 * 1024
                || [frame.weather_timestamp_ms, frame.radar_timestamp_ms]
                    .into_iter()
                    .flatten()
                    .any(|t| !(1..=8_640_000_000_000_000).contains(&t))
            {
                return None;
            }
            let data = STANDARD.decode(&frame.image_base64).ok()?;
            if data.len() < 4
                || data.len() > 256 * 1024
                || !data.starts_with(&[0xff, 0xd8])
                || !data.ends_with(&[0xff, 0xd9])
            {
                return None;
            }
            total = total.checked_add(data.len())?;
            if total > MAX_PREVIEW_BYTES {
                return None;
            }
        }
        Some(Arc::new(preview))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn validates_jpeg_and_caps_preview_payload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.json");
        std::fs::write(
            &path,
            r#"{"frames":[{"image_base64":"/9j/2Q==","duration_ms":600}]}"#,
        )
        .unwrap();
        assert!(Preview::read(&path).is_some());
        std::fs::write(
            &path,
            r#"{"frames":[{"image_base64":"YWJj","duration_ms":600}]}"#,
        )
        .unwrap();
        assert!(Preview::read(&path).is_none());
    }
}
