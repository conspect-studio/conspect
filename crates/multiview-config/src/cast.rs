//! `[cast]`: engine-wide settings of the cast transport ladder (ADR-0114).
//!
//! ```toml
//! [cast]
//! ladder = ["hls"]
//! segment_ms = 2000   # 1000 = fast preset (about 3 to 4 s behind live); default 2000
//! ```
//!
//! `ladder` names the rungs the engine may offer a receiver on
//! `POST /cast/<token>/ladder`, best first. `hls`, `moq` and `webrtc`
//! exist (ADR-0114 slices 2, 4 and 5); `srt` is a reserved name that a
//! later slice enables, and are refused until then so that a config never
//! names a rung the build cannot serve. `hls` is the floor of every ladder
//! and must be listed: a receiver always falls back to it.
//!
//! `segment_ms` is the target segment duration of every cast output's HLS
//! stream. The encoder's GOP is 1 s, so segments are cut on every second
//! keyframe at 2000 and on every keyframe at 1000; only those two values are
//! accepted. The window stays 10 segments at either value (a shorter window
//! is shorter than the receiver's rebuffering goal and makes Shaka loop).
//!
//! Absent ⇒ [`CastConfig::default`] (`["hls"]`); a default section does not
//! serialize.

use serde::{Deserialize, Serialize};

use crate::error::ConfigError;

/// The rungs this build can serve.
pub const SERVABLE_RUNGS: &[&str] = &["moq", "webrtc", "hls"];
/// Rung names reserved for later slices of ADR-0114.
pub const RESERVED_RUNGS: &[&str] = &["srt"];
/// The cast segment durations (milliseconds) a config may choose: whole
/// multiples of the 1 s GOP, so every cut is a keyframe.
pub const SEGMENT_MS_CHOICES: &[u32] = &[1000, 2000];
/// The default cast segment duration, milliseconds.
pub const DEFAULT_SEGMENT_MS: u32 = 2000;

/// See the module docs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct CastConfig {
    /// The rungs the ladder may offer, best first. Default `["hls"]`.
    #[serde(default = "default_ladder")]
    pub ladder: Vec<String>,
    /// Target duration of a cast HLS segment, milliseconds: `1000` or
    /// `2000` (default). 1000 cuts end-to-end latency by about half.
    #[serde(default = "default_segment_ms")]
    pub segment_ms: u32,
}

const fn default_segment_ms() -> u32 {
    DEFAULT_SEGMENT_MS
}

fn default_ladder() -> Vec<String> {
    vec!["hls".to_owned()]
}

impl Default for CastConfig {
    fn default() -> Self {
        Self {
            ladder: default_ladder(),
            segment_ms: DEFAULT_SEGMENT_MS,
        }
    }
}

impl CastConfig {
    /// A `[cast]` section with this ladder.
    #[must_use]
    pub fn with_ladder(ladder: Vec<String>) -> Self {
        Self {
            ladder,
            segment_ms: DEFAULT_SEGMENT_MS,
        }
    }

    /// Whether this is the default section (not serialized).
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Whether the ladder enables `rung`.
    #[must_use]
    pub fn enables(&self, rung: &str) -> bool {
        self.ladder.iter().any(|r| r == rung)
    }

    /// Check the section.
    ///
    /// # Errors
    /// [`ConfigError::Validation`] for an empty list, an unknown, reserved
    /// or repeated rung, a ladder without `hls`, or an unsupported
    /// `segment_ms`.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !SEGMENT_MS_CHOICES.contains(&self.segment_ms) {
            return Err(ConfigError::Validation(format!(
                "cast.segment_ms = {} is not supported; use one of {SEGMENT_MS_CHOICES:?}",
                self.segment_ms
            )));
        }
        if self.ladder.is_empty() {
            return Err(ConfigError::Validation(
                "cast.ladder is empty: it must list at least \"hls\" (the floor every receiver \
                 falls back to)"
                    .to_owned(),
            ));
        }
        for (i, rung) in self.ladder.iter().enumerate() {
            if RESERVED_RUNGS.contains(&rung.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "cast.ladder: the rung {rung:?} is not built yet (ADR-0114); this build \
                     serves {SERVABLE_RUNGS:?}"
                )));
            }
            if !SERVABLE_RUNGS.contains(&rung.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "cast.ladder: unknown rung {rung:?}; this build serves {SERVABLE_RUNGS:?}"
                )));
            }
            if self.ladder.iter().take(i).any(|r| r == rung) {
                return Err(ConfigError::Validation(format!(
                    "cast.ladder lists {rung:?} twice"
                )));
            }
        }
        if !self.enables("hls") {
            return Err(ConfigError::Validation(
                "cast.ladder must list \"hls\" (the floor every receiver falls back to)".to_owned(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn parse(toml_text: &str) -> CastConfig {
        toml::from_str(toml_text).unwrap()
    }

    #[test]
    fn default_is_hls_only_and_valid() {
        let config = CastConfig::default();
        assert_eq!(config.ladder, ["hls"]);
        assert!(config.is_default());
        config.validate().unwrap();
        assert_eq!(parse(""), config);
        assert_eq!(parse("ladder = [\"hls\"]"), config);
    }

    #[test]
    fn refuses_empty_unknown_reserved_repeated_and_missing_hls() {
        for (ladder, needle) in [
            ("[]", "empty"),
            ("[\"hls\", \"rtmp\"]", "unknown rung"),
            ("[\"srt\", \"moq\", \"hls\"]", "not built yet"),
            ("[\"srt\", \"hls\"]", "not built yet"),
            ("[\"hls\", \"hls\"]", "twice"),
        ] {
            let error = parse(&format!("ladder = {ladder}")).validate().unwrap_err();
            assert!(error.to_string().contains(needle), "{ladder}: {error}");
        }
    }

    /// ADR-0114 slice 4: `moq` is served by this build and may be enabled.
    #[test]
    fn moq_may_be_enabled_ahead_of_hls() {
        let config = parse("ladder = [\"moq\", \"hls\"]");
        config.validate().unwrap();
        assert!(config.enables("moq"));
    }

    /// The full low-latency ladder of ADR-0114 section 13 (mda001): `MoQ`, then
    /// `WebRTC`, then HLS, in that offer order.
    #[test]
    fn the_full_moq_webrtc_hls_ladder_is_valid_and_ordered() {
        let config = parse("ladder = [\"moq\", \"webrtc\", \"hls\"]");
        config.validate().unwrap();
        assert_eq!(config.ladder, ["moq", "webrtc", "hls"]);
        assert!(config.enables("webrtc") && config.enables("moq"));
        // A reordered ladder is still valid: the order is the operator's.
        parse("ladder = [\"webrtc\", \"moq\", \"hls\"]")
            .validate()
            .unwrap();
    }

    #[test]
    fn segment_ms_defaults_to_two_seconds_and_accepts_one_or_two() {
        assert_eq!(CastConfig::default().segment_ms, 2000);
        assert_eq!(parse("").segment_ms, 2000);
        let fast = parse("segment_ms = 1000");
        fast.validate().unwrap();
        assert_eq!(fast.segment_ms, 1000);
        assert!(!fast.is_default());
        parse("segment_ms = 2000").validate().unwrap();
    }

    #[test]
    fn unsupported_segment_ms_is_refused() {
        for ms in [0, 500, 1500, 3000, 10_000] {
            let error = parse(&format!("segment_ms = {ms}")).validate().unwrap_err();
            assert!(error.to_string().contains("segment_ms"), "{ms}: {error}");
        }
    }

    #[test]
    fn unknown_fields_are_refused() {
        assert!(toml::from_str::<CastConfig>("ladders = [\"hls\"]").is_err());
    }
}
