//! Web capture on platforms without the browser host (Windows). The capture
//! runtime (`multiview-webengine`) needs unix process groups and private
//! `openat`-pinned files, so it is not built here. The HTTP surface stays the
//! same and reports capture as unavailable: capabilities say so, and every job
//! operation answers as an unconfigured provider does on unix.
use super::{
    Admission, CancelResult, CaptureBody, JobView, WindyAccountView, WindyVerifyResult,
    ARTIFACT_STREAMS, WINDY_TERMS_VERSION,
};
use crate::{
    auth::{authorize_object, Action, Principal},
    error::{ControlError, ControlResult},
};
use multiview_webengine::capture::{Background, Capture, WindyView};
use tokio::sync::OwnedSemaphorePermit;

/// The capture provider: never configured on this platform.
#[derive(Clone, Default)]
pub struct Provider;

/// Stand-in for the artifact lease type; no value is ever constructed.
pub enum ArtifactLease {}

/// Artifact metadata the route reads from a lease.
pub struct ArtifactInfo {
    /// Artifact size in bytes.
    pub bytes: u64,
}

impl ArtifactLease {
    /// Artifact metadata (unreachable: no lease exists on this platform).
    #[must_use]
    pub fn artifact(&self) -> &ArtifactInfo {
        match *self {}
    }
}

impl std::io::Read for ArtifactLease {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        match *self {}
    }
}

impl Provider {
    /// Accepted for API parity with the unix provider; nothing is captured here.
    #[must_use]
    pub const fn with_canvas_cadence(self, _num: i64, _den: i64) -> Self {
        self
    }
    /// Honest runtime capabilities: no capture on this platform.
    #[must_use]
    pub fn capabilities(&self) -> serde_json::Value {
        let _ = ARTIFACT_STREAMS;
        serde_json::json!({"capture_available":false,"capture_unavailable_reason":"browser capture is not supported on this platform","premium_available":false,"url_fetch_available":false,"url_fetch_reason":"enforced download boundary not provisioned","accounting":"unavailable","kernel_limits":false})
    }

    fn windy_unavailable(p: &Principal) -> ControlResult<()> {
        p.role.require(Action::Administer)?;
        crate::routes::require_unscoped_for_whole_system(p)?;
        Err(ControlError::Conflict(
            "the Windy account store is not configured on this server".into(),
        ))
    }
    /// Admin only; no account store on this platform.
    /// # Errors
    /// Always.
    pub fn windy_account(&self, p: &Principal) -> ControlResult<WindyAccountView> {
        Self::windy_unavailable(p).map(|()| unreachable_view())
    }
    /// Admin only; no account store on this platform.
    /// # Errors
    /// Always.
    pub fn set_windy_account(
        &self,
        p: &Principal,
        _email: &str,
        _password: &str,
    ) -> ControlResult<WindyAccountView> {
        Self::windy_unavailable(p).map(|()| unreachable_view())
    }
    /// Admin only; no account store on this platform.
    /// # Errors
    /// Always.
    pub fn clear_windy_account(&self, p: &Principal) -> ControlResult<WindyAccountView> {
        Self::windy_unavailable(p).map(|()| unreachable_view())
    }
    /// Admin only; no account store on this platform.
    /// # Errors
    /// Always.
    pub fn verify_windy_account(&self, p: &Principal) -> ControlResult<WindyVerifyResult> {
        Self::windy_unavailable(p).map(|()| WindyVerifyResult {
            result: super::WindyVerdict::Unavailable,
            account: unreachable_view(),
        })
    }

    /// Authorize, then refuse: no capture service on this platform.
    /// # Errors
    /// Unauthorized objects, or [`ControlError::EngineBusy`].
    pub fn submit(
        &self,
        p: &Principal,
        _key: &str,
        body: &CaptureBody,
    ) -> ControlResult<Admission> {
        p.role.require(Action::Write)?;
        authorize_object(p, &body.fill_id)?;
        if let Some(player) = &body.target_player {
            authorize_object(p, player)?;
        }
        // Same validation, in the same order, as the unix provider, so a bad
        // request gets the same answer on every platform.
        if !body.terms.accepted || body.terms.version != WINDY_TERMS_VERSION {
            return Err(ControlError::Validation(
                "current Windy terms acceptance required".into(),
            ));
        }
        if !body.view.public {
            return Err(ControlError::Conflict("Windy Premium is not available: set and verify the Windy account (Settings → Integrations → Windy)".into()));
        }
        self.validate_body(body)?;
        Err(ControlError::EngineBusy)
    }

    /// Validate a capture body exactly as [`submit`](Self::submit) does (terms,
    /// geometry, Windy view, step timeline), without authorization or the
    /// Premium check. Parity with the unix provider.
    /// # Errors
    /// The same validation errors a submit returns for this body.
    pub fn validate_body(&self, body: &CaptureBody) -> ControlResult<()> {
        if !body.terms.accepted || body.terms.version != WINDY_TERMS_VERSION {
            return Err(ControlError::Validation(
                "current Windy terms acceptance required".into(),
            ));
        }
        let capture = Capture {
            width: body.view.width,
            height: body.view.height,
            fps: body.view.fps,
            frames: body.view.frames,
            document: String::new(),
            background: Background::Opaque,
            windy: Some(WindyView {
                lat: body.view.lat,
                lon: body.view.lon,
                zoom: body.view.zoom,
                overlay: body.view.overlay.clone(),
                model: body.view.model.clone(),
                history_minutes: body.view.history_minutes,
                forecast_minutes: body.view.forecast_minutes,
                terms_accepted: true,
                require_premium: false,
                credentials: None,
            }),
            capture: body.view.capture_options(),
            output_cadence: None,
        };
        capture
            .validate()
            .map_err(|_| ControlError::Validation("invalid capture view".into()))
    }

    pub(crate) fn submit_scheduled(
        &self,
        p: &Principal,
        key: &str,
        body: &CaptureBody,
    ) -> ControlResult<Admission> {
        self.submit(p, key, body)
    }

    /// Preserve the Unix provider's access checks even without artifact storage.
    /// # Errors
    /// Denies unauthorized or invalid requests, otherwise reports no service.
    pub fn cleanup_disposable(
        &self,
        p: &Principal,
        fill: &str,
        limit: usize,
        dry_run: bool,
    ) -> ControlResult<super::CleanupView> {
        p.role
            .require(if dry_run { Action::Read } else { Action::Write })?;
        authorize_object(p, fill)?;
        if !(1..=32).contains(&limit) {
            return Err(ControlError::Validation(
                "cleanup limit must be from 1 through 32".into(),
            ));
        }
        Err(ControlError::EngineBusy)
    }

    pub(crate) fn preview(&self, p: &Principal, _id: u64) -> ControlResult<super::CapturePreview> {
        p.role.require(Action::Read)?;
        Err(ControlError::EngineBusy)
    }

    /// No jobs exist.
    /// # Errors
    /// Missing role, or [`ControlError::EngineBusy`] (no service).
    pub fn status(&self, p: &Principal, _id: u64) -> ControlResult<JobView> {
        p.role.require(Action::Read)?;
        Err(ControlError::EngineBusy)
    }

    /// No artifacts exist.
    /// # Errors
    /// Always: as [`status`](Self::status).
    pub fn pin(
        &self,
        p: &Principal,
        id: u64,
    ) -> ControlResult<(ArtifactLease, OwnedSemaphorePermit)> {
        let _ = self.status(p, id)?;
        Err(ControlError::EngineBusy)
    }

    /// No artifacts exist, so nothing can be adopted by a native player.
    /// # Errors
    /// Missing role, or [`ControlError::EngineBusy`].
    pub fn pin_for_player(
        &self,
        p: &Principal,
        job_id: u64,
        _artifact_id: &str,
    ) -> ControlResult<ArtifactLease> {
        p.role.require(Action::Write)?;
        let _ = self.status(p, job_id)?;
        Err(ControlError::EngineBusy)
    }

    /// No jobs exist.
    /// # Errors
    /// Always: as [`status`](Self::status).
    pub fn cancel(&self, p: &Principal, _key: &str, id: u64) -> ControlResult<CancelResult> {
        p.role.require(Action::Write)?;
        let _ = self.status(p, id)?;
        Err(ControlError::EngineBusy)
    }
}

fn unreachable_view() -> WindyAccountView {
    WindyAccountView {
        set: false,
        last_verified_at: None,
        result: None,
        premium_available: false,
        verifying: false,
    }
}
