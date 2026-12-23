//! The engine→control health-warning ingest: a read-only, lossy, lagged-skip
//! subscriber that mirrors engine health-warning transitions into the
//! [`WarningRepository`] (ADR-0035 SA-0).
//!
//! ## Isolation (invariant #10) is the load-bearing property
//!
//! Ingest subscribes to the engine's drop-oldest event broadcast
//! ([`EventSubscription`]) and **only ever reads**. It never sends on a path the
//! engine awaits and never blocks the engine's publish. A slow store or a burst
//! of warnings cannot back-pressure the engine: when this subscriber falls
//! behind, the broadcast reports [`RecvError::Lagged`] and ingest **resubscribes
//! at the head** (lagged-skip), dropping the events it missed rather than ever
//! applying back-pressure. Missing an intermediate transition is safe — health
//! warnings coalesce on their stable [`WarningCode`](multiview_events::WarningCode)
//! and the next transition carries the current value, so the mirror re-converges.
//!
//! This is a deliberate copy of [`crate::alarm_ingest`] (swallow-and-skip on a
//! store error, `Lagged` resubscribes at head). It is structured as a pure
//! classifier ([`warning_transition`]) plus a thin drive loop
//! ([`run_warning_ingest`]) so the classification is exhaustively unit-testable
//! with no async, no sockets, and no sleeps.
use std::sync::Arc;

use multiview_engine::{EnginePublisher, EventSubscription, RecvError};
use multiview_events::{Event, HealthWarning, WarningCode, WarningSeverity};

use crate::warning_store::WarningRepository;

/// Container without host networking while multicast is configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetworkMismatchView;

/// Emit the startup multicast networking advisory via the bounded publisher.
pub fn emit_network_warnings<S>(
    publisher: &EnginePublisher<S, Event>,
    mismatch: Option<NetworkMismatchView>,
    since_nanos: i64,
) -> usize {
    if mismatch.is_none() {
        return 0;
    }
    let warning = HealthWarning {
        code: WarningCode::ContainerNoHostNetworking,
        severity: WarningSeverity::Warning,
        subsystem: "network".to_owned(),
        message: "Multicast is configured inside a container without host networking; multicast traffic may not reach the LAN.".to_owned(),
        remediation: "Use host networking or a multicast-capable L2 network (for example macvlan); cloud container networks may not provide LAN multicast.".to_owned(),
        since: since_nanos,
        active: true,
    };
    tracing::warn!(
        code = warning.code.as_str(),
        "container multicast networking advisory"
    );
    publisher.publish_event(Event::HealthWarningRaised(warning));
    1
}

/// Raise the latched `accepted-state-rejected` warning (#317): the saved accepted
/// state could not start and the engine started from the last state that
/// started. `message` names what was rejected, why, and where it was kept.
/// Published once at start-up through the drop-oldest lane (inv #10), before the
/// output clock exists (inv #1).
pub fn emit_accepted_state_rejected<S>(
    publisher: &EnginePublisher<S, Event>,
    message: &str,
    since_nanos: i64,
) {
    // #324: the text can come from a file on disk; bound it before it is
    // logged, published or stored.
    let message = bounded_warning_text(message);
    tracing::error!(code = "accepted-state-rejected", %message, "accepted state rejected at start");
    publisher.publish_event(Event::HealthWarningRaised(HealthWarning {
        code: WarningCode::AcceptedStateRejected,
        severity: WarningSeverity::Critical,
        subsystem: "config".to_owned(),
        message,
        remediation: ACCEPTED_STATE_REJECTED_REMEDIATION.to_owned(),
        since: since_nanos,
        active: true,
    }));
}

/// The longest warning text (message/reason) persisted, published or logged
/// for the start-up fallback (#324): it embeds an engine error that can be
/// arbitrarily long, and it is read back from a file on disk.
pub const MAX_WARNING_TEXT: usize = 2048;

/// `text` cut to at most [`MAX_WARNING_TEXT`] bytes on a char boundary, with a
/// `…` suffix when it was cut (#324).
#[must_use]
pub fn bounded_warning_text(text: &str) -> String {
    bounded_text(text, MAX_WARNING_TEXT)
}

/// `text` cut to at most `max` bytes (`max` >= 3) on a char boundary, with a
/// `…` suffix when it was cut (#324).
#[must_use]
pub fn bounded_text(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let suffix = "…";
    let mut end = max.saturating_sub(suffix.len());
    while !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    let mut out = text.get(..end).unwrap_or_default().to_owned();
    out.push_str(suffix);
    out
}

/// The `accepted-state-rejected` remediation (#324): the saved configuration is
/// NOT changed by a fallback, so the operator must know that it is still
/// there, that the warning comes back for as long as it cannot start, and
/// what acknowledging does (silences the current alarm only).
const ACCEPTED_STATE_REJECTED_REMEDIATION: &str = "The saved configuration was not changed: it is still in .multiview/desired.json and a copy is kept under .multiview/rejected/. Every start tries it first again. Check it with `multiview validate <config>`; fix the cause, or re-apply a layout from the running configuration (the first change through the API saves what runs). This warning is raised again on every start that still cannot use the saved configuration, until it is fixed or replaced; a start that uses it clears the warning automatically. Acknowledging (POST /api/v1/health/accepted-state-rejected/ack or `multiview acknowledge-fallback <config>`) silences the current alarm only.";

/// Clear the `accepted-state-rejected` warning (#324): the operator
/// acknowledged it. Published through the drop-oldest lane (inv #10) as a
/// `health.warning.cleared` transition, so every subscriber (the warning
/// store's ingest, the UI banner) converges on it. Returns the cleared warning.
#[must_use = "the caller records the cleared warning in its store"]
pub fn emit_accepted_state_rejected_cleared<S>(
    publisher: &EnginePublisher<S, Event>,
    message: &str,
    since_nanos: i64,
) -> HealthWarning {
    let warning = HealthWarning {
        code: WarningCode::AcceptedStateRejected,
        severity: WarningSeverity::Critical,
        subsystem: "config".to_owned(),
        message: bounded_warning_text(message),
        remediation: ACCEPTED_STATE_REJECTED_REMEDIATION.to_owned(),
        since: since_nanos,
        active: false,
    };
    publisher.publish_event(Event::HealthWarningCleared(warning.clone()));
    warning
}

/// A control-owned, dependency-light view of the SA-0 composite MISMATCH.
///
/// The build site (the CLI) computes the both-halves cross-check with
/// `multiview_hal::composite_mismatch` and maps the resulting
/// `multiview_hal::CompositeMismatch` into this small view, so this crate does not
/// need a `multiview-hal` dependency to know how to *phrase* the warning. `None`
/// (no mismatch) means a clean / GPU-free / software-only host — nothing is
/// emitted (the no-false-positive rule holds at the emit seam too).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompositeMismatchView {
    /// The discovered GPU's human-readable name, if a `DeviceLoad` named one.
    pub gpu_name: Option<String>,
    /// `true` when the compositor obtained **no** adapter at all (the canonical
    /// no-Vulkan-adapter case); `false` when it resolved a *software* adapter
    /// (llvmpipe / `device_type == Cpu`). Only changes the wording, not the code.
    pub no_adapter: bool,
}

/// Emit the SA-0 capability warnings for a build-time composite cross-check.
///
/// This is the thin **emit seam** the CLI build path calls (off the output-clock
/// thread — the clock is not yet constructed, so inv #1 is preserved). On a
/// `Some(mismatch)` it builds the latched `gpu-present-no-vulkan-adapter`
/// [`HealthWarning`] (the canonical message + the `graphics` / `libvulkan1`
/// remediation) and publishes it through the engine's **drop-oldest**
/// [`EnginePublisher::publish_event`] (the identical non-blocking path as
/// `SystemMetrics`; inv #10 — it can never back-pressure the engine). On `None`
/// (a clean / GPU-free / software-only host) it publishes nothing.
///
/// `since_nanos` is the engine monotonic timestamp to stamp the warning's `since`
/// with. Returns the number of warnings published (`0` or `1` in SA-0).
pub fn emit_capability_warnings<S>(
    publisher: &EnginePublisher<S, Event>,
    mismatch: Option<CompositeMismatchView>,
    since_nanos: i64,
) -> usize {
    let Some(mismatch) = mismatch else {
        return 0;
    };
    let warning = gpu_present_no_vulkan_adapter_warning(&mismatch, since_nanos);
    // The warn-level log (not info) is the ADR-0035 requirement: the silent
    // info-only fallback becomes loud and reported.
    tracing::warn!(
        code = warning.code.as_str(),
        gpu = mismatch.gpu_name.as_deref().unwrap_or("(unnamed)"),
        "GPU present but GPU compositing is unavailable; compositing fell back to CPU"
    );
    publisher.publish_event(Event::HealthWarningRaised(warning));
    1
}

/// Build the latched `gpu-present-no-vulkan-adapter` warning (the catalog entry).
///
/// The single source of the operator copy + remediation for SA-0 (ADR-0035 §5.1).
fn gpu_present_no_vulkan_adapter_warning(
    mismatch: &CompositeMismatchView,
    since_nanos: i64,
) -> HealthWarning {
    let gpu = mismatch.gpu_name.as_deref().unwrap_or("a GPU");
    let cause = if mismatch.no_adapter {
        "no Vulkan adapter was available"
    } else {
        "the wgpu compositor resolved a software (CPU) adapter"
    };
    HealthWarning {
        code: WarningCode::GpuPresentNoVulkanAdapter,
        severity: WarningSeverity::Warning,
        subsystem: "compositor".to_owned(),
        message: format!(
            "{gpu} detected, but GPU compositing is UNAVAILABLE ({cause}); \
             compositing fell back to the CPU reference (high CPU, GPU idle)."
        ),
        remediation: "Grant the container the `graphics` driver capability \
                      (set NVIDIA_DRIVER_CAPABILITIES to include `graphics`, or `all`) \
                      and install the Vulkan loader (`libvulkan1`) + the GPU's ICD \
                      (e.g. `nvidia_icd.json`); then restart so the wgpu compositor \
                      can acquire a real GPU adapter."
            .to_owned(),
        since: since_nanos,
        active: true,
    }
}

/// Classify an engine [`Event`] as a health-warning transition, if it is one.
///
/// Returns a reference to the carried [`HealthWarning`] for the two warning
/// events (`health.warning.raised` carrying `active = true`,
/// `health.warning.cleared` carrying `active = false`), and [`None`] for every
/// other event. Pure and total — the unit of behaviour the ingest loop is built
/// on. (Both variants are upserted identically: the carried `active` flag drives
/// raise-vs-clear coalescing in the store, mirroring `Alert.active`.)
#[must_use]
pub fn warning_transition(event: &Event) -> Option<&HealthWarning> {
    match event {
        Event::HealthWarningRaised(w) | Event::HealthWarningCleared(w) => Some(w),
        _ => None,
    }
}

/// The outcome of pumping one step of the warning ingest loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarningIngestStep {
    /// A health-warning transition was applied to the store.
    Applied,
    /// A non-warning event was skipped.
    Skipped,
    /// This subscriber lagged; it resubscribed at the head (lagged-skip). The
    /// engine was never back-pressured.
    Lagged,
    /// The engine is gone (every publish handle dropped); the loop should stop.
    Closed,
}

/// Receive one event and apply it to the store, returning the step outcome.
///
/// On [`RecvError::Lagged`] this **resubscribes at the head and returns
/// [`WarningIngestStep::Lagged`]** — it never propagates back-pressure (invariant
/// #10). On a non-warning event it returns [`WarningIngestStep::Skipped`]. On a
/// warning transition it [`upsert`](WarningRepository::upsert)s the warning
/// (coalescing on its code) and returns [`WarningIngestStep::Applied`]. A store
/// error is logged and treated as a skip — a flaky control-plane store must never
/// wedge ingest or the engine.
pub async fn warning_ingest_step(
    sub: &mut EventSubscription<Event>,
    store: &dyn WarningRepository,
) -> WarningIngestStep {
    match sub.recv().await {
        Ok(seq_event) => match warning_transition(&seq_event.event) {
            Some(warning) => {
                if let Err(err) = store.upsert(warning.clone()) {
                    tracing::warn!(error = %err, "health-warning ingest: store upsert failed; dropping");
                    WarningIngestStep::Skipped
                } else {
                    WarningIngestStep::Applied
                }
            }
            None => WarningIngestStep::Skipped,
        },
        Err(RecvError::Lagged(missed)) => {
            // Drop-oldest overflow for THIS slow subscriber only: resubscribe at
            // the head. The engine never saw back-pressure (invariant #10). The
            // mirror re-converges on the next transition per code.
            tracing::debug!(
                missed,
                "health-warning ingest lagged; resubscribing at head"
            );
            *sub = sub.resubscribe();
            WarningIngestStep::Lagged
        }
        Err(RecvError::Closed) => WarningIngestStep::Closed,
    }
}

/// Run the warning ingest loop to completion.
///
/// Drains engine health-warning transitions into `store` until the engine is
/// gone. This is the long-lived task the control plane spawns at startup; it owns
/// one engine subscription and the shared warning store. It can never block the
/// engine (it only reads the drop-oldest broadcast and lagged-skips).
pub async fn run_warning_ingest(
    mut sub: EventSubscription<Event>,
    store: Arc<dyn WarningRepository>,
) {
    loop {
        match warning_ingest_step(&mut sub, store.as_ref()).await {
            WarningIngestStep::Closed => break,
            WarningIngestStep::Applied | WarningIngestStep::Skipped | WarningIngestStep::Lagged => {
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use multiview_engine::EnginePublisher;
    use multiview_events::{Event, HealthWarning, WarningCode, WarningSeverity};

    use super::{warning_ingest_step, warning_transition, WarningIngestStep};
    use crate::warning_store::{InMemoryWarningStore, WarningFilter, WarningRepository};

    type Publisher = EnginePublisher<crate::EngineStateSnapshot, Event>;

    fn warning(active: bool) -> HealthWarning {
        HealthWarning {
            code: WarningCode::GpuPresentNoVulkanAdapter,
            severity: WarningSeverity::Warning,
            subsystem: "compositor".to_owned(),
            message: "msg".to_owned(),
            remediation: "fix".to_owned(),
            since: 1,
            active,
        }
    }

    /// #324: the fallback text is bounded on a char boundary with a suffix.
    #[test]
    fn warning_text_is_bounded_on_a_char_boundary() {
        use super::{bounded_warning_text, MAX_WARNING_TEXT};
        assert_eq!(bounded_warning_text("short"), "short");
        let long = "é".repeat(MAX_WARNING_TEXT);
        let cut = bounded_warning_text(&long);
        assert!(cut.len() <= MAX_WARNING_TEXT, "{}", cut.len());
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn classifier_maps_both_warning_events_and_ignores_others() {
        assert!(warning_transition(&Event::HealthWarningRaised(warning(true))).is_some());
        assert!(warning_transition(&Event::HealthWarningCleared(warning(false))).is_some());
        assert!(warning_transition(&Event::Ping).is_none());
    }

    #[tokio::test]
    async fn ingest_step_applies_a_warning_to_the_store() {
        let engine: Publisher = EnginePublisher::new(64);
        let mut sub = engine.subscribe();
        let store = InMemoryWarningStore::new();

        engine.publish_event(Event::HealthWarningRaised(warning(true)));
        let step = warning_ingest_step(&mut sub, &store).await;
        assert_eq!(step, WarningIngestStep::Applied);
        assert_eq!(store.list(&WarningFilter::active_only()).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn ingest_step_skips_non_warning_events() {
        let engine: Publisher = EnginePublisher::new(64);
        let mut sub = engine.subscribe();
        let store = InMemoryWarningStore::new();

        engine.publish_event(Event::Ping);
        assert_eq!(
            warning_ingest_step(&mut sub, &store).await,
            WarningIngestStep::Skipped
        );
        assert_eq!(store.list(&WarningFilter::default()).unwrap().len(), 0);
    }

    #[tokio::test]
    async fn ingest_lagged_skip_never_back_pressures_the_engine() {
        let engine: Publisher = EnginePublisher::new(4);
        let mut sub = engine.subscribe();
        let store = InMemoryWarningStore::new();

        for i in 0..1000 {
            let seq = engine.publish_event(Event::HealthWarningRaised(warning(true)));
            assert_eq!(seq, u64::try_from(i + 1).unwrap());
        }

        let step = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            warning_ingest_step(&mut sub, &store),
        )
        .await
        .expect("lagged recovery must not block");
        assert_eq!(step, WarningIngestStep::Lagged);

        engine.publish_event(Event::HealthWarningRaised(warning(true)));
        let step = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            warning_ingest_step(&mut sub, &store),
        )
        .await
        .expect("post-recovery delivery must not block");
        assert_eq!(step, WarningIngestStep::Applied);
    }

    #[tokio::test]
    async fn ingest_step_reports_closed_when_engine_is_gone() {
        let engine: Publisher = EnginePublisher::new(8);
        let mut sub = engine.subscribe();
        let store = InMemoryWarningStore::new();
        drop(engine);
        assert_eq!(
            warning_ingest_step(&mut sub, &store).await,
            WarningIngestStep::Closed
        );
    }
}
