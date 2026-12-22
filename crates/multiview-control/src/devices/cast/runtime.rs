//! The cast driver's spawn factory (DEV-D2, ADR-M011): plugs the
//! [`CastSessionActor`] into the **same**
//! [`DevicePollerRegistry`](crate::devices::DevicePollerRegistry) / factory /
//! tombstone machinery the zowietek driver established (DEV-A4) — one
//! runtime, every driver.
//!
//! The factory manages `driver = cast` devices only. What a device casts is
//! its `display.assign`: `{ output = "out-…" }` names a served HLS rendition,
//! `{ program = true }` casts the first declared rendition (every HLS output
//! is a rendition of the program canvas). A cast device with no assignment —
//! or a wall-head assignment, which is not an HLS rendition (ADR-M011) — gets
//! **no** session actor: the device record rides `ADOPTING` honestly and a
//! warning names the missing rendition, mirroring the zowietek
//! missing-address posture.

use std::sync::Arc;

use multiview_config::{Device, DeviceDriver};

use super::media::{split_authority, CastDelivery};
use super::session::{CastConnector, CastSessionActor, CastSessionConfig};
use crate::devices::zowietek::poller::PollerHandle;
use crate::devices::zowietek::runtime::{DevicePollerFactory, PollerWiring};

/// Spawns a supervised [`CastSessionActor`] per `driver = cast` device,
/// dialling through the shared connector and resolving the rendition from
/// the [`CastDelivery`] map the binary built (DEV-D1 mounts × the validated
/// `control.cast_media_base`).
pub struct CastSessionFactory<C: CastConnector + 'static> {
    connector: Arc<C>,
    delivery: Arc<CastDelivery>,
    config: CastSessionConfig,
}

impl<C: CastConnector + 'static> CastSessionFactory<C> {
    /// Build a factory over `connector` and the `delivery` map, spawning
    /// actors with `config` timings.
    #[must_use]
    pub fn new(connector: Arc<C>, delivery: Arc<CastDelivery>, config: CastSessionConfig) -> Self {
        Self {
            connector,
            delivery,
            config,
        }
    }
}

impl<C: CastConnector + 'static> DevicePollerFactory for CastSessionFactory<C> {
    fn spawn(&self, device: &Device, wiring: &PollerWiring) -> Option<PollerHandle> {
        // Only `cast` devices are ours.
        if device.driver != DeviceDriver::Cast {
            return None;
        }
        // A cast device requires an authority (config validation enforces the
        // address; the split rejects malformed ports rather than guessing).
        let address = device.address.as_deref()?;
        let Some((_host, _port)) = split_authority(address) else {
            tracing::warn!(
                device = %device.id,
                address = %address,
                "cast device address is not a valid host[:port]; no session spawned"
            );
            return None;
        };
        // An ephemeral session that plays a cast stream carries its own
        // target (the token URL) and receiver app: no rendition lookup.
        let launch = wiring.cast_sessions.launch_of(&device.id);
        let handoff = launch.as_ref().and_then(|l| l.handoff.clone());
        let (target, config, title) = if let Some(launch) = launch {
            let mut config = self.config;
            config.app_id = launch.app_id;
            (launch.media, config, Some(launch.title))
        } else {
            (self.resolve_rendition(device)?, self.config, None)
        };
        let state_store = Arc::clone(&wiring.cast_sessions);
        let state_id = device.id.clone();
        let player_state: super::session::PlayerStateHook =
            Arc::new(move |mode: &str, reason: Option<&str>| {
                state_store.set_player_state(&state_id, mode, reason);
                if matches!(mode, "playing" | "paused" | "buffering") {
                    state_store.maintenance.set_retry(&state_id, None);
                }
            });
        // The started-at stamp (DEV-D3.1): at the actor's LOAD-accept moment
        // (the receiver created our media session — the cast verifiably began)
        // stamp the ephemeral session record from the control plane's
        // injectable clock. First-write-wins in the store; a no-op for a
        // SAVED cast device's id (no ephemeral record to stamp).
        let desired = wiring.cast_sessions.maintenance.get(&device.id);
        let proof = desired
            .as_ref()
            .map(|_| super::session::media_fingerprint(&target.url));
        let mut actor = CastSessionActor::new(
            &device.id,
            Arc::clone(&self.connector),
            address,
            target,
            wiring.broadcaster.clone(),
            config,
        )
        .with_load_accepted_hook(accepted_hook(wiring, device, proof))
        .with_player_state_hook(player_state);
        if let Some(binding) = wiring.cast_sessions.receiver_of(&device.id) {
            actor = actor.with_receiver(binding, address_hook(wiring, device));
        }
        if let Some(intent) = desired {
            actor = actor.with_prior_media(intent.prior_media);
            let store = Arc::clone(&wiring.cast_sessions);
            let id = device.id.clone();
            actor = actor
                .with_prior_failures(
                    store
                        .maintenance
                        .retry(&id)
                        .map_or(0, |retry| retry.attempt),
                )
                .with_maintenance(Arc::new(move |attempt, delay, reason| {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis();
                    store.maintenance.set_retry(
                        &id,
                        Some(super::maintenance::Retry {
                            attempt,
                            delay_seconds: delay,
                            reason: reason.to_owned(),
                            next_retry_unix_ms: u64::try_from(now)
                                .unwrap_or_default()
                                .saturating_add(delay * 1000),
                        }),
                    );
                }));
        }
        if let Some(session) = handoff {
            let store = Arc::clone(&wiring.cast_sessions);
            let clock = Arc::clone(&wiring.clock);
            let id = device.id.clone();
            actor = actor
                .with_handoff(&session)
                .with_join_guard(Arc::new(move || {
                    store.mark_started(&id, (clock)().as_nanos());
                    store.get(&id).is_some()
                }));
        }
        if let Some(title) = title {
            actor = actor.with_title(&title).with_receiver_ladder();
        }
        if wiring.cast_sessions.contains(&device.id) {
            actor = actor.with_one_shot(ended_hook(wiring, device));
        }
        // Spawn inside the ambient Tokio runtime when there is one — the
        // running control plane (axum handlers, boot seeding) always has one.
        // A synchronous caller (no ambient runtime: the factory unit tests, a
        // sync embedding) enters the shared fallback runtime instead, so the
        // returned handle always carries a RUNNING actor.
        if tokio::runtime::Handle::try_current().is_ok() {
            Some(actor.spawn())
        } else {
            let runtime = fallback_runtime()?;
            let _guard = runtime.enter();
            Some(actor.spawn())
        }
    }
}

impl<C: CastConnector + 'static> CastSessionFactory<C> {
    /// The served HLS rendition a device's display assignment names.
    fn resolve_rendition(&self, device: &Device) -> Option<super::media::CastMediaTarget> {
        // Resolve what to cast from the display assignment (ADR-M011: the
        // media path is an existing HLS rendition).
        let Some(assign) = device.display.as_ref().map(|d| &d.assign) else {
            tracing::warn!(
                device = %device.id,
                "cast device has no display assignment (nothing to cast); declare \
                 display.assign = {{ output = \"…\" }} or {{ program = true }} — no session \
                 spawned, the device rides ADOPTING"
            );
            return None;
        };
        let Some(target) = self.delivery.resolve_assign(assign) else {
            tracing::warn!(
                device = %device.id,
                assign = ?assign,
                "cast device assignment does not resolve to a served HLS rendition (a wall \
                 head is not a rendition; an output must be a configured HLS/LL-HLS output \
                 and control.cast_media_base must be set) — no session spawned"
            );
            return None;
        };
        Some(target.clone())
    }
}

/// The shared fallback runtime for [`CastSessionFactory::spawn`] calls issued
/// **outside** any ambient Tokio runtime: one lazily-built single-worker
/// runtime per process whose worker thread drives the session actors spawned
/// through it (a [`tokio::runtime::Runtime`] runs its spawned tasks on its
/// worker threads without needing a `block_on`). The running control plane
/// never builds this — every spawn there happens inside its own runtime.
/// Returns [`None`] (with one warning) only when the OS refuses the
/// runtime's thread/IO resources; the factory then spawns nothing and the
/// device honestly rides `ADOPTING`.
fn fallback_runtime() -> Option<&'static tokio::runtime::Runtime> {
    static FALLBACK: std::sync::OnceLock<Option<tokio::runtime::Runtime>> =
        std::sync::OnceLock::new();
    FALLBACK
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("cast-session-fallback")
                .enable_all()
                .build()
                .map_err(|e| {
                    tracing::warn!(
                        error = %e,
                        "the cast fallback runtime did not build; no session actor can be \
                         spawned outside a Tokio runtime"
                    );
                })
                .ok()
        })
        .as_ref()
}

/// Keeps the session listed with its reason after the engine gave it up.
fn ended_hook(wiring: &PollerWiring, device: &Device) -> super::session::EndedHook {
    let store = Arc::clone(&wiring.cast_sessions);
    let id = device.id.clone();
    Arc::new(move || store.mark_ended(&id))
}

/// Keeps the session record on the address its receiver has now.
fn address_hook(wiring: &PollerWiring, device: &Device) -> super::session::AddressHook {
    let store = Arc::clone(&wiring.cast_sessions);
    let id = device.id.clone();
    Arc::new(move |address| store.set_address(&id, address))
}

fn accepted_hook(
    wiring: &PollerWiring,
    device: &Device,
    proof: Option<[u8; 32]>,
) -> super::session::LoadAcceptedHook {
    let stamp_store = Arc::clone(&wiring.cast_sessions);
    let stamp_clock = Arc::clone(&wiring.clock);
    let stamp_id = device.id.clone();

    let remembered = std::sync::atomic::AtomicBool::new(false);
    Arc::new(move || {
        stamp_store.mark_started(&stamp_id, (stamp_clock)().as_nanos());
        if let Some(digest) = proof {
            if !remembered.swap(true, std::sync::atomic::Ordering::Relaxed) {
                let store = Arc::clone(&stamp_store);
                let id = stamp_id.clone();
                tokio::spawn(async move {
                    let _guard = store.transitions.lock().await;
                    if store.launch_of(&id).is_some_and(|launch| {
                        super::session::media_fingerprint(&launch.media.url) == digest
                    }) && store.maintenance.remember(&id, digest).await.is_err()
                    {
                        tracing::warn!(
                            "Cannot save Cast recovery proof; will wait for an idle display"
                        );
                    }
                });
            }
        }
    })
}
