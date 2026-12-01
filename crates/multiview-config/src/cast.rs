//! `[cast]`: engine-wide settings of the cast transport ladder (ADR-0114).
//!
//! ```toml
//! [cast]
//! ladder = ["hls"]
//! segment_ms = 2000   # 1000 = fast preset (about 3 to 4 s behind live); default 2000
//! ```
//!
//! `ladder` names the rungs the engine may offer a receiver on
//! `POST /cast/<token>/ladder`, best first. `hls`, `moq`, `webrtc` and `srt`
//! exist (ADR-0114 slices 2, 4, 5 and 6); an unknown name is refused so that
//! a config never names a rung the build cannot serve. `hls` is the floor of
//! every ladder and must be listed: a receiver always falls back to it.
//!
//! `srt` is the Android TV rung (a Cast Connect receiver app; a browser
//! cannot open an SRT socket). It is offered only when the ladder lists it
//! **and** `[cast.srt] enabled = true` (the listener is off by default, ADR-0114
//! decision 4.6) **and** the receiver declares itself an Android TV app:
//!
//! ```toml
//! [cast]
//! ladder = ["srt", "moq", "webrtc", "hls"]
//! android_tv = true            # web senders set androidReceiverCompatible
//! [cast.srt]
//! enabled = true
//! port = 9010                  # UDP; dual-stack [::]; separate from any SRT output
//! latency_ms = 600
//! host = "cast.example.net"    # optional: the public name given to the app
//! ```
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
pub const SERVABLE_RUNGS: &[&str] = &["srt", "moq", "webrtc", "hls"];
/// Rung names reserved for later slices of ADR-0114 (none left).
pub const RESERVED_RUNGS: &[&str] = &[];
/// The default UDP port of the cast SRT listener (ADR-0114 decision 4.2).
pub const DEFAULT_SRT_PORT: u16 = 9010;
/// The default SRT receive latency, milliseconds (ADR-0114 decision 4.5).
pub const DEFAULT_SRT_LATENCY_MS: u32 = 600;
/// Bounds of `[cast.srt] latency_ms` (the app accepts 20 to 8000).
pub const SRT_LATENCY_RANGE: std::ops::RangeInclusive<u32> = 120..=2000;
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
    /// Declare the Cast Connect Android TV receiver to web senders
    /// (`androidReceiverCompatible`), so a cast to an Android TV with the app
    /// installed launches it and the `srt` rung can be offered. Default off.
    #[serde(default)]
    pub android_tv: bool,
    /// The cast SRT listener (`[cast.srt]`).
    #[serde(default)]
    pub srt: CastSrtConfig,
}

/// `[cast.srt]`: the engine's dedicated cast SRT listener (ADR-0114
/// decision 4). Separate from every SRT output, with its own port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct CastSrtConfig {
    /// Start the listener. Default `false`: an install whose firewall does not
    /// forward the port would make every Android TV cast pay a failed attempt.
    #[serde(default)]
    pub enabled: bool,
    /// UDP port, bound dual-stack on `[::]`. Default 9010.
    #[serde(default = "default_srt_port")]
    pub port: u16,
    /// SRT receive latency told to the app, milliseconds. Default 600 (headroom for retransmits on Wi-Fi TVs; 250 starved the player).
    #[serde(default = "default_srt_latency_ms")]
    pub latency_ms: u32,
    /// The public host name or address given to the app. Absent: the `Host`
    /// of the ladder request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

const fn default_srt_port() -> u16 {
    DEFAULT_SRT_PORT
}

const fn default_srt_latency_ms() -> u32 {
    DEFAULT_SRT_LATENCY_MS
}

impl Default for CastSrtConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_SRT_PORT,
            latency_ms: DEFAULT_SRT_LATENCY_MS,
            host: None,
        }
    }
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
            android_tv: false,
            srt: CastSrtConfig::default(),
        }
    }
}

impl CastConfig {
    /// A `[cast]` section with this ladder.
    #[must_use]
    pub fn with_ladder(ladder: Vec<String>) -> Self {
        Self {
            ladder,
            ..Self::default()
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
        if self.srt.port == 0 {
            return Err(ConfigError::Validation(
                "cast.srt.port must be a UDP port (1 to 65535)".to_owned(),
            ));
        }
        if !SRT_LATENCY_RANGE.contains(&self.srt.latency_ms) {
            return Err(ConfigError::Validation(format!(
                "cast.srt.latency_ms = {} is outside {SRT_LATENCY_RANGE:?}",
                self.srt.latency_ms
            )));
        }
        if let Some(host) = &self.srt.host {
            let ok = !host.is_empty()
                && host.len() <= 253
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'));
            if !ok {
                return Err(ConfigError::Validation(
                    "cast.srt.host must be a DNS name or an IP literal without brackets or port"
                        .to_owned(),
                ));
            }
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

    /// ADR-0114 slice 6: `srt` is served by this build; the full ladder is valid
    /// and ordered, and the listener stays off until `[cast.srt] enabled`.
    #[test]
    fn the_full_srt_moq_webrtc_hls_ladder_is_valid_and_srt_is_off_by_default() {
        let config = parse("ladder = [\"srt\", \"moq\", \"webrtc\", \"hls\"]");
        config.validate().unwrap();
        assert_eq!(config.ladder, ["srt", "moq", "webrtc", "hls"]);
        assert!(config.enables("srt"));
        assert!(!config.srt.enabled, "off until configured");
        assert!(!config.android_tv);
        assert_eq!(config.srt.port, 9010);
        parse("ladder = [\"srt\", \"hls\"]").validate().unwrap();
        assert!(CastConfig::default().is_default());
    }

    #[test]
    fn the_cast_srt_section_parses_and_is_bounded() {
        let config = parse(
            "android_tv = true\nladder = [\"srt\", \"hls\"]\n[srt]\nenabled = true\nport = 9011\nlatency_ms = 300\nhost = \"cast.example.net\"",
        );
        config.validate().unwrap();
        assert!(config.android_tv && config.srt.enabled);
        assert_eq!((config.srt.port, config.srt.latency_ms), (9011, 300));
        assert!(!config.is_default());
        for (text, needle) in [
            ("[srt]\nport = 0", "port"),
            ("[srt]\nlatency_ms = 5", "latency_ms"),
            ("[srt]\nlatency_ms = 90000", "latency_ms"),
            ("[srt]\nhost = \"a b\"", "host"),
            ("[srt]\nhost = \"[::1]:9\"", "host"),
        ] {
            let error = parse(text).validate().unwrap_err();
            assert!(error.to_string().contains(needle), "{text}: {error}");
        }
        assert!(toml::from_str::<CastConfig>("[srt]\npasword = \"x\"").is_err());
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
