//! Run-scoped source delivery. Keep neither `AppState` nor a session owner in the gate.
use super::{EncodeFactory, OnDemandMedia, SharedStores};
use crate::source_rails::{CatalogEntry, Catalogue};
use multiview_config::{IptvConfig, MultiviewConfig};
use multiview_control::boot_model::{BootModel, DesiredState, IPTV_KEY};
use multiview_control::iptv::IptvService;
use multiview_output::hls::on_demand::{
    router, ManagerOptions, PublicationGate, SessionLimits, SessionManager,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

/// All three inputs must come from the same native run.
pub struct SourceHlsRun {
    /// Live tile and audio handles.
    pub media: OnDemandMedia,
    /// Running (not requested) definitions.
    pub catalogue: Catalogue,
    /// Owns the session's ingest lease.
    pub demand: multiview_control::SharedSourceDemand,
}

struct Gate {
    model: Arc<BootModel>,
    initial: Option<IptvConfig>,
    // The hub may intentionally retain A's last picture in B's store. A live
    // edit must therefore retire this binding, not just rotate its segment URLs.
    // Weak identities fence even a same-body re-catalogue, without pinning tiles.
    pinned: HashMap<String, (Weak<CatalogEntry>, u64)>,
    catalogue: Catalogue,
    stores: SharedStores,
    closed: AtomicBool,
}

fn version(record: Option<&DesiredState>, family: &str, id: &str) -> u64 {
    record
        .and_then(|r| r.resource_versions.get(family)?.get(id))
        .copied()
        .unwrap_or(1)
}

impl PublicationGate for Gate {
    fn check(&self, id: &str) -> Option<SessionLimits> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        let (binding, source_version) = self.pinned.get(id)?;
        let entry = binding.upgrade()?;
        let active = self.catalogue.load();
        if !Arc::ptr_eq(active.get(id)?, &entry)
            || !Arc::ptr_eq(self.stores.load().get(id)?, entry.store())
        {
            return None;
        }
        // install() primed the cache before serving. Never combine permissions
        // from one accepted envelope with versions from another, or treat a
        // removed section as permission to consult the boot document again.
        let snapshot = self.model.accepted().ok()?;
        let desired = snapshot.as_deref();
        let iptv = match desired {
            None => self.initial.as_ref()?,
            Some(record) => {
                let source = record.config.sources.iter().find(|s| s.id == id)?;
                if !entry.source().same_media(source) {
                    return None;
                }
                record.config.iptv.as_ref()?
            }
        };
        if !iptv.publishes_on_demand(id) || *source_version != version(desired, "sources", id) {
            return None;
        }
        Some(SessionLimits {
            publication: version(desired, IPTV_KEY, "singleton"),
            ..SessionLimits::default()
        })
    }
}

pub(crate) struct Delivery {
    gate: Arc<Gate>,
    service: Arc<IptvService>,
    manager: SessionManager,
}

impl SourceHlsRun {
    pub(crate) fn install(
        self,
        state: &multiview_control::AppState,
        config: &MultiviewConfig,
    ) -> Option<Delivery> {
        let model = state.boot_model.clone()?;
        let accepted = model.accepted().ok()?;
        let parent = model.state_dir();
        std::fs::create_dir_all(&parent).ok()?;
        let parent = parent.canonicalize().ok()?;
        for mount in crate::control::hls_mounts(config) {
            if mount.route.trim_end_matches('/') == "/hls/source"
                || mount.dir.canonicalize().map_or(true, |dir| {
                    parent.starts_with(&dir) || dir.starts_with(&parent)
                })
            {
                tracing::warn!("source HLS unavailable: conflicting or unverifiable output mount");
                return None;
            }
        }
        let active = self.catalogue.load();
        let pinned = config
            .sources
            .iter()
            .filter_map(|source| {
                let entry = active.get(&source.id)?;
                if entry.is_alias()
                    || entry.unavailable().is_some()
                    || !entry.source().same_media(source)
                {
                    return None;
                }
                Some((
                    source.id.clone(),
                    (
                        Arc::downgrade(entry),
                        version(accepted.as_deref(), "sources", &source.id),
                    ),
                ))
            })
            .collect();
        let gate = Arc::new(Gate {
            model,
            initial: config.iptv.clone(),
            pinned,
            catalogue: self.catalogue,
            stores: self.media.stores.clone(),
            closed: AtomicBool::new(false),
        });
        let factory = EncodeFactory::from(self.media).with_demand(self.demand);
        let manager = SessionManager::new(
            &parent,
            Arc::new(factory),
            gate.clone(),
            Box::new(|_| {}),
            ManagerOptions::default(),
        )
        .ok()?;
        let service = state.iptv.clone();
        let weak = Arc::downgrade(&gate);
        service.set_source_hls_available(Some(Arc::new(move |id| {
            weak.upgrade().is_some_and(|g| g.check(id).is_some())
        })));
        Some(Delivery {
            gate,
            service,
            manager,
        })
    }
}

impl Delivery {
    pub(crate) fn routes(&self) -> multiview_control::ControlRouter {
        router(self.manager.clone())
    }
    fn close(&self) {
        if !self.gate.closed.swap(true, Ordering::AcqRel) {
            self.service.set_source_hls_available(None);
        }
    }
    pub(crate) async fn shutdown(self) {
        self.close();
        let manager = self.manager.clone();
        let _ = tokio::task::spawn_blocking(move || manager.shutdown(Duration::from_secs(3))).await;
    }
}
impl Drop for Delivery {
    fn drop(&mut self) {
        self.close();
    }
}
