//! Bounded, transient previews for successful manual Windy captures.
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
}

/// Bounded transient preview for one committed manual capture.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Preview {
    /// Ordered sampled frames.
    pub frames: Vec<PreviewFrame>,
}

impl Preview {
    /// Load one untrusted host-produced file with strict type and size checks.
    pub fn read(path: &Path) -> Option<Arc<Self>> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        if !meta.file_type().is_file() || meta.len() as usize > MAX_PREVIEW_BYTES * 2 {
            return None;
        }
        let file = File::open(path).ok()?;
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take((MAX_PREVIEW_BYTES * 2 + 1) as u64)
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
            if frame.duration_ms == 0 || frame.image_base64.len() > 350 * 1024 {
                return None;
            }
            let data = base64_decode(&frame.image_base64)?;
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

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    if s.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    for q in s.as_bytes().chunks_exact(4) {
        let a = val(q[0])? as u32;
        let b = val(q[1])? as u32;
        let c = if q[2] == b'=' { 0 } else { val(q[2])? as u32 };
        let d = if q[3] == b'=' { 0 } else { val(q[3])? as u32 };
        if q[2] == b'=' && q[3] != b'=' {
            return None;
        }
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push((n >> 16) as u8);
        if q[2] != b'=' {
            out.push((n >> 8) as u8);
        }
        if q[3] != b'=' {
            out.push(n as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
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
