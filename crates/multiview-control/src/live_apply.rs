//! Per-collection **live-apply capability** (ADR-W022).
//!
//! The control plane cannot see the engine binary's compiled features or which
//! run path (`--software` vs the full pipeline) is driving the output — but the
//! `X-Multiview-Apply` header must tell the truth per mutation (ADR-W015/W018).
//! The **binary** therefore injects, at wiring time, what the *running* engine
//! can actually take live, and the routes consult it before promising `live`.
//!
//! Today the capability covers the overlays collection; source/output
//! collections plug into the same struct as their live paths land
//! (`#[non_exhaustive]` + builder, so widening it is non-breaking).

use std::fmt;
use std::sync::Arc;

/// What the **running** engine can take live, per stored collection.
///
/// The default carries no capability: every mutation honestly declares
/// `restart` (the store-only / test / software-path posture). The binary
/// widens it with the builder methods where the run path has a live seam.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct LiveApplyCaps {
    /// The overlay live-apply capability. [`None`] ⇒ no live overlay seam on
    /// this run path: every overlay mutation is `restart` and no overlay
    /// command is enqueued.
    pub overlays: Option<OverlayLiveCapability>,
    /// The audio-routing live-apply capability. [`None`] ⇒ no running program
    /// bus on this run path: a routing PUT is stored and declares `restart`.
    pub audio_routing: Option<AudioRoutingLiveCapability>,
    /// Run-local supervisor handoff. Never present on a standalone router.
    pub(crate) restart: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl LiveApplyCaps {
    /// Install a nonblocking one-shot stop request. False means already exiting.
    #[must_use]
    pub fn with_restart(mut self, request: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.restart = Some(Arc::new(request));
        self
    }

    /// Declare the overlay live-apply capability (builder-style).
    #[must_use]
    pub fn with_overlays(mut self, capability: OverlayLiveCapability) -> Self {
        self.overlays = Some(capability);
        self
    }

    /// Declare the audio-routing live-apply capability (builder-style).
    #[must_use]
    pub fn with_audio_routing(mut self, capability: AudioRoutingLiveCapability) -> Self {
        self.audio_routing = Some(capability);
        self
    }
}

impl fmt::Debug for LiveApplyCaps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveApplyCaps")
            .field("restart", &self.restart.is_some())
            .field("overlays", &self.overlays.as_ref().map(|_| "live"))
            .field(
                "audio_routing",
                &self.audio_routing.as_ref().map(|_| "live"),
            )
            .finish()
    }
}

/// The overlay live-apply capability: a binary-injected **render-truth
/// predicate** over the validated document (ADR-W022 §3).
///
/// Render-ability is finer than the kind string — e.g. a `clock` document is
/// drawn by the `overlay`-featured renderer iff its `face` is `analog` — so
/// the capability carries the predicate rather than a kind list. The binary is
/// the one place that knows both the compiled features and the run path, so it
/// owns this truth; the routes only consult it.
#[derive(Clone)]
pub struct OverlayLiveCapability {
    renders: Arc<dyn Fn(&multiview_config::Overlay) -> bool + Send + Sync>,
}

impl OverlayLiveCapability {
    /// Wrap the binary's render-truth predicate: does the **running** renderer
    /// visibly draw this overlay document?
    #[must_use]
    pub fn new(
        renders: impl Fn(&multiview_config::Overlay) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            renders: Arc::new(renders),
        }
    }

    /// Whether the running renderer visibly draws `overlay`. `true` ⇒ a
    /// successfully-enqueued mutation may declare `live`; `false` ⇒ the
    /// document is still mirrored to the engine (the working set stays
    /// coherent) but the header stays `restart` and the drain warns.
    #[must_use]
    pub fn renders(&self, overlay: &multiview_config::Overlay) -> bool {
        (self.renders)(overlay)
    }
}

impl fmt::Debug for OverlayLiveCapability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OverlayLiveCapability(<predicate>)")
    }
}

/// Components of an audio-routing mutation accepted by the running engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioRoutingApplyResult {
    /// The program mix and all discrete track wiring changed live.
    Live,
    /// The program mix changed live; discrete track topology needs reconfiguration.
    ProgramLiveTracksDeferred,
    /// No component changed in the running engine.
    Restart,
}

/// The audio-routing live-apply capability: a binary-injected **apply** hook
/// over a validated `[audio]` document.
///
/// The hook hands the document to the running program bus's bounded,
/// consumer-polled control mailbox (never the bus itself — the bake consumer
/// applies it at its next tick, ramped). `partial` means the program bus
/// accepted the new mix while output track topology remains startup-pinned.
/// `restart` means no part applied (no bus, changed rate, or unknown mixed
/// input). The hook must never await or block the engine (invariant #10).
#[derive(Clone)]
pub struct AudioRoutingLiveCapability {
    apply: Arc<dyn Fn(&multiview_config::AudioRouting) -> AudioRoutingApplyResult + Send + Sync>,
}

impl AudioRoutingLiveCapability {
    /// Wrap the binary's apply hook.
    #[must_use]
    pub fn new(
        apply: impl Fn(&multiview_config::AudioRouting) -> AudioRoutingApplyResult
            + Send
            + Sync
            + 'static,
    ) -> Self {
        Self {
            apply: Arc::new(apply),
        }
    }

    /// Publish `routing` and report the components the running engine accepts.
    #[must_use]
    pub fn apply(&self, routing: &multiview_config::AudioRouting) -> AudioRoutingApplyResult {
        (self.apply)(routing)
    }
}

impl fmt::Debug for AudioRoutingLiveCapability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AudioRoutingLiveCapability(<hook>)")
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::*;

    fn overlay(kind: &str) -> multiview_config::Overlay {
        serde_json::from_value(serde_json::json!({
            "id": "o1", "kind": kind, "target": "canvas"
        }))
        .expect("valid overlay")
    }

    #[test]
    fn default_caps_carry_no_overlay_capability() {
        let caps = LiveApplyCaps::default();
        assert!(caps.overlays.is_none(), "default = nothing live (honest)");
    }

    #[test]
    fn the_injected_predicate_decides_render_truth() {
        let caps = LiveApplyCaps::default()
            .with_overlays(OverlayLiveCapability::new(|o| o.kind == "clock"));
        let capability = caps.overlays.expect("declared");
        assert!(capability.renders(&overlay("clock")));
        assert!(!capability.renders(&overlay("label")));
    }
}
