//! Single-socket WebRTC orchestration (ADR-0048 §4, box-validation defect B).
//!
//! Binds **one** shared dual-stack UDP socket via
//! [`UnifiedEndpoint`](multiview_webrtc::transport::UnifiedEndpoint) and adopts
//! **every** WebRTC role onto it — preview WHEP egress, WHIP ingest, WHEP-serve
//! outputs, and `whip_push` outputs — then spawns the **one** driver task that
//! demultiplexes all of them. Previously the cli bound `webrtc.udp_port` once per
//! role (preview + WHIP + WHEP-serve + each whip_push), so the 2nd/3rd `bind` hit
//! `EADDRINUSE` and silently degraded those roles to "unavailable"; with preview +
//! WHIP + WHEP-serve in one config, WHIP ingest and WHEP-serve were dead. This is
//! the wiring that makes the single-socket model the cli's actual path.
//!
//! ## Isolation (invariants #1 / #10)
//!
//! The one driver task owns the socket and never `.await`s a peer; per-role media
//! crosses only bounded drop-oldest rings/feeds. The preview encode runs on its
//! own pump thread that touches only `SampleFeed`s (filled there, drained by the
//! driver), never the socket — a clean producer/consumer split.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use multiview_config::MultiviewConfig;
use multiview_webrtc::transport::UnifiedEndpoint;
use multiview_webrtc::whep_egress::WhepEgress;

use crate::webrtc_endpoint::endpoint_config_from;
use crate::webrtc_ingest::WhipRegistry;
use crate::webrtc_outputs::EgressRegistry;

/// The control-plane providers wired to the one shared socket, returned to the
/// control-plane bring-up. Any role absent from the config is `None` (its routes
/// keep the default `503`/JPEG-shed behaviour).
pub struct UnifiedWebrtc {
    /// The WHEP **preview** provider (program/input/output scope previews).
    pub whep: Option<multiview_control::SharedWhep>,
    /// The WHIP **ingest** provider (`POST /api/v1/whip/{source}`).
    pub whip: Option<multiview_control::SharedWhip>,
    /// The WHEP-serve **output** provider (`POST /api/v1/whep/{output}`).
    pub whep_output: Option<multiview_control::SharedWhepOutput>,
    /// The cast `WebRTC` rung (ADR-0114 slice 5; `POST /cast/<token>/whep`),
    /// on the same serve lane; `None` without a cast output.
    pub cast_webrtc: Option<multiview_control::cast_webrtc::SharedCastWebRtc>,
}

/// Bind the one shared socket, adopt every configured WebRTC role onto it, spawn
/// the single driver task, and return the control-plane providers (defect B).
///
/// On a bind failure the whole subsystem sheds honestly: preview falls back to
/// JPEG (`whep: None` ⇒ the gated provider reports unavailable) and the WHIP /
/// WHEP-serve routes keep their default `503` — exactly as the per-role binds did,
/// but now from a single point of failure (the one socket) instead of three.
#[must_use]
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one flat wiring sequence per WebRTC role, plus the optional front-door lane (ADR-0107)"
)]
pub fn spawn_unified_webrtc(
    config: &MultiviewConfig,
    program_slot: crate::preview::ProgramSlot,
    shared_stores: crate::live_sources::SharedStores,
    program_audio: Option<crate::preview::ProgramAudioSlot>,
    return_audio: crate::preview::ReturnAudioTaps,
    webrtc_registry: WhipRegistry,
    egress_registry: &EgressRegistry,
    demand: Option<multiview_control::SharedSourceDemand>,
    #[cfg(feature = "moq-output")] wall: Option<crate::preview::WallPictureSlot>,
    front_door: Option<(multiview_frontdoor::RtcLane, tokio::runtime::Handle)>,
    ice_tcp: Option<multiview_frontdoor::IceTcpLane>,
) -> UnifiedWebrtc {
    let mut endpoint_config = endpoint_config_from(config);
    // With the front door (ADR-0107), WebRTC rides its shared socket: the
    // endpoint sends on a duplicate of that socket and receives from the
    // dispatcher's WebRTC lane; the driver runs on the front door's runtime.
    let (builder, shared) = match front_door {
        Some((lane, handle)) => {
            if let Some(network) = config.network.as_ref() {
                let advertised = network.advertised_ips();
                if !advertised.is_empty() {
                    endpoint_config.advertised_addresses = advertised;
                }
            }
            endpoint_config.udp_port = lane.local_addr().port();
            // ICE-TCP (slice 4): passive TCP candidates on the TCP door's port,
            // on the same advertised IPs as UDP. Only with the door's lane
            // (direct mode + `network.ice_tcp.enabled`).
            endpoint_config.ice_tcp_port = ice_tcp
                .as_ref()
                .map(multiview_frontdoor::IceTcpLane::local_port);
            let built = lane
                .send_socket()
                .map_err(|source| multiview_webrtc::error::WebRtcError::Socket {
                    addr: lane.local_addr(),
                    source,
                })
                .and_then(|send| UnifiedEndpoint::with_shared_socket(endpoint_config, send));
            (built, Some((lane, handle, ice_tcp)))
        }
        None => (UnifiedEndpoint::bind(endpoint_config), None),
    };
    let builder = match builder {
        Ok(b) => b,
        Err(err) => {
            tracing::warn!(%err, "the shared WebRTC socket failed to bind; all WebRTC roles unavailable this run (preview sheds to JPEG)");
            return UnifiedWebrtc {
                whep: None,
                whip: None,
                whep_output: None,
                cast_webrtc: None,
            };
        }
    };

    // The concrete host candidate (the unspecified bind addr is not a valid str0m
    // candidate) for the preview egress; `None` ⇒ a socket-free egress (host comes
    // from advertised addresses on each session anyway).
    let hosts = builder
        .host_candidates()
        .iter()
        .filter(|a| !a.ip().is_unspecified())
        .copied()
        .collect();

    // 1. WHIP ingest lane (only when there are `webrtc` sources).
    let want_ingest = crate::webrtc_ingest::has_webrtc_sources(config);
    let (builder, whip) = if want_ingest {
        let (builder, handle) = builder.with_ingest();
        (
            builder,
            crate::webrtc_ingest::provider_for_handle(config, handle, webrtc_registry),
        )
    } else {
        (builder, None)
    };

    // 2. WHEP-serve output lane (when there are `webrtc` outputs, or a cast
    //    output whose WebRTC rung serves viewers on the same lane).
    let want_cast = config
        .outputs
        .iter()
        .any(|o| matches!(o, multiview_config::Output::Cast { .. }));
    let want_serve = crate::webrtc_outputs::has_whep_outputs(egress_registry) || want_cast;
    let (builder, whep_output, cast_webrtc) = if want_serve {
        let (builder, handle) = builder.with_serve();
        // The registry and cast-outputs slots are installed after this runs (main.rs): the rung resolves them on use.
        let cast_webrtc = want_cast.then(|| {
            let rung: multiview_control::cast_webrtc::SharedCastWebRtc =
                Arc::new(crate::cast_webrtc::CliCastWebRtc::new(
                    handle.clone(),
                    crate::cast_output::installed_cast_windows(),
                    crate::cast_output::installed_cast_outputs(),
                ));
            rung
        });
        (
            builder,
            crate::webrtc_outputs::provider_for_handle(egress_registry, handle),
            cast_webrtc,
        )
    } else {
        (builder, None, None)
    };

    // 3. The native preview egress (always wired when the socket bound — preview is
    //    the always-available WebRTC surface).
    let egress = Arc::new(WhepEgress::with_host_candidates_tcp(
        hosts,
        builder
            .tcp_candidates()
            .first()
            .map(std::net::SocketAddr::port),
    ));
    let preview_provider = crate::whep::CliWhepProvider::for_unified(
        Arc::clone(&egress),
        program_slot,
        shared_stores,
        program_audio,
        return_audio,
    )
    .with_demand(demand)
    .with_wall({
        #[cfg(feature = "moq-output")]
        {
            wall
        }
        #[cfg(not(feature = "moq-output"))]
        {
            None
        }
    })
    .with_silence_timeout(std::time::Duration::from_millis(
        config.webrtc.preview_session_timeout.millis(),
    ));
    let builder = builder.with_preview(Arc::clone(&egress));

    // 4. `whip_push` outputs (one lane per configured output).
    let mut builder = builder;
    for spec in crate::webrtc_outputs::whip_push_specs(egress_registry) {
        let Some(signaller) =
            crate::webrtc_outputs::build_push_signaller(spec.url.clone(), spec.token.clone())
        else {
            continue;
        };
        builder = builder.with_push(spec.feed, spec.audio, signaller);
        tracing::info!(output = %spec.id, url = %spec.url, "whip_push lane on the shared socket");
    }

    // Spawn the ONE driver task that owns the socket for the run's lifetime.
    let endpoint = builder.build();
    let stop = Arc::new(AtomicBool::new(false));
    if let Some((lane, handle, ice_tcp)) = shared {
        let local = lane.local_addr();
        let ice_tcp_port = ice_tcp
            .as_ref()
            .map(multiview_frontdoor::IceTcpLane::local_port);
        handle.spawn(async move {
            if let Err(err) = endpoint.run_shared_with_tcp(lane, ice_tcp, stop).await {
                tracing::warn!(%err, "unified WebRTC endpoint driver exited");
            }
        });
        tracing::info!(%local, ?ice_tcp_port, "unified WebRTC endpoint on the front-door socket (driver on the front-door runtime)");
    } else {
        tokio::spawn(async move {
            if let Err(err) = endpoint.run(stop).await {
                tracing::warn!(%err, "unified WebRTC endpoint driver exited");
            }
        });
        tracing::info!("unified WebRTC endpoint bound (one shared socket for preview + WHIP + WHEP-serve + whip_push)");
    }

    let caps = multiview_control::FocusCaps::new(
        usize::try_from(config.webrtc.preview_max_focus).unwrap_or(usize::MAX),
        usize::try_from(config.webrtc.preview_max_focus_per_scope).unwrap_or(usize::MAX),
    );
    let gated = Arc::new(multiview_control::GatedWhep::new(
        Arc::new(preview_provider),
        caps,
        "jpeg",
    ));
    spawn_focus_reaper(Arc::clone(&gated));
    UnifiedWebrtc {
        whep: Some(gated),
        whip,
        whep_output,
        cast_webrtc,
    }
}

/// How often the liveness sweep runs. With the default 8 s silence horizon a
/// vanished viewer's slot is reusable within `8 s + 1 s`.
const REAP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Periodically free the focus slots of viewers that vanished without a `DELETE`
/// (ICE failed, DTLS closed, silent peer). Runs on its own task; it touches only
/// preview bookkeeping behind short-lived mutexes, never the engine or the output
/// clock (invariants #1 / #10), and never `.await`s a client.
fn spawn_focus_reaper(gated: Arc<multiview_control::GatedWhep>) {
    use multiview_control::WhepProvider;
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(REAP_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let ended = gated.reap_dead(std::time::Instant::now());
            if !ended.is_empty() {
                tracing::info!(sessions = ?ended, "preview viewers gone without DELETE; focus slots released");
            }
        }
    });
}
