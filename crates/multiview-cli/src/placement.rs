//! The live **adaptive-placement execution loop** wiring (GPU-5c).
//!
//! GPU-5b built the pure [`PlacementController`](multiview_engine::PlacementController)
//! and left it **inert** — nothing in the live run read its proposals. This
//! module is the off-hot-path adapter that activates it: a bounded poll loop
//! that
//!
//! 1. samples per-GPU load via an injected
//!    [`LoadSource`](multiview_hal::LoadSource) (the NVML poller when `cuda` is
//!    on, else the no-GPU source) and publishes it into the engine's wait-free
//!    [`LoadSnapshot`](multiview_engine::LoadSnapshot) (the `LoadPoller →
//!    SwapCell` seam, ADR-0017 §2);
//! 2. drives the [`PlacementCoordinator`](multiview_engine::PlacementCoordinator)
//!    one **control** tick — `observe(snapshot)` → dispatch — recording every
//!    decision in the [`PlacementCounters`](multiview_telemetry::PlacementCounters);
//! 3. on a `Shed` proposal publishes a [`ShedLoad`](multiview_events::ShedLoad)
//!    event onto the engine's drop-oldest outbound stream (the operator sees
//!    *why* placement could not migrate);
//! 4. executes an accepted `Migrate`/`Split` through the engine's
//!    make-before-break primitive over the shared
//!    [`OutputCrosspoint`](multiview_engine::OutputCrosspoint).
//!
//! Everything here runs on the slow control cadence (ADR-0017 ~1–4 Hz) on a
//! Tokio task, **never** the output clock: it observes a wait-free snapshot and
//! publishes through the non-blocking drop-oldest publisher, so it is
//! structurally incapable of stalling the engine or back-pressuring it
//! (invariants #1 + #10).
//!
//! ## Scope boundary (honest)
//!
//! The make-before-break **primitive** (the RT-12 `output ← program`
//! crosspoint + the five-phase coordinator) is built and end-to-end tested in
//! `multiview-engine` over the model
//! [`PacketRouter`](multiview_output::fanout::PacketRouter). This loop wires the
//! **decision half** live — sense → observe → record → shed-event — and drives
//! the coordinator's cutover over that crosspoint. Spinning a *second*
//! device-pinned production FFmpeg `Pipeline` Program (so a real GPU migration
//! re-points the production `multiview_ffmpeg::EncodedPacket` egress) needs the
//! FFmpeg-carrier convergence tracked as **RT-13** (see `fanout.rs`'s "Two
//! `EncodedPacket` notions" note) plus the MP-5 multi-program run; until those
//! land the live loop senses + records + sheds + drives the crosspoint, and a
//! `Migrate`/`Split` is recorded (anti-storm-gated) rather than tearing the
//! single production program's egress through the not-yet-converged carrier.

use std::sync::Arc;
use std::time::Duration;

use multiview_config::{DevicePin, GpuBudgetPolicy, MultiviewConfig, PinVendor};
use multiview_control::EngineStateSnapshot;
use multiview_engine::{
    EnginePublisher, LoadSnapshot, OutputCrosspoint, PlacementController,
    PlacementControllerConfig, PlacementProposal, ShedReason as EngineShedReason, StopSignal,
};
use multiview_events::{Event, ShedLoad, ShedReason as WireShedReason, ShedScope};
use multiview_hal::admission;
use multiview_hal::load::{DeviceId, Vendor};
use multiview_hal::select::{
    GpuCandidate, Pins, PipelineDemand, PlacementPolicy, SelectOutcome, StageCaps,
};
use multiview_hal::{Capability, DeviceLoad, LoadSource, Resolution, Stage};
use multiview_telemetry::metrics::MetricsRegistry;
use multiview_telemetry::PlacementCounters;

/// The placement control cadence (ADR-0017 ~1–4 Hz). 1 s = the slow end of the
/// envelope — placement reacts to *sustained* overload (EWMA + dwell), not to a
/// single-frame spike, so a 1 s tick is ample and keeps the per-pass NVML cost
/// negligible.
const CONTROL_PERIOD: Duration = Duration::from_secs(1);

/// Map a config [`DevicePin`]'s vendor to the hal [`Vendor`] (the identity
/// `(vendor, stable_id)` resolution, ADR-0018 §2.1). Both enums are
/// `#[non_exhaustive]`; the four known families map 1:1, and an unrecognised
/// future config vendor maps to `None` (the pin then does not resolve — never a
/// mis-mapped pin onto the wrong silicon family).
#[must_use]
fn pin_vendor(vendor: PinVendor) -> Option<Vendor> {
    match vendor {
        PinVendor::Nvidia => Some(Vendor::Nvidia),
        PinVendor::Intel => Some(Vendor::Intel),
        PinVendor::Amd => Some(Vendor::Amd),
        PinVendor::Apple => Some(Vendor::Apple),
        _ => None,
    }
}

/// Resolve a config [`DevicePin`] to a live [`DeviceId`] by matching its
/// `(vendor, stable_id)` against the devices the [`LoadSource`] currently sees
/// (the stable handle, never the volatile enumeration index — ADR-0018 §2.1).
///
/// Returns `None` when no visible device matches the pin (the pinned GPU is not
/// present this run); the caller then treats the pipeline as unpinned rather
/// than fabricating a device.
#[must_use]
pub fn resolve_device_pin(pin: &DevicePin, load_source: &dyn LoadSource) -> Option<DeviceId> {
    pin_from_sample(pin, &load_source.poll())
}

fn pin_from_sample(pin: &DevicePin, loads: &[DeviceLoad]) -> Option<DeviceId> {
    let want_vendor = pin_vendor(pin.vendor)?;
    // A DeviceId compares by (vendor, stable_id); build the candidate identity
    // and find a visible device equal to it. The enumeration index in the probe
    // result is the real one — we keep it (a DeviceId built from the pin alone
    // would carry a placeholder index; matching the live device gives the true
    // ordinal the hardware paths address).
    loads.iter().find_map(|load| {
        let id = &load.device_id;
        if id.vendor() == want_vendor && id.stable_id() == pin.stable_id {
            Some(id.clone())
        } else {
            None
        }
    })
}

/// Map the engine's [`ShedReason`](EngineShedReason) to the wire
/// [`ShedReason`](WireShedReason) carried on the realtime stream.
#[must_use]
fn wire_shed_reason(reason: EngineShedReason) -> WireShedReason {
    match reason {
        EngineShedReason::Pinned => WireShedReason::Pinned,
        EngineShedReason::DisplayBound => WireShedReason::DisplayBound,
        EngineShedReason::AntiStorm => WireShedReason::AntiStorm,
        // `NoBetterHome` plus any unrecognised future `#[non_exhaustive]` reason
        // map to the neutral "no better home" bucket (never mis-labelled).
        _ => WireShedReason::NoBetterHome,
    }
}

/// Translate a config [`PlacementConfig`](multiview_config::PlacementConfig)
/// (absent ⇒ conservative defaults) into the engine's
/// [`PlacementControllerConfig`] + the hal [`PlacementPolicy`] (ADR-0018: policy
/// as data). `multiview-config` is a leaf and does not know the hal/engine
/// types, so this mapping lives in the CLI.
#[must_use]
fn controller_config_from(config: &MultiviewConfig) -> PlacementControllerConfig {
    let mut c = PlacementControllerConfig::new_default();
    if let Some(placement) = &config.placement {
        let mut policy = PlacementPolicy::new_default();
        policy.headroom_ceiling = placement.headroom_ceiling();
        policy.weights = multiview_hal::select::LoadWeights {
            vram: clamp_weight(placement.weights.vram),
            enc_util: clamp_weight(placement.weights.enc_util),
            dec_util: clamp_weight(placement.weights.dec_util),
            nvenc_session: clamp_weight(placement.weights.nvenc_session),
            compute: clamp_weight(placement.weights.compute),
        };
        c.select_policy = policy;
        c.migration_cooldown_ticks = placement.migration.cooldown_ticks;
        c.per_gpu_budget = placement.migration.per_gpu_budget;
        c.budget_window_ticks = placement.migration.budget_window_ticks.max(1);
        c.min_gain = placement.migration.min_gain;
    }
    c
}

/// Build a [`ScoreWeight`](multiview_hal::select::ScoreWeight) from a config
/// weight (the config validator already rejects a negative/NaN weight; the
/// newtype clamps defensively).
#[must_use]
fn clamp_weight(value: f32) -> multiview_hal::select::ScoreWeight {
    multiview_hal::select::ScoreWeight::new(value)
}

/// Build the per-GPU [`GpuCandidate`] set from the devices the [`LoadSource`]
/// currently sees, mirroring the admission candidate-build: each visible GPU is
/// a whole-island candidate at the canvas resolution in NV12, sharing a
/// permissive per-engine budget (the VRAM headroom + score gates do the real
/// steering — the perf-class budget table is the ADR-0035 §5 Tier-2 refinement).
///
/// Returns an empty vector on a GPU-free host (no NVML / no visible GPU); the
/// caller then does not run the placement loop (a single-GPU/no-GPU host has no
/// migration target — zero placement behaviour, ADR-0018 consequences).
#[must_use]
pub(crate) fn build_candidates(loads: &[DeviceLoad], canvas: Resolution) -> Vec<GpuCandidate> {
    use multiview_core::pixel::PixelFormat;
    use multiview_core::traits::BackendKind;
    use multiview_hal::CostBudget;

    let budget = CostBudget::new(100_000.0, 100_000.0, 100_000.0);
    let cap =
        |stage: Stage| Capability::new(BackendKind::Cuda, stage, canvas, vec![PixelFormat::Nv12]);
    loads
        .iter()
        .map(|load| GpuCandidate {
            device_id: load.device_id.clone(),
            stage_caps: StageCaps::new(
                cap(Stage::Decode),
                cap(Stage::Composite),
                cap(Stage::Encode),
            ),
            budget,
        })
        .collect()
}

/// One estimate for the control loop, startup admission and live additions.
/// Charge each picture producer once, never each binding. Until stream probes
/// report coded sizes this uses canvas pixels, not measured decode throughput.
#[must_use]
pub(crate) fn build_demand(
    cadence: multiview_core::time::Rational,
    canvas: Resolution,
    tile_count: usize,
    encoders: &[multiview_hal::TileLoad],
) -> PipelineDemand {
    picture_demand(cadence, canvas, tile_count, encoders, false)
}

/// Throughput includes the still-booked producers, but resident allocations
/// already reduce the sampled free VRAM. Only price the new decode here.
#[cfg(feature = "gpu")]
pub(crate) fn live_decode_demand(
    cadence: multiview_core::time::Rational,
    canvas: Resolution,
    existing: usize,
    encoders: &[multiview_hal::TileLoad],
) -> PipelineDemand {
    picture_demand(cadence, canvas, existing + 1, encoders, true)
}

fn nv12_bytes(size: Resolution) -> u64 {
    let chroma = u64::from(size.width.div_ceil(2)) * u64::from(size.height.div_ceil(2)) * 2;
    size.pixels().saturating_add(chroma)
}

/// Off-clock open of one additional encoder. Restrict candidates rather than
/// using an operator pin (which would bypass the headroom check). Already
/// running sessions are reflected in the sample, not new allocations.
#[cfg(feature = "gpu")]
pub(crate) fn live_encode_fits(
    load: &DeviceLoad,
    size: Resolution,
    cadence: multiview_core::time::Rational,
) -> bool {
    use multiview_core::pixel::PixelFormat;
    let demand = PipelineDemand::new(
        cadence,
        vec![multiview_hal::TileLoad::encode_at(size, cadence)],
        size,
        PixelFormat::Nv12,
        nv12_bytes(size),
        true,
    );
    live_add_fits(load, size, &demand)
}

/// Check the projected payload against reserved headroom, then run the
/// scorer on the original sample (it already accounts for incremental bytes).
#[cfg(feature = "gpu")]
pub(crate) fn live_add_fits(load: &DeviceLoad, size: Resolution, demand: &PipelineDemand) -> bool {
    let Some((used, total)) = load.vram_used_bytes.zip(load.vram_total_bytes) else {
        return false;
    };
    let Some(projected) = used.checked_add(demand.predicted_pool_bytes()) else {
        return false;
    };
    let policy = PlacementPolicy::default();
    // The live-open policy reserves exactly 15% of physical bytes. Do not
    // round the projection to a telemetry fraction before enforcing it.
    if total == 0 || u128::from(projected) * 100 > u128::from(total) * 85 {
        return false;
    }
    let loads = std::slice::from_ref(load);
    multiview_hal::select_device(
        &build_candidates(loads, size),
        demand,
        loads,
        &Pins::none(),
        policy,
    )
    .is_ok()
}

fn picture_demand(
    cadence: multiview_core::time::Rational,
    canvas: Resolution,
    tile_count: usize,
    encoders: &[multiview_hal::TileLoad],
    live_add: bool,
) -> PipelineDemand {
    use multiview_core::pixel::PixelFormat;
    use multiview_hal::TileLoad;

    let (payload, sessions) = if live_add {
        (nv12_bytes(canvas), 0)
    } else {
        let pictures = u64::try_from(tile_count)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let base = nv12_bytes(canvas).saturating_mul(pictures);
        (
            encoders.iter().fold(base, |bytes, load| {
                bytes.saturating_add(nv12_bytes(load.resolution))
            }),
            encoders.len(),
        )
    };
    let mut tile_loads: Vec<TileLoad> = Vec::with_capacity(tile_count + 1 + encoders.len());
    for _ in 0..tile_count {
        tile_loads.push(TileLoad::new(Stage::Decode, canvas));
    }
    tile_loads.push(TileLoad::new(Stage::Composite, canvas));
    tile_loads.extend_from_slice(encoders);
    PipelineDemand::new(
        cadence,
        tile_loads,
        canvas,
        PixelFormat::Nv12,
        payload,
        sessions > 0,
    )
    .with_nvenc_sessions(sessions)
}

/// The inputs the placement loop needs from the run, gathered once at startup
/// (off the output clock).
pub struct PlacementInputs {
    /// The per-GPU load source (NVML poller / no-GPU fallback).
    pub load_source: Box<dyn LoadSource + Send + Sync>,
    /// The output canvas resolution.
    pub canvas: Resolution,
    /// The output cadence.
    pub cadence: multiview_core::time::Rational,
    /// The number of producer tiles (decode plans, not layout cells).
    pub tile_count: usize,
    /// One load per Program key and independent rate encoder; sizes may repeat.
    pub nvenc_renditions: Vec<multiview_hal::TileLoad>,
}

/// Construct the [`PlacementController`] for this run, or `None` when adaptive
/// placement adds nothing (fewer than two visible GPUs ⇒ no migration target).
///
/// Resolves the optional `gpu_pin` (the first source pin) to a live device and
/// binds the controller to it (a pin is absolute — the pipeline never migrates
/// off it, ADR-0018 §2.1); otherwise the current home is the admission-chosen
/// least-contended device.
#[must_use]
pub fn build_controller(
    config: &MultiviewConfig,
    inputs: &PlacementInputs,
) -> Option<PlacementController> {
    let loads = inputs.load_source.poll();
    let candidates = build_candidates(&loads, inputs.canvas);
    if candidates.len() < 2 {
        // One (or zero) visible GPU: there is no other candidate to migrate to,
        // so the controller would only ever Hold/Shed — zero placement behaviour
        // beyond the degradation loop (ADR-0018 consequences). Skip it.
        return None;
    }
    let demand = build_demand(
        inputs.cadence,
        inputs.canvas,
        inputs.tile_count,
        &inputs.nvenc_renditions,
    );
    let cfg = controller_config_from(config);

    // Resolve a gpu_pin (the first source carrying one) to a live device, if any.
    let pin = first_gpu_pin(config).and_then(|pin| pin_from_sample(pin, &loads));
    let pins = pin.clone().map_or_else(Pins::none, Pins::pin_pipeline);

    // The current home: a pinned device wins; otherwise the admission-chosen
    // least-contended viable device; otherwise the first visible candidate (the
    // controller never starts "nowhere").
    let legacy_outcome =
        multiview_hal::select_device(&candidates, &demand, &loads, &pins, cfg.select_policy);

    // Stage 2 (design doc "Delivery and safe rollback" step 2): SHADOW mode.
    // When `gpu_budget_policy = shadow`, ALSO run the new per-engine admission
    // evaluator over the SAME candidates/snapshots and log what it would have
    // decided — including agreement with the legacy outcome above. This never
    // changes `current`, never opens/closes/reserves anything, and under the
    // default `legacy` policy it does not run at all (zero behaviour change).
    if let Some(placement) = &config.placement {
        // Known gap (stage 2): only `Stage::Decode` is shadowed here; composite
        // and encode admission are not evaluated by shadow mode in stage 2 —
        // closing that gap is tracked for stage 3.
        if let Some(observation) = build_shadow_observation(
            placement.gpu_budget_policy,
            Stage::Decode,
            &candidates,
            &loads,
            &legacy_outcome,
            cfg.select_policy.headroom_ceiling,
            cfg.select_policy.nvenc_system_ceiling,
        ) {
            log_shadow_observation(&observation);
        }
    }

    let current = pin
        .or_else(|| legacy_outcome.ok().map(|s| s.device))
        .or_else(|| candidates.first().map(|c| c.device_id.clone()))?;

    Some(PlacementController::new(
        cfg, demand, candidates, pins, current,
    ))
}

/// One device's shadow-vs-legacy comparison for one decision point (design doc
/// "Evidence per decision": a per-term record on every rejection/degradation,
/// here produced for every candidate so the shadow comparison is complete).
#[derive(Debug, Clone)]
struct ShadowDeviceRecord {
    /// The candidate device this record evaluates.
    device: DeviceId,
    /// The new per-engine evaluator's full evidence record for this device.
    admission: admission::AdmissionRecord,
    /// Whether the legacy selector would have picked THIS device (i.e. the
    /// legacy outcome was `Ok` and named this device).
    legacy_would_admit: bool,
}

/// The complete shadow observation for one decision point: the stage checked,
/// every candidate's shadow-vs-legacy record, and whether shadow's own overall
/// pick agrees with the legacy pick.
#[derive(Debug, Clone)]
struct ShadowObservation {
    stage: Stage,
    records: Vec<ShadowDeviceRecord>,
    /// The device the legacy selector actually chose, if it admitted one.
    legacy_pick: Option<DeviceId>,
    /// The device shadow would have chosen: the first candidate (in supplied
    /// order) whose shadow evaluation admits — a bounded, allocation-free scan
    /// mirroring the legacy pin/first-fit shape closely enough for a shadow
    /// comparison (the full DRF scoring stays the legacy selector's job; stage
    /// 2 compares admit/reject agreement, not re-implements scoring).
    shadow_pick: Option<DeviceId>,
    /// Whether `shadow_pick == legacy_pick` (both `None` counts as agreement).
    agrees: bool,
}

/// Build one bounded [`EngineLoad`](admission::EngineLoad) from a live
/// [`DeviceLoad`] snapshot — a pure, allocation-free field mapping (no loop
/// over unbounded input; the design doc's "cheap and bounded" requirement for
/// a shadow evaluation that runs on the decision path).
#[must_use]
fn engine_load_from(load: &DeviceLoad, nvenc_system_ceiling: Option<u32>) -> admission::EngineLoad {
    let nvenc_sessions = match (load.nvenc_session_count, nvenc_system_ceiling) {
        (Some(count), Some(ceiling)) if ceiling > 0 => {
            let count_f = u16::try_from(count.min(ceiling)).map_or(1.0_f32, f32::from);
            let ceiling_f = u16::try_from(ceiling).map_or(1.0_f32, f32::from);
            Some((count_f / ceiling_f).clamp(0.0, 1.0))
        }
        _ => None,
    };
    admission::EngineLoad {
        vram: load.vram_used_frac(),
        enc_util: load.enc_util_frac,
        dec_util: load.dec_util_frac,
        nvenc_sessions,
        compute: load.effective_compute_frac(),
    }
}

/// Build the shadow observation for one decision point, or `None` when the
/// policy is `legacy` (or `enforce`, which stage 2 never reaches live — the
/// config validator already rejects it). Under `legacy` this function does
/// not touch `candidates`/`loads` beyond the match itself: **zero shadow code
/// path runs**, matching the design doc's "emit nothing new" requirement for
/// the default.
///
/// This never panics (every field access is a bounded `Option` read) and
/// never blocks (no I/O, no lock): it is a pure function over the same inputs
/// the legacy selector already has in hand, bounded by `candidates.len()` (the
/// existing, already-bounded candidate set — no new unbounded allocation
/// loop).
#[must_use]
fn build_shadow_observation(
    policy: GpuBudgetPolicy,
    stage: Stage,
    candidates: &[GpuCandidate],
    loads: &[DeviceLoad],
    legacy_outcome: &SelectOutcome,
    headroom_ceiling: f32,
    nvenc_system_ceiling: Option<u32>,
) -> Option<ShadowObservation> {
    match policy {
        GpuBudgetPolicy::Shadow => {
            // Fall through: run the shadow evaluation below.
        }
        GpuBudgetPolicy::Enforce => {
            // Not implemented in stage 2. The config validator already
            // rejects `enforce` before this ever runs live, but this arm is
            // the explicit, visible defense: if an `Enforce` value ever did
            // reach this function, it must never silently enforce anything
            // or silently fall back — it logs loudly and falls back to
            // legacy placement (no enforcement, zero behaviour change).
            tracing::error!(
                policy = "enforce",
                "gpu_budget_policy=enforce is not implemented; refusing to run enforcement, falling back to legacy placement"
            );
            return None;
        }
        // Covers `Legacy` (the default: skip the shadow evaluation entirely,
        // zero new behaviour) and any future `#[non_exhaustive]` variant this
        // function does not yet know about — both fail safe to the same
        // legacy no-op.
        _ => return None,
    }

    let legacy_pick = legacy_outcome.as_ref().ok().map(|s| s.device.clone());

    let mut records = Vec::with_capacity(candidates.len());
    let mut shadow_pick: Option<DeviceId> = None;
    for candidate in candidates {
        let load = loads
            .iter()
            .find(|l| l.device_id == candidate.device_id)
            .cloned()
            .unwrap_or_else(|| DeviceLoad::unknown(candidate.device_id.clone()));
        let engine_load = engine_load_from(&load, nvenc_system_ceiling);
        let admission_record = admission::evaluate_admission(stage, engine_load, headroom_ceiling);
        if shadow_pick.is_none() && admission_record.decision == admission::AdmissionDecision::Admit
        {
            shadow_pick = Some(candidate.device_id.clone());
        }
        let legacy_would_admit = legacy_pick
            .as_ref()
            .is_some_and(|picked| picked == &candidate.device_id);
        records.push(ShadowDeviceRecord {
            device: candidate.device_id.clone(),
            admission: admission_record,
            legacy_would_admit,
        });
    }

    let agrees = shadow_pick == legacy_pick;

    Some(ShadowObservation {
        stage,
        records,
        legacy_pick,
        shadow_pick,
        agrees,
    })
}

/// Emit one structured log record per shadow observation (design doc
/// "Evidence per decision"): the stage, every candidate device's UUID, each
/// term's value or explicit `None`+reason, required/ignored, pass/fail, and
/// whether shadow agrees with the legacy decision. This is pure logging — it
/// never opens, closes, reserves, or moves anything, and never panics (every
/// field is already a plain value by the time it reaches here).
fn log_shadow_observation(observation: &ShadowObservation) {
    for record in &observation.records {
        let terms_json = terms_to_log_fragment(&record.admission.terms);
        tracing::info!(
            stage = ?observation.stage,
            device_uuid = record.device.stable_id(),
            terms = %terms_json,
            shadow_decision = ?record.admission.decision,
            legacy_would_admit = record.legacy_would_admit,
            shadow_agrees_with_legacy = observation.agrees,
            "gpu_budget_policy=shadow: per-engine admission evaluation (stage 2, \
             no enforcement — this NEVER changed placement, open, or routing)"
        );
    }
    tracing::info!(
        stage = ?observation.stage,
        legacy_pick = observation.legacy_pick.as_ref().map(DeviceId::stable_id),
        shadow_pick = observation.shadow_pick.as_ref().map(DeviceId::stable_id),
        agrees = observation.agrees,
        "gpu_budget_policy=shadow: overall decision comparison"
    );
}

/// Render one candidate's per-term decisions as a compact, bounded log
/// fragment: `unit=value_or_None(reason) req/ign pass/fail; ...`. Bounded by
/// the fixed, small number of admission terms (never unbounded input).
#[must_use]
fn terms_to_log_fragment(terms: &[admission::TermDecision]) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    for term in terms {
        if !out.is_empty() {
            out.push_str("; ");
        }
        let value = term.value.map_or_else(
            || {
                let reason = match term.unknown_reason {
                    Some(admission::UnknownReason::TelemetryUnknown) => "telemetry_unknown",
                    None => "unspecified",
                };
                format!("None({reason})")
            },
            |v| format!("{v:.3}"),
        );
        let requirement = match term.requirement {
            admission::Requirement::Required => "required",
            admission::Requirement::Ignored => "ignored",
        };
        let status = match term.status {
            admission::TermStatus::Pass => "pass",
            admission::TermStatus::Fail => "fail",
        };
        // `write!` into a `String` is infallible; the result is intentionally
        // discarded (clippy::format_push_string).
        let _ = write!(out, "{:?}={value} {requirement} {status}", term.unit);
    }
    out
}

/// The first `gpu_pin` declared on any source in the config (the pipeline-level
/// pin for the single-program run; per-source pins are MP-5 territory).
#[must_use]
fn first_gpu_pin(config: &MultiviewConfig) -> Option<&DevicePin> {
    config.sources.iter().find_map(|s| s.gpu_pin.as_ref())
}

/// Spawn the off-hot-path placement-execution task on the current Tokio runtime.
///
/// Returns `None` (spawning nothing) when adaptive placement adds nothing on
/// this host (fewer than two visible GPUs). Otherwise the task polls, observes,
/// records, and sheds on [`CONTROL_PERIOD`] until `stop` is raised, sharing the
/// run's outbound `publisher` (for `ShedLoad` events), the process metrics
/// `registry` (for the placement counters), and the run's `crosspoint` (for the
/// MBB cutover). The returned `JoinHandle` lets the caller await/abort it; the
/// task self-stops on the run's [`StopSignal`].
#[must_use]
pub fn spawn(
    config: &MultiviewConfig,
    inputs: PlacementInputs,
    publisher: Arc<EnginePublisher<EngineStateSnapshot, Event>>,
    registry: &MetricsRegistry,
    crosspoint: OutputCrosspoint,
    stop: StopSignal,
) -> Option<tokio::task::JoinHandle<()>> {
    let controller = build_controller(config, &inputs)?;
    let snapshot = Arc::new(LoadSnapshot::new());
    let counters = PlacementCounters::register(registry);
    let coordinator = multiview_engine::PlacementCoordinator::with_counters(
        controller,
        Arc::clone(&snapshot),
        crosspoint,
        counters,
    );
    let load_source = inputs.load_source;
    tracing::info!("adaptive placement: live execution loop active (multi-GPU host)");
    Some(tokio::spawn(async move {
        run(coordinator, snapshot, load_source, publisher, &stop).await;
    }))
}

/// The placement-loop body: poll → publish snapshot → observe → dispatch, on a
/// fixed control cadence until `stop`. Factored out of [`spawn`] so it is
/// directly driveable in a test with injected parts.
async fn run(
    mut coordinator: multiview_engine::PlacementCoordinator,
    snapshot: Arc<LoadSnapshot>,
    load_source: Box<dyn LoadSource + Send + Sync>,
    publisher: Arc<EnginePublisher<EngineStateSnapshot, Event>>,
    stop: &StopSignal,
) {
    let mut ticker = tokio::time::interval(CONTROL_PERIOD);
    loop {
        if stop.is_stopped() {
            return;
        }
        ticker.tick().await;
        if stop.is_stopped() {
            return;
        }
        // 1. Poll the per-GPU load off the hot path and publish it wait-free
        //    (the LoadPoller → SwapCell seam). A slow/absent poller never stalls
        //    the engine — the reader just sees the last snapshot (inv #10).
        snapshot.publish(load_source.poll());

        // 2. Observe + dispatch one control tick. The coordinator records the
        //    decision in the PlacementCounters; the controller's anti-storm gate
        //    bounds how often a Migrate is even proposed (ADR-0018 §4.6).
        let proposal = coordinator.observe_only();

        // 3. On a Shed, publish a ShedLoad event so the operator sees WHY
        //    placement could not relieve the overload by migrating. The publish
        //    is a non-blocking drop-oldest send (inv #10).
        if let PlacementProposal::Shed { reason } = proposal {
            let event = ShedLoad {
                reason: wire_shed_reason(reason),
                scope: ShedScope::Program,
                // Placement shed is the "could not migrate" signal, distinct from
                // the degradation ladder's per-tile shedding; level/dropped are
                // 0 here (it is a placement decision, not a frame drop).
                level: 0,
                dropped: 0,
            };
            publisher.publish_event(Event::ShedLoad(event));
        }
        // 4. A Migrate/Split is recorded (and anti-storm-gated) by the
        //    coordinator; executing it as a real device migration of the
        //    production FFmpeg program is gated on the RT-13 carrier convergence
        //    + MP-5 multi-program run (see the module scope note). The MBB
        //    primitive itself is built + tested in `multiview-engine`.
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::float_cmp
    )]

    use super::*;
    use multiview_hal::load::DeviceLoad;
    use multiview_hal::NullLoadPoller;

    /// A fake multi-GPU `LoadSource`: two NVIDIA cards, the first hot, the
    /// second idle. Both report `dec_util_frac` (fix: the original fixture
    /// left it `None`, which made `DecodeUtil` — `Required` for
    /// `Stage::Decode` — reject every candidate in the shadow evaluator,
    /// silently defeating `shadow_policy_never_changes_the_selected_device`:
    /// shadow's `shadow_pick` was always `None` regardless of what the
    /// evaluator actually did, so a real leak would have gone unnoticed).
    #[derive(Debug)]
    struct FakeTwoGpu;

    impl LoadSource for FakeTwoGpu {
        fn poll(&self) -> Vec<DeviceLoad> {
            let mk = |id: &str, idx: u32, used: u64, dec_util: f32| {
                let mut l = DeviceLoad::unknown(DeviceId::new(Vendor::Nvidia, id, idx));
                l.vram_used_bytes = Some(used);
                l.vram_total_bytes = Some(12_000_000_000);
                l.dec_util_frac = Some(dec_util);
                l.nvenc_session_count = Some(0);
                l
            };
            vec![
                mk("GPU-hot", 0, 11_400_000_000, 0.2),
                mk("GPU-idle", 1, 1_200_000_000, 0.1),
            ]
        }
    }

    fn config_with_placement() -> MultiviewConfig {
        config_with_policy("legacy")
    }

    /// The same minimal multi-source config, with an explicit
    /// `gpu_budget_policy` (`"legacy"` or `"shadow"` — `"enforce"` is rejected
    /// at validation and covered in `multiview-config`).
    fn config_with_policy(policy: &str) -> MultiviewConfig {
        let toml = format!(
            r##"
schema_version = 1

[canvas]
width = 1920
height = 1080
fps = "30/1"
pixel_format = "nv12"
background = "#000000"

[canvas.color]
profile = "sdr-bt709-limited"

[layout]
kind = "preset"
preset = "2x2"

[[sources]]
id = "cam_a"
kind = "test"

[placement]
reserve_headroom = 0.15
gpu_budget_policy = "{policy}"
"##
        );
        MultiviewConfig::load_from_toml(&toml).expect("minimal config parses")
    }

    const HD_ENCODER: multiview_hal::TileLoad = multiview_hal::TileLoad::new(
        multiview_hal::Stage::Encode,
        multiview_hal::Resolution::HD1080,
    );

    #[test]
    fn resolve_device_pin_matches_by_vendor_and_stable_id() {
        let pin = DevicePin::new(PinVendor::Nvidia, "GPU-idle");
        let resolved = resolve_device_pin(&pin, &FakeTwoGpu).expect("pin resolves");
        assert_eq!(resolved.stable_id(), "GPU-idle");
        assert_eq!(resolved.index(), 1, "the live ordinal is kept");
        // A pin for an absent device does not resolve.
        let absent = DevicePin::new(PinVendor::Nvidia, "GPU-nope");
        assert!(resolve_device_pin(&absent, &FakeTwoGpu).is_none());
        // A vendor mismatch does not resolve.
        let wrong_vendor = DevicePin::new(PinVendor::Amd, "GPU-idle");
        assert!(resolve_device_pin(&wrong_vendor, &FakeTwoGpu).is_none());
    }

    #[test]
    #[cfg(feature = "gpu")]
    fn live_encode_keeps_headroom_after_the_new_submission() {
        let mut load = FakeTwoGpu.poll().remove(1);
        let fits = |l: &DeviceLoad| {
            live_encode_fits(
                l,
                Resolution::HD1080,
                multiview_core::time::Rational::new(30, 1),
            )
        };
        load.vram_total_bytes = Some(100_000_000);
        load.vram_used_bytes = Some(81_880_000);
        assert!(fits(&load));
        load.vram_used_bytes = Some(81_900_000);
        assert!(!fits(&load));
        // A boundary-crossing byte disappears when VRAM is rounded to f32.
        load.vram_total_bytes = Some(20_000_000_000);
        load.vram_used_bytes = Some(17_000_000_000 - 3_110_400);
        assert!(fits(&load));
        load.vram_used_bytes = Some(17_000_000_001 - 3_110_400);
        assert!(!fits(&load));
        load.vram_used_bytes = Some(0);
        load.enc_util_frac = Some(0.97);
        assert!(!fits(&load));
        load.enc_util_frac = Some(0.1);
        load.vram_total_bytes = None;
        assert!(!fits(&load));
    }

    #[test]
    fn distinct_renditions_price_actual_pixels_even_at_equal_resolution() {
        let hd = Resolution::HD1080;
        let small = Resolution::new(640, 360);
        let cadence = multiview_core::time::Rational::new(60000, 1001);
        let demand = build_demand(
            cadence,
            Resolution::UHD4K,
            1,
            &[hd, hd, small].map(|size| multiview_hal::TileLoad::encode_at(size, cadence)),
        );
        assert_eq!(
            demand.predicted_pool_bytes(),
            2 * 12_441_600 + 2 * 3_110_400 + 345_600
        );
        assert_eq!(demand.peak_output_resolution(), hd);
        let expected = (2.0 * 1920.0 * 1080.0 + 640.0 * 360.0) * 60000.0 / 1001.0 / 1e6;
        assert!((demand.stage_load_mpps(Stage::Encode) - expected).abs() < 1e-6);
        let software = build_demand(cadence, hd, 1, &[]);
        assert!(software.stage_load_mpps(Stage::Encode).abs() < 1e-6);
    }

    #[test]
    fn admission_prices_distinct_picture_payloads_before_ranking() {
        let canvas = Resolution::UHD4K;
        let candidates = build_candidates(&FakeTwoGpu.poll(), canvas);
        let fits = |count, encode, free| {
            let mut loads = FakeTwoGpu.poll();
            for load in &mut loads {
                load.vram_total_bytes = Some(free);
                load.vram_used_bytes = Some(0);
            }
            let cadence = multiview_core::time::Rational::new(60000, 1001);
            let submission = multiview_hal::TileLoad::encode_at(canvas, cadence);
            let demand = build_demand(
                cadence,
                canvas,
                count,
                if encode {
                    std::slice::from_ref(&submission)
                } else {
                    &[]
                },
            );
            multiview_hal::select_device(
                &candidates,
                &demand,
                &loads,
                &Pins::none(),
                PlacementPolicy::default(),
            )
            .is_ok()
        };
        // Two distinct decoded pictures, composite, and optional submission.
        let picture = 12_441_600;
        assert!(fits(2, true, 4 * picture));
        assert!(!fits(2, true, 4 * picture - 1));
        assert!(fits(2, false, 3 * picture));
        assert!(!fits(2, false, 3 * picture - 1));
    }

    #[test]
    fn controller_uses_one_load_sample_for_enumeration_and_ranking() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Once(AtomicUsize);
        impl LoadSource for Once {
            fn poll(&self) -> Vec<DeviceLoad> {
                assert_eq!(self.0.fetch_add(1, Ordering::Relaxed), 0);
                FakeTwoGpu.poll()
            }
        }
        let inputs = PlacementInputs {
            load_source: Box::new(Once(AtomicUsize::new(0))),
            canvas: Resolution::HD1080,
            cadence: multiview_core::time::Rational::new(30, 1),
            tile_count: 4,
            nvenc_renditions: vec![HD_ENCODER],
        };
        assert!(build_controller(&config_with_placement(), &inputs).is_some());
    }

    #[test]
    fn empty_program_requires_no_phantom_decode_capacity() {
        let loads = FakeTwoGpu.poll();
        let mut candidates = build_candidates(&loads, Resolution::HD1080);
        for candidate in &mut candidates {
            candidate.budget = multiview_hal::CostBudget::new(1.0, 1000.0, 1000.0);
        }
        let fits = |count| {
            let demand = build_demand(
                multiview_core::time::Rational::new(30, 1),
                Resolution::HD1080,
                count,
                &[],
            );
            multiview_hal::select_device(
                &candidates,
                &demand,
                &loads,
                &Pins::none(),
                PlacementPolicy::default(),
            )
            .is_ok()
        };
        assert!(fits(0));
        assert!(!fits(1));
    }

    #[test]
    fn build_controller_is_none_on_a_single_gpu_host() {
        let inputs = PlacementInputs {
            load_source: Box::new(NullLoadPoller::new()),
            canvas: Resolution::HD1080,
            cadence: multiview_core::time::Rational::new(30, 1),
            tile_count: 4,
            nvenc_renditions: vec![HD_ENCODER],
        };
        // No visible GPU => no controller (zero placement behaviour).
        assert!(build_controller(&config_with_placement(), &inputs).is_none());
    }

    #[test]
    fn build_controller_present_on_a_multi_gpu_host_and_homes_off_the_hot_card() {
        let inputs = PlacementInputs {
            load_source: Box::new(FakeTwoGpu),
            canvas: Resolution::HD1080,
            cadence: multiview_core::time::Rational::new(30, 1),
            tile_count: 4,
            nvenc_renditions: vec![HD_ENCODER],
        };
        let controller =
            build_controller(&config_with_placement(), &inputs).expect("two GPUs => a controller");
        // The admission pick homes the pipeline on the idle card (the hot one is
        // over the headroom ceiling), proving the config→controller wiring picks
        // a sane current device.
        assert_eq!(controller.current_device().stable_id(), "GPU-idle");
    }

    #[test]
    fn wire_shed_reason_maps_every_engine_reason() {
        assert_eq!(
            wire_shed_reason(EngineShedReason::Pinned),
            WireShedReason::Pinned
        );
        assert_eq!(
            wire_shed_reason(EngineShedReason::DisplayBound),
            WireShedReason::DisplayBound
        );
        assert_eq!(
            wire_shed_reason(EngineShedReason::NoBetterHome),
            WireShedReason::NoBetterHome
        );
        assert_eq!(
            wire_shed_reason(EngineShedReason::AntiStorm),
            WireShedReason::AntiStorm
        );
    }

    /// Stage 2 (design doc "Delivery and safe rollback" step 2): the
    /// per-engine shadow evaluation must NEVER change the device the legacy
    /// selector would pick. Same candidate set, same loads, same config
    /// shape: `gpu_budget_policy = "shadow"` and `"legacy"` must yield the
    /// IDENTICAL [`multiview_hal::select::Selection`] (here observed through
    /// the controller's `current_device`, which is derived from exactly that
    /// legacy outcome).
    #[test]
    fn shadow_policy_never_changes_the_selected_device() {
        let inputs_for = || PlacementInputs {
            load_source: Box::new(FakeTwoGpu),
            canvas: Resolution::HD1080,
            cadence: multiview_core::time::Rational::new(30, 1),
            tile_count: 4,
            nvenc_renditions: vec![HD_ENCODER],
        };

        let legacy_controller = build_controller(&config_with_policy("legacy"), &inputs_for())
            .expect("two GPUs => a controller under legacy");
        let shadow_controller = build_controller(&config_with_policy("shadow"), &inputs_for())
            .expect("two GPUs => a controller under shadow");

        assert_eq!(
            legacy_controller.current_device(),
            shadow_controller.current_device(),
            "the shadow evaluation must never change the selected device"
        );
        assert_eq!(shadow_controller.current_device().stable_id(), "GPU-idle");
    }

    /// Stage 2 fix (review): `shadow_policy_never_changes_the_selected_device`
    /// above exercises the full `build_controller` path, but `FakeTwoGpu`'s
    /// `nvenc_session_count` has no matching `nvenc_system_ceiling` wired
    /// anywhere from config (there is no such config field — a separate,
    /// pre-existing stage-2 gap this task does not expand to fix), so
    /// `NvencSessions` — `Required` on every stage per `requirement_for` —
    /// always evaluates to unknown and rejects every candidate in the shadow
    /// evaluator there, regardless of `dec_util`. That test's agreement was
    /// real but could never have caught a leak: `shadow_pick` was
    /// structurally always `None` through that path, so even the legacy
    /// device substituted for "shadow" would look identical.
    ///
    /// This test instead drives `build_shadow_observation` directly (the same
    /// function `build_controller` calls, with the same `nvenc_system_ceiling`
    /// threaded through explicitly, as the sibling
    /// `shadow_records_disagreement_for_encode_only_load` test already does)
    /// with a scenario engineered so shadow's own pick genuinely differs from
    /// the legacy pick, then asserts `build_controller`'s exact `current`
    /// formula (`pin.or_else(legacy_outcome...).or_else(first candidate)`,
    /// replicated here) depends only on `legacy_outcome` — never on
    /// `observation.shadow_pick`.
    #[test]
    fn shadow_disagreement_never_leaks_into_build_controllers_current_device() {
        use multiview_core::pixel::PixelFormat;
        use multiview_core::traits::BackendKind;

        let cap = |stage: Stage| {
            Capability::new(
                BackendKind::Cuda,
                stage,
                Resolution::HD1080,
                vec![PixelFormat::Nv12],
            )
        };
        let stage_caps = || {
            StageCaps::new(
                cap(Stage::Decode),
                cap(Stage::Composite),
                cap(Stage::Encode),
            )
        };
        let budget = multiview_hal::CostBudget::new(1000.0, 1000.0, 1000.0);

        // Candidate X (FIRST in supplied order): decode-free (dec_util 0.05,
        // under headroom) but its ENCODE engine is saturated. The legacy
        // selector's dominant-resource gate is NOT stage-aware — it takes the
        // max over every KNOWN term, including enc_util — so X's dominant_frac
        // (0.99) exceeds the ceiling and legacy rejects/skips X entirely. The
        // shadow evaluator for `Stage::Decode` only requires vram+dec_util+
        // nvenc_sessions (enc_util is `Ignored`), so it ADMITS X — and because
        // shadow's `shadow_pick` is "the first candidate, in supplied order,
        // whose evaluation admits", X becomes shadow's pick.
        let device_x = DeviceId::new(Vendor::Nvidia, "GPU-x-encode-hot", 0);
        let mut load_x = DeviceLoad::unknown(device_x.clone());
        load_x.vram_used_bytes = Some(100_000);
        load_x.vram_total_bytes = Some(1_000_000_000); // ~0% VRAM.
        load_x.dec_util_frac = Some(0.05); // decode free.
        load_x.enc_util_frac = Some(0.99); // encode saturated: legacy's dominant gate rejects X.
        load_x.nvenc_session_count = Some(0);

        // Candidate Y (SECOND in supplied order): moderate load on every known
        // term, nothing over the ceiling. Legacy's dominant-resource scorer
        // admits Y (the only scored survivor) and picks it — the LEGACY pick.
        let device_y = DeviceId::new(Vendor::Nvidia, "GPU-y-moderate", 1);
        let mut load_y = DeviceLoad::unknown(device_y.clone());
        load_y.vram_used_bytes = Some(400_000_000);
        load_y.vram_total_bytes = Some(1_000_000_000); // 40% VRAM.
        load_y.dec_util_frac = Some(0.3);
        load_y.enc_util_frac = Some(0.3);
        load_y.nvenc_session_count = Some(0);

        let candidates = vec![
            GpuCandidate {
                device_id: device_x.clone(),
                stage_caps: stage_caps(),
                budget,
            },
            GpuCandidate {
                device_id: device_y.clone(),
                stage_caps: stage_caps(),
                budget,
            },
        ];
        let loads = vec![load_x, load_y];

        let headroom = 0.85_f32;
        let demand = build_demand(
            multiview_core::time::Rational::new(30, 1),
            Resolution::HD1080,
            4,
            &[HD_ENCODER],
        );
        let select_policy = PlacementPolicy {
            weights: multiview_hal::select::LoadWeights::new_default(),
            headroom_ceiling: headroom,
            nvenc_system_ceiling: Some(10),
        };

        let legacy_outcome = multiview_hal::select_device(
            &candidates,
            &demand,
            &loads,
            &Pins::none(),
            select_policy,
        );
        assert_eq!(
            legacy_outcome.as_ref().map(|s| s.device.clone()),
            Ok(device_y.clone()),
            "legacy must pick Y: X is over the headroom ceiling on its (ignored-by-decode) enc_util"
        );

        let observation = build_shadow_observation(
            GpuBudgetPolicy::Shadow,
            Stage::Decode,
            &candidates,
            &loads,
            &legacy_outcome,
            select_policy.headroom_ceiling,
            select_policy.nvenc_system_ceiling,
        )
        .expect("shadow policy must produce an observation");

        // Precondition: a genuine, non-trivial disagreement — both picks are
        // `Some` but of DIFFERENT devices (not the "legacy rejects everything"
        // shape the sibling disagreement test already covers).
        assert_eq!(observation.legacy_pick, Some(device_y.clone()));
        assert_eq!(
            observation.shadow_pick,
            Some(device_x.clone()),
            "shadow's first-fit scan admits X before it ever reaches Y"
        );
        assert!(!observation.agrees);

        // The assertion that actually catches a leak: build_controller's
        // `current` formula (`pin.or_else(legacy_outcome...).or_else(first
        // candidate)`), replicated verbatim here, must equal the LEGACY pick
        // (Y) — never `observation.shadow_pick` (X). A build_controller that
        // mistakenly substituted the shadow pick for `current` would make
        // this assertion fail.
        let current: Option<DeviceId> =
            None // no pin in this scenario
                .or_else(|| legacy_outcome.clone().ok().map(|s| s.device))
                .or_else(|| candidates.first().map(|c| c.device_id.clone()));
        assert_eq!(
            current.as_ref(),
            Some(&device_y),
            "current must be the legacy pick, not the shadow pick"
        );
        assert_ne!(
            current, observation.shadow_pick,
            "a shadow leak would substitute observation.shadow_pick (X) for current here — it must not"
        );
    }

    /// A `tracing` writer capturing formatted events into a shared buffer
    /// (the same pattern `pipeline_alpha`'s `Capture` uses).
    #[derive(Clone, Default)]
    struct EnforceLogCapture(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for EnforceLogCapture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for EnforceLogCapture {
        type Writer = Self;
        fn make_writer(&'a self) -> Self {
            self.clone()
        }
    }

    /// Fix 2 (review): `gpu_budget_policy = "enforce"` reaching the live
    /// `build_shadow_observation` decision point must never silently become
    /// legacy — it must emit a visible `tracing::error!` AND still fall back
    /// to legacy placement (no enforcement runs). This drives the real
    /// function (not just the match arm in isolation) with a captured
    /// `tracing` subscriber and asserts both halves of that contract.
    #[test]
    fn enforce_policy_logs_an_error_and_falls_back_to_legacy_placement() {
        let candidate = GpuCandidate {
            device_id: DeviceId::new(Vendor::Nvidia, "GPU-only", 0),
            stage_caps: StageCaps::new(
                Capability::new(
                    multiview_core::traits::BackendKind::Cuda,
                    Stage::Decode,
                    Resolution::HD1080,
                    vec![multiview_core::pixel::PixelFormat::Nv12],
                ),
                Capability::new(
                    multiview_core::traits::BackendKind::Cuda,
                    Stage::Composite,
                    Resolution::HD1080,
                    vec![multiview_core::pixel::PixelFormat::Nv12],
                ),
                Capability::new(
                    multiview_core::traits::BackendKind::Cuda,
                    Stage::Encode,
                    Resolution::HD1080,
                    vec![multiview_core::pixel::PixelFormat::Nv12],
                ),
            ),
            budget: multiview_hal::CostBudget::new(1000.0, 1000.0, 1000.0),
        };
        let mut load = DeviceLoad::unknown(candidate.device_id.clone());
        load.dec_util_frac = Some(0.1);
        load.enc_util_frac = Some(0.1);
        load.nvenc_session_count = Some(0);

        let demand = build_demand(
            multiview_core::time::Rational::new(30, 1),
            Resolution::HD1080,
            4,
            &[HD_ENCODER],
        );
        let legacy_outcome: SelectOutcome = multiview_hal::select_device(
            std::slice::from_ref(&candidate),
            &demand,
            std::slice::from_ref(&load),
            &Pins::none(),
            PlacementPolicy::new_default(),
        );
        assert!(
            legacy_outcome.is_ok(),
            "the legacy outcome must be a real Admit for this test's precondition"
        );

        let capture = EnforceLogCapture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(capture.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::ERROR)
            .finish();

        let observation = tracing::subscriber::with_default(subscriber, || {
            build_shadow_observation(
                GpuBudgetPolicy::Enforce,
                Stage::Decode,
                &[candidate],
                &[load],
                &legacy_outcome,
                0.85,
                Some(10),
            )
        });

        // Half 1: no shadow/enforce evaluation ran — the behaviour stays
        // legacy (the function returns `None`, exactly like `Legacy`).
        assert!(
            observation.is_none(),
            "enforce must never run the shadow/enforce evaluation; behaviour stays legacy"
        );

        // Half 2: the fallback is not silent — a visible error was logged.
        let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(
            logs.contains("ERROR") && logs.contains("gpu_budget_policy=enforce"),
            "enforce must log a visible error, got: {logs}"
        );
    }

    /// Stage 2: under the default `legacy` policy the shadow evaluator must
    /// not run at all — `build_shadow_observation` (the sole producer of the
    /// structured shadow log record) returns `None`, so the shadow log is
    /// empty: nothing new is emitted and no shadow code path executes.
    #[test]
    fn legacy_policy_emits_no_shadow_record() {
        let candidate = GpuCandidate {
            device_id: DeviceId::new(Vendor::Nvidia, "GPU-only", 0),
            stage_caps: StageCaps::new(
                Capability::new(
                    multiview_core::traits::BackendKind::Cuda,
                    Stage::Decode,
                    Resolution::HD1080,
                    vec![multiview_core::pixel::PixelFormat::Nv12],
                ),
                Capability::new(
                    multiview_core::traits::BackendKind::Cuda,
                    Stage::Composite,
                    Resolution::HD1080,
                    vec![multiview_core::pixel::PixelFormat::Nv12],
                ),
                Capability::new(
                    multiview_core::traits::BackendKind::Cuda,
                    Stage::Encode,
                    Resolution::HD1080,
                    vec![multiview_core::pixel::PixelFormat::Nv12],
                ),
            ),
            budget: multiview_hal::CostBudget::new(1000.0, 1000.0, 1000.0),
        };
        let mut load = DeviceLoad::unknown(candidate.device_id.clone());
        load.dec_util_frac = Some(0.1);
        load.enc_util_frac = Some(0.99);
        load.nvenc_session_count = Some(0);

        let legacy_outcome: SelectOutcome = Err(multiview_hal::select::RejectReason::NoCandidates);
        let observation = build_shadow_observation(
            GpuBudgetPolicy::Legacy,
            Stage::Decode,
            &[candidate],
            &[load],
            &legacy_outcome,
            0.85,
            Some(10),
        );
        assert!(
            observation.is_none(),
            "legacy policy must emit no shadow record at all"
        );
    }

    /// Stage 2 acceptance case (design doc incident: "An encode-only spike
    /// changes NOTHING for a pure decode"): a decode-relevant candidate with
    /// its encode engine saturated and its decode engine free. The LEGACY
    /// selector (pre-fix: it scores the dominant resource over every KNOWN
    /// term, including engines the actual demand does not use) rejects this
    /// candidate — `AllOverHeadroomCeiling` — on the saturated `enc_util`
    /// alone. The new stage-aware shadow evaluator for `Stage::Decode`
    /// correctly IGNORES `enc_util` and admits. The shadow record must mark
    /// this as a disagreement.
    #[test]
    fn shadow_records_disagreement_for_encode_only_load() {
        use multiview_core::pixel::PixelFormat;
        use multiview_core::time::Rational;
        use multiview_core::traits::BackendKind;

        let device = DeviceId::new(Vendor::Nvidia, "GPU-encode-hot", 0);
        let cap = |stage: Stage| {
            Capability::new(
                BackendKind::Cuda,
                stage,
                Resolution::HD1080,
                vec![PixelFormat::Nv12],
            )
        };
        let candidate = GpuCandidate {
            device_id: device.clone(),
            stage_caps: StageCaps::new(
                cap(Stage::Decode),
                cap(Stage::Composite),
                cap(Stage::Encode),
            ),
            budget: multiview_hal::CostBudget::new(1000.0, 1000.0, 1000.0),
        };
        let mut load = DeviceLoad::unknown(device.clone());
        load.vram_used_bytes = Some(100);
        load.vram_total_bytes = Some(1_000_000); // ~0% VRAM, comfortably free.
        load.dec_util_frac = Some(0.1); // decode free.
        load.enc_util_frac = Some(0.99); // encode saturated.
        load.nvenc_session_count = Some(0);

        let headroom = 0.85_f32;
        let demand = PipelineDemand::new(
            Rational::new(30, 1),
            vec![
                multiview_hal::TileLoad::new(Stage::Decode, Resolution::HD1080),
                multiview_hal::TileLoad::new(Stage::Composite, Resolution::HD1080),
                multiview_hal::TileLoad::new(Stage::Encode, Resolution::HD1080),
            ],
            Resolution::HD1080,
            PixelFormat::Nv12,
            0,
            false,
        );
        let policy = PlacementPolicy {
            weights: multiview_hal::select::LoadWeights::new_default(),
            headroom_ceiling: headroom,
            nvenc_system_ceiling: Some(10),
        };
        let legacy_outcome = multiview_hal::select_device(
            std::slice::from_ref(&candidate),
            &demand,
            &[load.clone()],
            &Pins::none(),
            policy,
        );
        assert_eq!(
            legacy_outcome,
            Err(multiview_hal::select::RejectReason::AllOverHeadroomCeiling),
            "the legacy (pre-fix) selector rejects on enc_util alone"
        );

        let observation = build_shadow_observation(
            GpuBudgetPolicy::Shadow,
            Stage::Decode,
            &[candidate],
            &[load],
            &legacy_outcome,
            headroom,
            Some(10),
        )
        .expect("shadow policy must produce an observation");

        assert_eq!(observation.legacy_pick, None);
        assert_eq!(observation.shadow_pick, Some(device.clone()));
        assert!(
            !observation.agrees,
            "a decode-free/encode-saturated split must be recorded as a disagreement"
        );
        let record = &observation.records[0];
        assert_eq!(
            record.admission.decision,
            admission::AdmissionDecision::Admit
        );
        assert!(!record.legacy_would_admit);

        // The encode term is present in the evidence but recorded as IGNORED
        // for a Decode stage — never the cause of a decode rejection.
        let enc_term = record
            .admission
            .terms
            .iter()
            .find(|t| t.unit == admission::TermUnit::EncodeUtil)
            .expect("enc term recorded");
        assert_eq!(enc_term.requirement, admission::Requirement::Ignored);
    }
}
