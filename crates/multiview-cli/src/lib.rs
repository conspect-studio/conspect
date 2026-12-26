//! # multiview-cli
//!
//! The library half of the `multiview` binary: the argument grammar
//! ([`cli`]), the `validate` subcommand ([`validate`]), the `run`
//! subcommand's headless software engine ([`run`]), and — behind the
//! off-by-default `ffmpeg` feature — the real libav\* end-to-end pipeline
//! (`pipeline`: ingest → composite → encode-once → fan out to file/HLS sinks).
//!
//! The binary ([`crate`]'s `main.rs`) is a thin shell that parses
//! [`cli::Cli`] and dispatches to these modules. Keeping the logic in a library
//! target lets the integration tests under `tests/` exercise the *real* code
//! paths — config validation and the deterministic headless engine — with no
//! process spawning.
//!
//! ## What `run --headless` proves
//!
//! `run --headless` is a pure-software, GPU-free, FFmpeg-free end-to-end smoke
//! of **invariant #1 (output-clock)**: it builds the protected output core
//! ([`multiview_engine`]) wired from a validated layout — the fixed-cadence
//! [`multiview_engine::OutputClock`], the CPU reference [`multiview_engine::CompositorDrive`],
//! and one [`multiview_framestore::TileStore`] per source — attaches built-in
//! test-pattern sources that publish synthetic NV12 frames into those stores,
//! and drives exactly one composited frame per tick for the requested number of
//! ticks. It reports frames produced, the measured cadence, and that the output
//! never faltered (frames == ticks, monotone PTS).
//!
//! ## Isolation (invariant #10)
//!
//! The headless engine consumes engine state through the engine's own outbound
//! [`multiview_engine::EnginePublisher`] (the wait-free latest-state slot + the
//! drop-oldest broadcast). The CLI is a best-effort observer: it never holds a
//! lock the engine needs and never makes the engine `.await` it.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// Default capacity of the process log-tail ring (ADR-0060 §4.4): the last
/// ~2000 structured records are retained for `GET /api/v1/logs`, drop-oldest.
pub const LOG_RING_CAPACITY: usize = 2000;

/// The environment variable naming an explicit `yt-dlp` binary path (ADR-0015
/// §6), taking precedence over `[system.youtube] yt_dlp_path` — the service
/// user's `PATH` may not include where an operator installed it (e.g.
/// `~/.local/bin`). Matches the existing `MULTIVIEW_*` override naming pattern
/// (`MULTIVIEW_CONTROL_TOKEN`, `MULTIVIEW_LICENCE_*`, …).
#[cfg(feature = "youtube")]
pub const YOUTUBE_YT_DLP_PATH_ENV: &str = "MULTIVIEW_YOUTUBE_YT_DLP_PATH";

/// Resolve the effective explicit `yt-dlp` path for this run: the
/// [`YOUTUBE_YT_DLP_PATH_ENV`] environment variable when set and non-empty,
/// else `[system.youtube] yt_dlp_path` from `config`, else `None` (resolve on
/// `PATH`). Pure over its inputs except for the one environment read, so the
/// precedence is unit-testable without mutating process-global config.
#[cfg(feature = "youtube")]
#[must_use]
pub fn youtube_resolver_path(config: &multiview_config::MultiviewConfig) -> Option<String> {
    youtube_resolver_path_from(
        std::env::var(YOUTUBE_YT_DLP_PATH_ENV).ok(),
        config
            .system
            .as_ref()
            .and_then(|s| s.youtube.as_ref())
            .and_then(|y| y.yt_dlp_path.clone()),
    )
}

/// The pure precedence rule behind [`youtube_resolver_path`]: the env value
/// wins when set and non-empty, else the config value when set and non-empty,
/// else `None`.
#[cfg(feature = "youtube")]
#[must_use]
fn youtube_resolver_path_from(env: Option<String>, config: Option<String>) -> Option<String> {
    env.filter(|s| !s.is_empty())
        .or_else(|| config.filter(|s| !s.is_empty()))
}

#[cfg(all(test, feature = "youtube"))]
mod youtube_resolver_path_tests {
    use super::youtube_resolver_path_from;

    #[test]
    fn env_takes_precedence_over_config() {
        assert_eq!(
            youtube_resolver_path_from(
                Some("/opt/yt-dlp/yt-dlp".to_owned()),
                Some("/usr/local/bin/yt-dlp".to_owned())
            ),
            Some("/opt/yt-dlp/yt-dlp".to_owned())
        );
    }

    #[test]
    fn config_is_used_when_env_is_absent() {
        assert_eq!(
            youtube_resolver_path_from(None, Some("/usr/local/bin/yt-dlp".to_owned())),
            Some("/usr/local/bin/yt-dlp".to_owned())
        );
    }

    #[test]
    fn an_empty_env_value_falls_back_to_config() {
        assert_eq!(
            youtube_resolver_path_from(Some(String::new()), Some("/opt/yt-dlp".to_owned())),
            Some("/opt/yt-dlp".to_owned())
        );
    }

    #[test]
    fn neither_set_resolves_on_path() {
        assert_eq!(youtube_resolver_path_from(None, None), None);
    }
}

/// The process-global log-tail ring, set once by the binary's `init_tracing`
/// (which installs the telemetry capture layer feeding the same `Arc`) and read
/// by the control-plane wiring ([`log_ring`]). A `OnceLock` so the singleton is
/// established at startup before any subcommand runs. Lives in the **library**
/// (not the binary) so [`control`] can read it in both the binary and the lib's
/// integration tests. Bounded drop-oldest, read-only — it can never
/// back-pressure the engine (invariant #10).
static LOG_RING: std::sync::OnceLock<std::sync::Arc<multiview_telemetry::LogRing>> =
    std::sync::OnceLock::new();

/// Publish the process log-tail ring (set-once). The binary calls this from
/// `init_tracing` with the same `Arc` the telemetry capture layer feeds; a
/// redundant set is ignored. Returns whether this call established the ring.
pub fn set_log_ring(ring: std::sync::Arc<multiview_telemetry::LogRing>) -> bool {
    LOG_RING.set(ring).is_ok()
}

/// The process log-tail ring the capture layer feeds, if logging was
/// initialized. [`control::bind_and_serve`] wires this into the `AppState` so
/// `GET /api/v1/logs` serves live captured records; `None` (no capture
/// installed) leaves the `AppState`'s empty default ring.
#[must_use]
pub fn log_ring() -> Option<std::sync::Arc<multiview_telemetry::LogRing>> {
    LOG_RING.get().map(std::sync::Arc::clone)
}

/// Build-time GPU-capability cross-check + health-warning emit (SA-0 / ADR-0035):
/// detect when a real GPU is present but the wgpu compositor resolved a
/// software/CPU adapter (the silent CPU fallback) and emit a latched, actionable
/// `gpu-present-no-vulkan-adapter` warning through the engine's drop-oldest
/// publisher. A thin seam over the pure hal cross-check + the control emit helper.
pub mod av_sync;
pub mod boot;
pub mod capability_warn;
pub mod cli;
/// Config-file watch (ADR-W020): hot-reload the impacted parts of the boot
/// config when the file changes externally — through the SAME apply machinery
/// the Web/API uses; an invalid file changes nothing (warn + health event).
pub mod config_watch;
pub mod control;
/// Decode size follows the active layout: the size decisions, debounce and the
/// make-before-break decoder handover. Feature-independent; `pipeline` wires it
/// to libav.
pub mod display_size;
pub mod event_journal;
pub mod hls_event_observer;
pub mod last_good;
/// The Conspect entitlement-plane wiring for the cli (CONSPECT-2b/10, ADR-0050):
/// the shared lease store, the published [`licence::WatermarkSignal`] the engine
/// bake samples lock-free (S3), and the sampled [`multiview_licence::EnforcementLevel`]
/// the startup gate (S1) consults. Always compiled — the entitlement *state model*
/// renders consistently regardless of features (ADR-0050 §7).
pub mod licence;
/// Live segment delay estimation and source-side release scheduling.
pub mod live_buffer;
pub mod live_overlays;
pub mod live_sources;
/// Off-hot-path **program-bus loudness telemetry** (AUD-8): a read-only EBU R128
/// compliance meter that taps the emitted (post-loudnorm) program audio and
/// pushes a conflated [`multiview_events::AudioLoudness`] sample (M/S/I/LRA/dBTP +
/// compliance reference) onto the engine's drop-oldest event stream at ~10 Hz, so
/// the WebUI loudness meter lights up. Read-only and non-blocking — it can never
/// back-pressure the engine (inv #10). Always compiled (the pure meter is
/// GPU/FFmpeg-free); the bake-consumer wiring lives behind the `ffmpeg` pipeline.
pub mod loudness_telemetry;
/// Off-hot-path program-bus peak/RMS meter telemetry (`audio.meter`, ~30 Hz,
/// conflated + drop-oldest; inv #10) published from the bake consumer.
pub mod meter_telemetry;
/// The CONSPECT local-metrics retention feed (engine-seam S5; ADR-0052 §3): an
/// off-hot-loop, read-only subscriber that mirrors live engine events
/// (utilisation / per-input reconnect / incident markers) into the
/// consent-independent [`multiview_telemetry::retention::RetentionStore`].
/// Independent of telemetry consent.
pub mod metrics_retention;
/// Startup multicast/container network advisory detector (ADR-0040).
pub mod network_warn;
pub mod nft_floor;
/// The `multiview node` display-node subcommand (DEV-B5 / ADR-0045): the
/// software bootstrap — node config parse/validate, the keypair-bound
/// enrollment request + display pairing code, the node clock-mode policy, and
/// the §8 presentation frame chooser. Always compiled and CI-tested; the live
/// ingest → scanout path is a hardware follow-on.
pub mod node;
/// Independent source HLS encoder workers.
#[cfg(feature = "ffmpeg")]
pub mod on_demand;
/// Build-capability gating for configured outputs (DEV-B1 / ADR-0044): a
/// `display` output must FAIL a non-`display-kms` build with a clear error —
/// never be silently skipped. Always compiled, so the default build tests the
/// rejection path and a `display-kms` build tests the acceptance path.
pub mod outputs;
/// The live adaptive-placement execution loop (GPU-5c): the off-hot-path
/// `LoadPoller → SwapCell` poll + `PlacementController` observe/dispatch loop
/// that activates GPU-5b's inert controller, records the placement counters,
/// emits `ShedLoad`, and drives the engine make-before-break crosspoint.
pub mod placement;
pub mod preview;
pub mod restart;
pub mod run;
#[cfg(test)]
mod source_event_automation_e2e;
pub mod source_event_hls_bridge;
pub mod source_event_ingest;
pub mod source_event_packet;
pub mod source_event_runtime;
pub mod source_event_service;
pub mod source_event_test_inject;
/// Map the HAL probe + compiled features + resolved compositor adapter onto the
/// [`multiview_control::system::SystemCapabilities`] DTO for
/// `GET /api/v1/system/capabilities` (ADR-W030). A static startup snapshot
/// (invariant #10).
pub mod system_capabilities;
pub mod system_metrics;
/// The engine uplink client (Android connect): revoke sync over the backend hub.
#[cfg(feature = "heartbeat")]
pub mod uplink;
/// Live WHEP preview egress provider (ADR-P006), gated behind `webrtc-native`:
/// wires the native `multiview-webrtc` `WhepEgress` into the control plane so a
/// browser can WHEP-play a preview tap over real DTLS/SRTP, with audio, on all
/// scopes. Strictly isolated (invariant #10): it samples wait-free taps and
/// pushes into bounded drop-oldest feeds; the driver never awaits a client.
#[cfg(feature = "webrtc-native")]
pub mod whep;

/// Build-capability gating for `[timing].ptp_phc` (DEV-C1 / ADR-M010): a
/// configured PHC device must FAIL a non-`ptp` build at startup with a clear
/// error — never be silently downgraded to the system clock (the DEV-B1
/// fail-fast precedent). Always compiled, so the default build tests the
/// rejection path and a `ptp` build tests the acceptance path.
pub mod timing_gate;
/// The ~1 Hz outbound presentation-epoch publisher (DEV-C1 / ADR-M010): one
/// `WallClockRef` per program on the control WS (`timing.status`, conflated)
/// plus the shared HLS-PDT cell, derived off the hot path from the run's
/// tick-0 anchor and the disciplined wall clock. Never paces the tick loop
/// (invariant #1).
pub mod timing_status;
pub mod validate;

/// The overlay draw-data baker (feature `overlay`): builds the per-frame overlay
/// primitives — clock label, dB meter, safe-area, tally, burned-in subtitles —
/// that the run paths bake into the composited program off the hot path.
#[cfg(feature = "overlay")]
pub mod overlays;

/// The **real wall-clock time-of-day source** for the on-screen clock overlay
/// (feature `overlay`): reads the OS `CLOCK_REALTIME` via `std` (no NTP
/// reimplementation), exposes an injectable [`wallclock::WallClock`] seam for
/// tests, and carries the [`multiview_overlay::clock::TimeRef`] reference badge. The
/// displayed time-of-day is sampled live at bake time (anti-drift), never derived
/// from the output-tick counter — the engine's output cadence stays untouched.
#[cfg(feature = "overlay")]
pub mod wallclock;

/// In-process **synthetic video sources** (ADR-0027): colour bars, a solid
/// colour, and a full-frame clock — rendered to NV12 and published into a
/// `TileStore` like any decoded feed. `bars`/`solid` build everywhere; the clock
/// renderer needs the `overlay` feature.
pub mod synth;

/// The BOM weather synthetic source: render worker side + poller spawn.
pub mod weather_source;

/// Process-wide last-resolve-failure registry for `youtube` sources
/// (ADR-0015): mirrors `av_sync`'s pattern so the honest `yt-dlp` resolve
/// failure reason reaches the status API/UI, not just the `tracing` log.
#[cfg(feature = "youtube")]
pub mod youtube_status;

/// Graphics (CG) sources: prepared items and playout channel buses.
pub mod graphics_source;

/// The **media-player transport** state machine (ADR-0057 + ADR-0097): the
/// pure, deterministic playout core (load/cue/play/pause/stop/seek, in-place
/// loop, and the vamp-and-exit extension) that drives a pre-declared
/// media-player channel. Feature-independent (no libav/GPU), so it builds and
/// is property-tested in the CI-green default build; the `ffmpeg`-gated ingest
/// executor in [`pipeline`] performs the [`player::PlayerAction`]s it returns.
pub mod player;

#[cfg(feature = "ffmpeg")]
mod binding_delivery;
/// The engine side of a cast output (ADR-0111): activation gate, pre-roll
/// ring, directory ownership and the packager sink.
#[cfg(feature = "ffmpeg")]
pub mod cast_output;
/// Bounded process exit after a fatal fault or a stop signal (#309).
pub mod exit_watchdog;
/// The `MoQ` ingest drive loop (docs/architecture/moq-ingest.md).
#[cfg(any(feature = "moq-output", feature = "webrtc-native"))]
pub mod live_av;
#[cfg(feature = "moq-output")]
pub mod moq_ingest;
/// Existing encoded output conversion and authorized MoQ family adapter.
#[cfg(feature = "moq-output")]
pub mod moq_outputs;
/// Output routing take state machine and live encoders (ADR-0108 slice 1).
#[cfg(feature = "ffmpeg")]
pub mod output_routing;
/// The control-plane adapter over the output routing handle (ADR-0108).
#[cfg(feature = "ffmpeg")]
pub mod output_routing_control;
#[cfg(feature = "ffmpeg")]
pub mod output_window_registry;
/// The passthrough routing key (`PassthroughLive`, output-routing §12.5, #344).
#[cfg(feature = "ffmpeg")]
pub mod passthrough_live;
/// Passthrough ingest tap registry and writer (output-routing §12.5, #344).
#[cfg(feature = "ffmpeg")]
pub mod passthrough_tap;
/// The full libav\* end-to-end `multiview run` pipeline (ingest → composite →
/// encode-once → fan out to file/HLS sinks). Behind the off-by-default `ffmpeg`
/// feature so the baseline build stays pure-Rust; software H.264/H.265 needs
/// `gpl-codecs` on top.
#[cfg(feature = "ffmpeg")]
pub mod pipeline;
#[cfg(feature = "ffmpeg")]
mod rendition_dispatch;
/// Routed outputs' audio: per-output private AAC buses + take crossfade.
#[cfg(feature = "ffmpeg")]
mod routing_audio;
// Planning uses compile-feature probes only and needs no native FFmpeg linkage.
pub mod rendition_plan;
#[cfg(feature = "ffmpeg")]
pub mod rendition_workers;

/// Source pixels to the canvas matrix and range at ingest (#310).
#[cfg(feature = "ffmpeg")]
mod source_colour;
/// Which configured sources have a consumer, derived from the document
/// (`docs/architecture/demand-driven-sources.md`).
pub mod source_demand;

/// First-slice Program/Preview launcher wiring: the real M/E handle, its bounded
/// PVW demand-lease owner and the separate preview monitor tap, in one place the
/// production run path and the CLI integration test share. Behind `ffmpeg` with
/// the pipeline it attaches to.
#[cfg(feature = "ffmpeg")]
pub mod switcher_runtime;

/// The run's demand rail driver: starts and stops a source's video and audio
/// rails as consumers come and go. Behind `ffmpeg` (it spawns real ingest).
#[cfg(feature = "ffmpeg")]
pub mod source_rails;

/// Live HLS segment fetcher: parallel byte-range segment downloads served to
/// the libav demuxer from memory over loopback, so a source whose single TCP
/// flow delivers below real time still plays. Behind the `ffmpeg` feature.
#[cfg(feature = "ffmpeg")]
pub mod hls_fetch;
/// Dual-stack SRT listener input: one native socket per listener URL, relayed
/// to libav over loopback. Behind the off-by-default `srt-libsrt` feature
/// (ADR-0039 decision 10, amended): the native `multiview-srt-sys` leaf is a
/// separate opt-in from plain `ffmpeg`, since only a `[::]`/wildcard listener
/// URL needs it (caller/rendezvous SRT stays on `FFmpeg`'s own `srt://`).
#[cfg(feature = "srt-libsrt")]
pub mod srt_ingest;

/// Per-source **runtime audio ingest** (AUD-2): the audio peer of the video
/// decode thread. Opens + decodes each file/URL source's audio on its own
/// thread into a lock-free per-source `AudioStore` (canonical 48 kHz stereo),
/// under the same supervised-reconnect bracket the video ingest uses. The output
/// clock samples those stores via the `ProgramBus` per tick — never paced or
/// stalled by a source (invariants #1/#10). Behind the `ffmpeg` feature.
#[cfg(feature = "ffmpeg")]
pub mod audio;

/// Native in-pipeline **HLS WebVTT caption ingest**: resolve a source's subtitle
/// rendition from its HLS master playlist, demux + decode it on an isolated
/// reader thread, and publish cues into a per-source store the overlay baker
/// samples per output tick (per-tile burn-in). Behind the `ffmpeg` feature.
#[cfg(feature = "ffmpeg")]
pub mod captions;

/// Why a source that asks for captions can show none, for the health page (#1025).
#[cfg(feature = "ffmpeg")]
pub mod caption_status;

/// Pure-Rust parsing of an HLS `WebVTT` subtitle rendition (#526): the media
/// playlist, the `.vtt` segments and their `X-TIMESTAMP-MAP`, bounded.
#[cfg(feature = "ffmpeg")]
pub mod vtt_rendition;

/// WHIP **ingest** wiring (ADR-T014): the `WhipProvider` implementation over the
/// `multiview-webrtc` native endpoint, the per-source publisher rendezvous
/// registry, and the supervised `drive_webrtc` loop that decodes a publisher's
/// depacketized H.264/Opus into the standard `TileStore`/`AudioStore` pipeline.
/// Behind the off-by-default `webrtc-native` feature (the str0m endpoint +
/// ffmpeg decode); the WHIP source tile rides `NO_SIGNAL` until a publisher
/// arrives and the publisher can never pace/back-pressure the engine
/// (invariants #1/#2/#10).
#[cfg(feature = "webrtc-native")]
pub mod webrtc_ingest;

/// Shared `[webrtc]` config → `multiview_webrtc::config::EndpointConfig` mapping
/// (ADR-0048 §1/§9): the dual-stack UDP port, advertised host candidates, session
/// caps, CORS, and the STUN/TURN ICE servers (incl. the in-driver TURN client's
/// credentials, ADR-0048 §5.1). Used by the WHIP ingest wiring
/// ([`webrtc_ingest`]), the WHEP egress preview wiring ([`whep`]), and the
/// WHEP-serve / `whip_push` output wiring ([`webrtc_outputs`]) so the ICE/TURN
/// mapping is defined once, never duplicated. Behind `webrtc-native`.
#[cfg(feature = "webrtc-native")]
pub mod webrtc_endpoint;

/// The cast `SRT` rung's engine half (ADR-0114 slice 6): the dedicated
/// listener, one-time selectors and bounded per-attachment queues.
#[cfg(all(feature = "srt-libsrt", feature = "ffmpeg"))]
pub mod cast_srt;

/// The cast `WebRTC` rung's engine half (ADR-0114 slice 5).
#[cfg(all(feature = "webrtc-native", feature = "ffmpeg"))]
pub mod cast_webrtc;
/// WHEP-serve + WHIP-push **output** wiring (ADR-0049): the program is encoded
/// once (invariant #7) and a `webrtc` output WHEP-serves it to N browser viewers
/// while a `whip_push` output publishes it to a remote WHIP ingest, both fed the
/// same coded packets over a bounded drop-oldest egress feed (invariants #1/#10).
/// Behind the off-by-default `webrtc-native` feature (the str0m endpoint + the
/// reqwest WHIP signaller).
#[cfg(feature = "webrtc-native")]
pub mod webrtc_outputs;
/// Mix-minus return audio on a `webrtc` / `whip_push` output (#1070
/// follow-up 2): a per-output Opus pump onto the output's egress feed.
#[cfg(feature = "webrtc-native")]
pub mod webrtc_return_audio;

/// The network front door (ADR-0107 slice 1): one dual-stack UDP socket for
/// MoQ and WebRTC, on its own runtime, when `[network]` is configured.
pub mod frontdoor;

/// Front-door ACME boot wiring (ADR-0107 section 5a, slice 5): bootstrap
/// certificate, ACME service, alarm hook, setup code. Behind `acme`, unix.
#[cfg(all(feature = "acme", unix))]
pub mod tls_boot;

/// The `multiview tls ...` subcommand: status, setup-code, set-credential,
/// issue, over the loopback admin listener (or offline from `state_dir`).
pub mod tls_cli;

/// The **single-socket** WebRTC orchestration (ADR-0048 §4): binds ONE shared
/// dual-stack UDP socket and adopts every WebRTC role onto it — preview WHEP, WHIP
/// ingest, WHEP-serve outputs, and `whip_push` outputs — fixing the box-validation
/// defect B where each role bound `webrtc.udp_port` independently and the 2nd/3rd
/// bind hit `EADDRINUSE` and silently degraded. Behind `webrtc-native`.
#[cfg(feature = "webrtc-native")]
pub mod webrtc_unified;

/// A routed stored layout's integer aux canvas (ADR-0108 slice 3).
pub mod aux_layout;
/// The multiview overlay layers on a routed layout's aux canvas.
#[cfg(feature = "overlay")]
pub mod aux_overlays;
/// Content-fault probe construction shared by Program and routed layouts.
#[cfg(feature = "overlay")]
pub mod fault_probes;
/// Runs picture fault detection beside the output clock (#773).
#[cfg(all(feature = "ffmpeg", feature = "overlay"))]
mod fault_watch;
/// Per-output format convert with a shared per-tick cache (#342).
pub mod format_convert;
/// Stored layouts as M/E sources (#307): the engine side of the registry.
pub mod me_layouts;
/// Pure-integer NV12 cell scaler (monitor wall, routing aux canvases).
pub mod nv12_blit;
/// Pure-integer fit maths for per-output formats (#342).
pub mod output_fit;
/// The `routing-aux` thread: routed feeds (ADR-0108 slices 1 and 3).
pub mod routing_aux;
/// Subtitle slots on outputs (slice F #345): the off-clock cue sampler that
/// fills HLS WebVTT renditions from each slot's patched source.
pub mod subtitle_slots;
/// Upright, contained placement of a contributed (phone) picture in its tile.
pub mod upright_fit;

/// The shared monitor wall (ADR-0103): one composed, once-encoded MoQ stream.
#[cfg(feature = "moq-output")]
pub mod monitor_wall;
#[cfg(feature = "ffmpeg")]
pub(crate) mod optional_rendition;
#[cfg(feature = "ffmpeg")]
pub(crate) mod preview_fanout;
#[cfg(feature = "ffmpeg")]
pub mod preview_runtime;
#[cfg(feature = "ffmpeg")]
pub mod preview_vertical;
