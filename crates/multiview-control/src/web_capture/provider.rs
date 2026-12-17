//! The real capture provider (unix: the browser host needs process groups and
//! private `openat`-pinned files).
use super::{
    windy_account::{AccountError, WindyAccount},
    Admission, CancelResult, CaptureBody, JobView, WindyAccountView, WindyVerifyResult,
    ARTIFACT_STREAMS, WINDY_TERMS_VERSION,
};
use crate::web_capture_store::{
    correlation_token, digest_hex, ExistingReceipt, Ledger, Reserve, TermsAcceptance,
    TermsRepository,
};
use crate::{
    auth::{authorize_object, Action, Principal},
    error::{ControlError, ControlResult},
};
use multiview_webengine::{
    capture::{Background, Capture, OutputCadence, WindyCredentials, WindyView},
    service::{CancelOutcome, JobId, Request, Service, State, SubmitError, Submitted},
};
use std::{sync::Arc, time::Duration};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Shared provider; its service worker has no reference to the output clock.
#[derive(Clone)]
pub struct Provider {
    service: Option<Arc<Service>>,
    terms: Option<Arc<dyn TermsRepository>>,
    ledger: Arc<Ledger>,
    streams: Arc<Semaphore>,
    pin_requests: Arc<Semaphore>,
    windy: Option<Arc<WindyAccount>>,
    /// The running canvas cadence every artifact is conformed to, so a media
    /// player (which accepts only the exact canvas rate) can load it.
    output_cadence: Option<OutputCadence>,
}
impl Default for Provider {
    fn default() -> Self {
        Self {
            service: None,
            terms: None,
            ledger: Arc::new(Ledger::memory()),
            streams: Arc::new(Semaphore::new(ARTIFACT_STREAMS)),
            pin_requests: Arc::new(Semaphore::new(ARTIFACT_STREAMS)),
            windy: None,
            output_cadence: None,
        }
    }
}

fn map_cleanup_error(error: std::io::Error) -> ControlError {
    if error.to_string().starts_with("disposable cleanup outcome uncertain:") {
        return ControlError::CaptureOutcomeUncertain;
    }
    match error.kind() {
        std::io::ErrorKind::InvalidInput => ControlError::Validation("invalid cleanup limit".into()),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::Other => ControlError::CaptureOutcomeUncertain,
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::StorageFull => ControlError::EngineBusy,
        _ => ControlError::EngineBusy,
    }
}
impl Provider {
    /// Inject a configured real service plus its private terms and idempotency stores.
    #[must_use]
    pub fn configured(
        service: Arc<Service>,
        terms: Arc<dyn TermsRepository>,
        ledger: Arc<Ledger>,
    ) -> Self {
        Self {
            service: Some(service),
            terms: Some(terms),
            ledger,
            streams: Arc::new(Semaphore::new(ARTIFACT_STREAMS)),
            pin_requests: Arc::new(Semaphore::new(ARTIFACT_STREAMS)),
            windy: None,
            output_cadence: None,
        }
    }
    /// Attach the encrypted Windy account store (Premium capture).
    #[must_use]
    pub fn with_windy_account(mut self, account: Arc<WindyAccount>) -> Self {
        self.windy = Some(account);
        self
    }
    fn windy(&self) -> ControlResult<&WindyAccount> {
        self.windy.as_deref().ok_or_else(|| {
            ControlError::Conflict(
                "the Windy account store is not configured on this server".into(),
            )
        })
    }
    /// Admin-only, whole-system: the Windy account is a deployment integration.
    fn require_admin(p: &Principal) -> ControlResult<()> {
        p.role.require(Action::Administer)?;
        crate::routes::require_unscoped_for_whole_system(p)
    }
    /// Secret-free Windy account status (admin only).
    /// # Errors
    /// Non-admin or scoped principal; store not configured.
    pub fn windy_account(&self, p: &Principal) -> ControlResult<WindyAccountView> {
        Self::require_admin(p)?;
        Ok(self.windy()?.view())
    }
    /// Store (replace) the Windy credential; resets Premium. Blocking.
    /// # Errors
    /// Non-admin/scoped, invalid input, store not configured or storage failure.
    pub fn set_windy_account(
        &self,
        p: &Principal,
        email: &str,
        password: &str,
    ) -> ControlResult<WindyAccountView> {
        Self::require_admin(p)?;
        self.windy()?.set(email, password).map_err(account_error)
    }
    /// Remove the Windy credential. Blocking.
    /// # Errors
    /// Non-admin/scoped, store not configured or storage failure.
    pub fn clear_windy_account(&self, p: &Principal) -> ControlResult<WindyAccountView> {
        Self::require_admin(p)?;
        self.windy()?.clear().map_err(account_error)
    }
    /// Bounded login check of the stored credential. Blocking (up to ~90 s).
    /// # Errors
    /// Non-admin/scoped, nothing stored, a check already running, storage.
    pub fn verify_windy_account(&self, p: &Principal) -> ControlResult<WindyVerifyResult> {
        Self::require_admin(p)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
        let (result, account) = self.windy()?.verify(now).map_err(account_error)?;
        Ok(WindyVerifyResult { result, account })
    }
    fn premium_available(&self) -> bool {
        self.service.is_some() && self.windy.as_ref().is_some_and(|w| w.premium_available())
    }
    /// Conform every capture to the engine's canvas cadence `num/den` (exact
    /// rational). An out-of-range rate leaves captures unconformed, which a
    /// `target_player` submit then refuses rather than producing an artifact
    /// the player cannot load.
    #[must_use]
    pub fn with_canvas_cadence(mut self, num: i64, den: i64) -> Self {
        self.output_cadence = canvas_output_cadence(num, den);
        self
    }
    /// The conform cadence captures are encoded at, if known.
    #[must_use]
    pub const fn output_cadence(&self) -> Option<OutputCadence> {
        self.output_cadence
    }
    /// Honest runtime capabilities, including the disabled URL download boundary.
    #[must_use]
    pub fn capabilities(&self) -> serde_json::Value {
        let accounting = match multiview_webengine::service::Accounting::current() {
            multiview_webengine::service::Accounting::Unavailable => "unavailable",
            multiview_webengine::service::Accounting::ProcessTreeEstimated => {
                "process_tree_estimated"
            }
        };
        serde_json::json!({"capture_available":self.service.is_some(),"premium_available":self.premium_available(),"url_fetch_available":false,"url_fetch_reason":"enforced download boundary not provisioned","accounting":accounting,"kernel_limits":false})
    }
    /// Premium fails closed: only a credential that passed its latest verify
    /// is resolved, and it travels only inside the job request (host stdin).
    fn capture_credentials(&self, public: bool) -> ControlResult<Option<WindyCredentials>> {
        if public {
            return Ok(None);
        }
        self.windy
            .as_ref()
            .and_then(|w| w.resolve_for_capture())
            .map(Some)
            .ok_or_else(|| {
                ControlError::Conflict(
                    "Windy Premium is not available: set and verify the Windy account \
                     (Settings → Integrations → Windy)"
                        .into(),
                )
            })
    }
    /// Authorize all named objects before allocating a background job. Blocking.
    /// # Errors
    /// Rejects unauthorized objects, stale terms, unsupported Premium, divergent
    /// idempotent replays, or full service.
    pub fn submit(&self, p: &Principal, key: &str, body: &CaptureBody) -> ControlResult<Admission> {
        self.submit_with_origin(p, key, body, "submit")
    }

    /// Internal scheduler admission with an independent idempotency namespace.
    pub(crate) fn submit_scheduled(
        &self,
        p: &Principal,
        key: &str,
        body: &CaptureBody,
    ) -> ControlResult<Admission> {
        self.submit_with_origin(p, key, body, "scheduled-submit")
    }

    fn authorized_capture(&self, p: &Principal, body: &CaptureBody) -> ControlResult<Capture> {
        p.role.require(Action::Write)?;
        authorize_object(p, &body.fill_id)?;
        if let Some(player) = &body.target_player {
            authorize_object(p, player)?;
        }
        if !body.terms.accepted || body.terms.version != WINDY_TERMS_VERSION {
            return Err(ControlError::Validation(
                "current Windy terms acceptance required".into(),
            ));
        }
        let credentials = self.capture_credentials(body.view.public)?;
        if body.target_player.is_some() && self.output_cadence.is_none() {
            // A player accepts only the exact canvas rate: an unconformed
            // artifact would be admitted, captured and then refused at load.
            return Err(ControlError::Conflict(
                "player-targeted capture needs the canvas cadence, which this run does not know"
                    .into(),
            ));
        }
        self.build_capture(body, credentials)
    }

    fn build_capture(
        &self,
        body: &CaptureBody,
        credentials: Option<WindyCredentials>,
    ) -> ControlResult<Capture> {
        if body.view.public
            && body.view.history_minutes.is_some_and(|m| {
                m > if body.view.overlay == "satellite" {
                    0
                } else {
                    60
                }
            })
        {
            return Err(ControlError::Validation(
                "Requested history needs Windy Premium".into(),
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
                require_premium: credentials.is_some(),
                credentials,
            }),
            capture: body.view.capture_options(),
            output_cadence: self.output_cadence,
        };
        capture
            .validate()
            .map_err(|_| ControlError::Validation("invalid capture view".into()))?;
        Ok(capture)
    }

    /// Validate a capture body exactly as a submit would (terms, geometry,
    /// cadence, Windy view, step timeline), without authorization or the
    /// runtime conditions (Premium credentials, a known canvas cadence,
    /// admission) a submit also needs. Used to vet a schedule before it is stored or
    /// restored, so an invalid body never reaches the scheduler.
    /// # Errors
    /// The same validation errors a submit returns for this body.
    pub fn validate_body(&self, body: &CaptureBody) -> ControlResult<()> {
        if !body.terms.accepted || body.terms.version != WINDY_TERMS_VERSION {
            return Err(ControlError::Validation(
                "current Windy terms acceptance required".into(),
            ));
        }
        self.build_capture(body, None).map(drop)
    }

    fn submit_with_origin(
        &self,
        p: &Principal,
        key: &str,
        body: &CaptureBody,
        op: &str,
    ) -> ControlResult<Admission> {
        let capture = self.authorized_capture(p, body)?;
        let service = self.service.as_ref().ok_or(ControlError::EngineBusy)?;
        let terms = self.terms.as_ref().ok_or(ControlError::EngineBusy)?;
        let digest = digest_hex(
            &serde_json::to_vec(&body)
                .map_err(|_| ControlError::Validation("capture body not serializable".into()))?,
        );
        if op == "scheduled-submit"
            && self
                .ledger
                .existing(&p.key_id, op, key, &digest)
                .map_err(|_| ControlError::CaptureOutcomeUncertain)?
                .is_none()
        {
            if let Some(admission) =
                self.legacy_scheduled_receipt(service, p, key, &body.fill_id, &digest)?
            {
                return Ok(admission);
            }
        }
        let token = correlation_token(&p.key_id, op, key, &digest);
        match self.ledger.reserve(&p.key_id, op, key, &digest) {
            Ok(Reserve::Replay(id)) => {
                return Ok(Admission {
                    job_id: id,
                    fresh: false,
                })
            }
            Ok(Reserve::Fresh) => {}
            Err(true) => {
                return Err(ControlError::Conflict(
                    "Idempotency-Key reused with a different request".into(),
                ))
            }
            Err(false) => {
                // A pending receipt may hide an exact job: the journaled
                // correlation (token hash only) binds it. Completion records
                // the id; the capture is never re-run. Unknown is NOT proof
                // that nothing started, so it stays pending (fail closed).
                if let Some(id) = correlated_job(service, &p.key_id, &body.fill_id, &token) {
                    self.ledger.complete(&p.key_id, op, key, id).map_err(|_| {
                        ControlError::Repository("idempotency record could not be persisted".into())
                    })?;
                    return Ok(Admission {
                        job_id: id,
                        fresh: false,
                    });
                }
                if self.ledger.outcome_uncertain(&p.key_id, op, key) {
                    return Err(ControlError::CaptureOutcomeUncertain);
                }
                return Err(ControlError::Conflict(
                    "Idempotency-Key request already in progress".into(),
                ));
            }
        }
        // Keep the durable pending receipt on any indeterminate outcome. The
        // service may already have accepted a job even if the final receipt
        // fsync failed. A retry must not allocate a second browser job. Only a
        // definite pre-acceptance failure durably abandons the reservation.
        match self.admit(
            p,
            (op, key),
            service,
            terms.as_ref(),
            (body, &token),
            capture,
        ) {
            Ok(admission) => Ok(admission),
            Err(AdmitError::Uncertain(e)) => Err(e),
            Err(AdmitError::Definite(e)) => {
                self.ledger.abandon(&p.key_id, op, key).map_err(|_| {
                    ControlError::Repository("idempotency reservation could not be released".into())
                })?;
                Err(e)
            }
        }
    }
    fn legacy_scheduled_receipt(
        &self,
        service: &Service,
        p: &Principal,
        key: &str,
        fill: &str,
        digest: &str,
    ) -> ControlResult<Option<Admission>> {
        let prior = self
            .ledger
            .existing(&p.key_id, "submit", key, digest)
            .map_err(|_| ControlError::CaptureOutcomeUncertain)?;
        let id = match prior {
            None => return Ok(None),
            Some(ExistingReceipt::Accepted(id)) => id,
            Some(ExistingReceipt::Pending) => {
                let legacy_token = correlation_token(&p.key_id, "submit", key, digest);
                correlated_job(service, &p.key_id, fill, &legacy_token)
                    .ok_or(ControlError::CaptureOutcomeUncertain)?
            }
            Some(ExistingReceipt::Divergent) => return Err(ControlError::CaptureOutcomeUncertain),
        };
        Ok(Some(Admission {
            job_id: id,
            fresh: false,
        }))
    }

    fn admit(
        &self,
        p: &Principal,
        (op, key): (&str, &str),
        service: &Service,
        terms: &dyn TermsRepository,
        (body, token): (&CaptureBody, &str),
        capture: Capture,
    ) -> Result<Admission, AdmitError> {
        let accepted_at_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        terms
            .record(&TermsAcceptance {
                key_id: p.key_id.clone(),
                fill: body.fill_id.clone(),
                version: body.terms.version.clone(),
                accepted_at_unix,
            })
            .map_err(|_| {
                AdmitError::Definite(ControlError::Repository(
                    "terms acceptance could not be persisted".into(),
                ))
            })?;
        let request = Request {
            owner: p.key_id.clone(),
            fill: body.fill_id.clone(),
            capture,
            maximum_bytes: 64 * 1024 * 1024,
            timeout: Duration::from_secs(120),
            disposable_preview: body.disposable_preview && op == "submit",
        };
        let submitted = if op == "scheduled-submit" {
            service.submit_scheduled_correlated(request, token)
        } else {
            service.submit_correlated(request, token)
        };
        let id = match submitted {
            Ok(Submitted::Accepted(id) | Submitted::Coalesced(id)) => id.raw(),
            Err(e @ SubmitError::Persistence) => {
                // The journal may already hold the correlated intent: bind it.
                match correlated_job(service, &p.key_id, &body.fill_id, token) {
                    Some(id) => id,
                    None => return Err(AdmitError::Uncertain(submit_error(e))),
                }
            }
            Err(e) => return Err(AdmitError::Definite(submit_error(e))),
        };
        self.ledger.complete(&p.key_id, op, key, id).map_err(|_| {
            AdmitError::Uncertain(ControlError::Repository(
                "idempotency record could not be persisted".into(),
            ))
        })?;
        Ok(Admission {
            job_id: id,
            fresh: true,
        })
    }
    fn release(&self, actor: &str, op: &str, key: &str) -> ControlResult<()> {
        self.ledger.abandon(actor, op, key).map_err(|_| {
            ControlError::Repository("idempotency reservation could not be released".into())
        })
    }
    /// Authorization of the fill precedes this read. The service also checks ownership.
    pub(crate) fn recording(&self, owner: &str, fill: &str) -> Option<super::RecordingView> {
        use multiview_webengine::capture::{CaptureMode, StepTiming};
        let artifact = self.service.as_ref()?.windy_recording(owner, fill)?;
        let f = artifact.windy?;
        Some(super::RecordingView {
            artifact_id: artifact.id.as_str().to_owned(),
            bytes: artifact.bytes,
            mode: match f.mode {
                CaptureMode::Steps => "steps",
                CaptureMode::Realtime => "realtime",
            }
            .to_owned(),
            timing: match f.timing {
                StepTiming::Equal => "equal",
                StepTiming::Proportional => "proportional",
            }
            .to_owned(),
            started_at_ms: f.started_at_ms,
            finished_at_ms: f.finished_at_ms,
            overlay: f.overlay,
            model: f.model,
            history_minutes: f.history_minutes,
            forecast_minutes: f.forecast_minutes,
            weather_start_ms: f.weather_start_ms,
            weather_end_ms: f.weather_end_ms,
            forecast_steps: f.forecast_steps,
            lat: f.lat,
            lon: f.lon,
            zoom: f.zoom,
            width: f.width,
            height: f.height,
            premium_requested: f.premium_requested,
            input_frames: f.input_frames,
            encoded_frames: f.encoded_frames,
            output_fps_num: f.output_fps_num,
            output_fps_den: f.output_fps_den,
            steps_kept: f.steps_kept,
            radar_start_ms: f.radar_start_ms,
            radar_end_ms: f.radar_end_ms,
            frame_ms: f.frame_ms,
            end_hold_ms: f.end_hold_ms,
            hold_frames: f.hold_frames,
        })
    }
    /// Fetch an actor-owned job after object authorization.
    /// # Errors
    /// Another actor's job is indistinguishable from an unknown job.
    pub fn status(&self, p: &Principal, id: u64) -> ControlResult<JobView> {
        p.role.require(Action::Read)?;
        let service = self.service.as_ref().ok_or(ControlError::EngineBusy)?;
        let s = service
            .status(&p.key_id, JobId::from_raw(id))
            .ok_or_else(|| missing(id))?;
        authorize_object(p, &s.fill)?;
        let failure = match &s.state {
            State::Failed {
                kind: std::io::ErrorKind::StorageFull,
            } => Some("storage_full"),
            State::Failed {
                kind: std::io::ErrorKind::TimedOut,
            } => Some("timeout"),
            State::Failed { .. } => Some(s.failure_code.unwrap_or("capture_failed")),
            _ => None,
        };
        let (state, artifact) = match s.state {
            State::Queued => ("queued", None),
            State::Running => ("running", None),
            State::Succeeded { artifact } => ("succeeded", Some(artifact.as_str().to_owned())),
            State::Failed { .. } => ("failed", None),
            State::Cancelled => ("cancelled", None),
            State::Uncertain => ("uncertain", None),
        };
        Ok(JobView {
            job_id: id,
            fill_id: s.fill,
            state,
            artifact_id: artifact,
            failure,
            resources: s.resource.and_then(|r| serde_json::to_value(r).ok()),
        })
    }
    /// Get an exact job's transient preview after owner and fill authorization.
    pub(crate) fn preview(
        &self,
        p: &Principal,
        id: u64,
    ) -> ControlResult<crate::web_capture::CapturePreview> {
        let job = self.status(p, id)?;
        if job.state != "succeeded" {
            return Err(missing(id));
        }
        let frames = self
            .service
            .as_ref()
            .and_then(|s| s.preview(&p.key_id, JobId::from_raw(id)))
            .ok_or_else(|| missing(id))?;
        Ok(crate::web_capture::CapturePreview {
            job_id: id,
            model: frames.windy.as_ref().and_then(|f| f.model.clone()),
            history_minutes: frames.windy.as_ref().and_then(|f| f.history_minutes),
            forecast_minutes: frames.windy.as_ref().and_then(|f| f.forecast_minutes),
            weather_start_ms: frames.windy.as_ref().and_then(|f| f.weather_start_ms),
            weather_end_ms: frames.windy.as_ref().and_then(|f| f.weather_end_ms),
            forecast_steps: frames.windy.as_ref().and_then(|f| f.forecast_steps),
            fill_id: job.fill_id,
            frames: frames
                .frames
                .iter()
                .map(|f| crate::web_capture::PreviewFrame {
                    image_base64: f.image_base64.clone(),
                    duration_ms: f.duration_ms,
                    radar_timestamp_ms: f.radar_timestamp_ms,
                    weather_timestamp_ms: f.weather_timestamp_ms,
                })
                .collect(),
        })
    }

    /// Obtain an immutable artifact lease after authenticating the owning job.
    /// The returned permit bounds concurrent streams and must live as long as the reader.
    /// Blocking hash verification belongs on a management blocking worker.
    /// # Errors
    /// Rejects unknown, cross-owner, unready or unavailable artifacts, or no stream capacity.
    pub fn pin(
        &self,
        p: &Principal,
        id: u64,
    ) -> ControlResult<(multiview_webengine::artifact::Lease, OwnedSemaphorePermit)> {
        let job = self.status(p, id)?;
        let artifact = job
            .artifact_id
            .ok_or_else(|| ControlError::Conflict("capture has no completed artifact".into()))?;
        let artifact = multiview_webengine::artifact::ArtifactId::parse(&artifact)
            .map_err(|_| ControlError::Repository("invalid capture artifact identity".into()))?;
        let lease = self.with_pin_request(|| {
            self.service
                .as_ref()
                .ok_or(ControlError::EngineBusy)?
                .pin(&artifact, &p.key_id)
                .map_err(|_| ControlError::EngineBusy)
        })?;
        let permit = self
            .streams
            .clone()
            .try_acquire_owned()
            .map_err(|_| ControlError::EngineBusy)?;
        Ok((lease, permit))
    }

    /// Resolve an exact completed capture for native playback through this service.
    /// No download-stream permit survives this call. Call off the output clock.
    /// # Errors
    /// Rejects foreign jobs/fills, mismatched identity and unavailable pin capacity.
    pub fn pin_for_player(
        &self,
        p: &Principal,
        job_id: u64,
        artifact_id: &str,
    ) -> ControlResult<multiview_webengine::artifact::Lease> {
        p.role.require(Action::Write)?;
        let job = self.status(p, job_id)?;
        if job.state != "succeeded" || job.artifact_id.as_deref() != Some(artifact_id) {
            return Err(ControlError::Conflict(
                "capture artifact does not match completed job".into(),
            ));
        }
        let artifact = multiview_webengine::artifact::ArtifactId::parse(artifact_id)
            .map_err(|_| ControlError::Conflict("invalid capture artifact identity".into()))?;
        self.with_pin_request(|| {
            self.service
                .as_ref()
                .ok_or(ControlError::EngineBusy)?
                .pin(&artifact, &p.key_id)
                .map_err(|_| ControlError::EngineBusy)
        })
    }

    fn with_pin_request<T>(&self, pin: impl FnOnce() -> ControlResult<T>) -> ControlResult<T> {
        let _request = self
            .pin_requests
            .clone()
            .try_acquire_owned()
            .map_err(|_| ControlError::EngineBusy)?;
        pin()
    }

    /// Report or explicitly clean disposable preview artifacts for an authorized fill.
    pub fn cleanup_disposable(
        &self,
        p: &Principal,
        fill: &str,
        limit: usize,
        dry_run: bool,
    ) -> ControlResult<crate::web_capture::CleanupView> {
        p.role
            .require(if dry_run { Action::Read } else { Action::Write })?;
        authorize_object(p, fill)?;
        if limit == 0 || limit > 32 {
            return Err(ControlError::Validation(
                "cleanup limit must be from 1 through 32".into(),
            ));
        }
        self.service
            .as_ref()
            .ok_or(ControlError::EngineBusy)?
            .cleanup_disposable(&p.key_id, fill, limit, dry_run)
            .map(|report| crate::web_capture::CleanupView {
                used_bytes: report.used_bytes,
                used_files: report.used_files,
                candidates: report.candidates,
                reclaimable_bytes: report.reclaimable_bytes,
                protected_count: report.protected_count,
                executed: report.executed,
                uncertain: report.uncertain,
            })
            .map_err(map_cleanup_error)
    }

    /// Cancel an actor-owned, authorized job under an idempotency key. Blocking.
    /// # Errors
    /// Unknown 404; finished 409; divergent key reuse 409.
    pub fn cancel(&self, p: &Principal, key: &str, id: u64) -> ControlResult<CancelResult> {
        p.role.require(Action::Write)?;
        let _ = self.status(p, id)?;
        let op = "cancel";
        let digest = digest_hex(id.to_string().as_bytes());
        match self.ledger.reserve(&p.key_id, op, key, &digest) {
            Ok(Reserve::Replay(_)) => return Ok(CancelResult { fresh: false }),
            Ok(Reserve::Fresh) => {}
            Err(_) => {
                return Err(ControlError::Conflict(
                    "Idempotency-Key reused with a different or in-flight request".into(),
                ))
            }
        }
        let outcome = self
            .service
            .as_ref()
            .ok_or(ControlError::EngineBusy)?
            .cancel(&p.key_id, JobId::from_raw(id));
        match outcome {
            CancelOutcome::Cancelled | CancelOutcome::Cancelling => {
                self.ledger.complete(&p.key_id, op, key, id).map_err(|_| {
                    ControlError::Repository("idempotency record could not be persisted".into())
                })?;
                Ok(CancelResult { fresh: true })
            }
            CancelOutcome::Finished => {
                self.release(&p.key_id, op, key)?;
                Err(ControlError::Conflict(
                    "capture job already finished".into(),
                ))
            }
            CancelOutcome::Unknown => {
                self.release(&p.key_id, op, key)?;
                Err(missing(id))
            }
        }
    }
}
/// Stage outcome: `Definite` failed before acceptance (safe to release the
/// reservation); `Uncertain` may have started a capture (keep it pending).
enum AdmitError {
    Definite(ControlError),
    Uncertain(ControlError),
}
/// Existing job for a trusted, already-authorized owner+fill and token.
fn correlated_job(service: &Service, owner: &str, fill: &str, token: &str) -> Option<u64> {
    service
        .lookup_correlated(owner, fill, token)
        .map(|(id, _)| id.raw())
}
fn account_error(e: AccountError) -> ControlError {
    match e {
        AccountError::Invalid => {
            ControlError::Validation("a Windy email and a non-empty password are required".into())
        }
        AccountError::NotConfigured => ControlError::Conflict("no Windy account is set".into()),
        AccountError::Busy => {
            ControlError::Conflict("a Windy login check is already running".into())
        }
        AccountError::Storage => ControlError::Repository("Windy account store unavailable".into()),
    }
}
fn missing(id: u64) -> ControlError {
    ControlError::NotFound {
        kind: "capture-job",
        id: id.to_string(),
    }
}
/// The canvas `num/den` as a capture conform cadence, when representable.
fn canvas_output_cadence(num: i64, den: i64) -> Option<OutputCadence> {
    let cadence = OutputCadence {
        num: u32::try_from(num).ok()?,
        den: u32::try_from(den).ok()?,
    };
    cadence.validate().ok().map(|()| cadence)
}
fn submit_error(error: SubmitError) -> ControlError {
    match error {
        SubmitError::Invalid => ControlError::Validation("invalid capture request".into()),
        SubmitError::Full | SubmitError::ShuttingDown => ControlError::EngineBusy,
        SubmitError::Incompatible => ControlError::Conflict(
            "this fill already has an active capture with different settings (for example public vs Premium); wait for it to finish or cancel it".into(),
        ),
        SubmitError::Persistence => {
            ControlError::Repository("capture intent could not be persisted".into())
        }
    }
}

#[cfg(test)]
mod pin_admission_tests {
    #[test]
    fn two_failed_pin_waits_release_admission_and_do_not_consume_stream_slots() {
        use std::sync::{Arc, Barrier};
        let provider = super::Provider::default();
        let entered = Arc::new(Barrier::new(3));
        let release = Arc::new(Barrier::new(3));
        let mut joins = Vec::new();
        for _ in 0..2 {
            let provider = provider.clone();
            let entered = entered.clone();
            let release = release.clone();
            joins.push(std::thread::spawn(move || {
                provider.with_pin_request::<()>(|| {
                    entered.wait();
                    release.wait();
                    Err(crate::error::ControlError::EngineBusy)
                })
            }));
        }
        entered.wait();
        assert_eq!(provider.pin_requests.available_permits(), 0);
        assert_eq!(provider.streams.available_permits(), 2);
        assert!(provider.with_pin_request(|| Ok(())).is_err());
        release.wait();
        for join in joins {
            assert!(join.join().is_ok_and(|result| result.is_err()));
        }
        assert_eq!(provider.pin_requests.available_permits(), 2);
        assert_eq!(provider.streams.available_permits(), 2);
        assert!(provider.with_pin_request(|| Ok(())).is_ok());
    }
}

#[cfg(test)]
mod cadence_tests {
    use super::{canvas_output_cadence, Provider};
    use crate::auth::{Principal, Role};
    use crate::error::ControlError;
    use multiview_webengine::capture::OutputCadence;

    fn operator() -> Principal {
        Principal {
            key_id: "op".into(),
            role: Role::Operator,
            scoped_object_ids: None,
            scoped_output_ids: None,
            scoped_discovery_domains: None,
        }
    }
    fn body(target: Option<&str>) -> super::CaptureBody {
        serde_json::from_value(serde_json::json!({
            "fill_id": "radar", "target_player": target,
            "view": {"lat": -33.9, "lon": 150.3, "zoom": 10, "overlay": "radar",
                     "width": 1280, "height": 720, "fps": 25, "frames": 25, "public": true,
                     "capture": "realtime"},
            "terms": {"accepted": true, "version": super::WINDY_TERMS_VERSION}
        }))
        .unwrap()
    }

    #[test]
    fn scheduled_admission_reopens_legacy_receipts_without_running_again() {
        use super::{digest_hex, Ledger, Reserve, Service};
        use multiview_webengine::{
            artifact::{ArtifactStore, Limits},
            capture::{BrowserGl, Tools},
            service::Config,
        };
        use std::sync::Arc;

        let d = tempfile::tempdir().unwrap();
        let store = d.path().join("store");
        std::fs::create_dir(&store).unwrap();
        let tool = std::fs::canonicalize("/bin/sh").unwrap();
        let tools = Tools {
            node: tool.clone(),
            browser: tool.clone(),
            ffmpeg: tool,
            gl: BrowserGl::Default,
        };
        let journal = d.path().join("capture.journal");
        let start = || {
            Service::start_durable(
                tools.clone(),
                ArtifactStore::open(
                    &store,
                    Limits {
                        bytes: 100_000,
                        count: 20,
                    },
                )
                .unwrap(),
                Config {
                    queue_capacity: 4,
                    history: 8,
                    max_fills: 8,
                },
                &journal,
            )
            .unwrap()
        };
        let actor = operator();
        let body = body(None);
        let digest = digest_hex(&serde_json::to_vec(&&body).unwrap());
        let receipt = d.path().join("receipts");
        drop(start());
        {
            let ledger = Ledger::durable(&receipt).unwrap();
            let done = "fill-refresh:legacy-slot-complete";
            assert_eq!(
                ledger.reserve(&actor.key_id, "submit", done, &digest),
                Ok(Reserve::Fresh)
            );
            ledger.complete(&actor.key_id, "submit", done, 42).unwrap();
            assert_eq!(
                ledger.reserve(
                    &actor.key_id,
                    "submit",
                    "fill-refresh:legacy-slot-pending",
                    &digest
                ),
                Ok(Reserve::Fresh)
            );
        }
        let service = Arc::new(start());
        let provider = Provider::configured(
            service.clone(),
            Arc::new(
                crate::web_capture_store::DurableTerms::open(&d.path().join("terms")).unwrap(),
            ),
            Arc::new(Ledger::durable(&receipt).unwrap()),
        );
        let replay = provider
            .submit_scheduled(&actor, "fill-refresh:legacy-slot-complete", &body)
            .unwrap();
        assert_eq!(replay.job_id, 42);
        assert!(!replay.fresh);
        assert!(matches!(
            provider.submit_scheduled(&actor, "fill-refresh:legacy-slot-pending", &body),
            Err(ControlError::CaptureOutcomeUncertain)
        ));
        assert_eq!(service.checkpoint().next_job, 1);
    }

    #[test]
    fn cleanup_requires_exact_fill_scope_and_write_for_execution() {
        let mut scoped = operator();
        scoped.scoped_object_ids = Some(vec!["other-fill".into()]);
        let provider = super::Provider::default();
        assert!(matches!(
            provider.cleanup_disposable(&scoped, "radar", 8, true),
            Err(ControlError::Forbidden(_))
        ));
        let viewer = Principal {
            role: Role::Viewer,
            ..operator()
        };
        assert!(matches!(
            provider.cleanup_disposable(&viewer, "radar", 8, false),
            Err(ControlError::Forbidden(_))
        ));
        assert!(matches!(
            provider.cleanup_disposable(&operator(), "radar", 33, true),
            Err(ControlError::Validation(_))
        ));
        assert_eq!(super::map_cleanup_error(std::io::Error::from(std::io::ErrorKind::StorageFull)), ControlError::EngineBusy);
        assert_eq!(super::map_cleanup_error(std::io::Error::other("disposable cleanup outcome uncertain: StorageFull unlink")), ControlError::CaptureOutcomeUncertain);
        assert_eq!(super::map_cleanup_error(std::io::Error::other("cleanup changed state")), ControlError::CaptureOutcomeUncertain);
        assert_eq!(super::map_cleanup_error(std::io::Error::from(std::io::ErrorKind::WouldBlock)), ControlError::EngineBusy);
    }

    #[test]
    #[allow(clippy::too_many_lines)] // One ordered fixture proves reboot and quota pressure.
    fn recovered_pending_receipt_protects_its_succeeded_scheduled_artifact() {
        use super::{correlation_token, digest_hex, Ledger, Reserve, Service};
        use multiview_webengine::{
            artifact::{ArtifactStore, Limits},
            capture::{Background, BrowserGl, Capture, CaptureOptions, Tools},
            service::{Config, JobId, ReclaimProtection, Request, State, Submitted},
        };
        use std::{
            io::ErrorKind,
            os::unix::fs::PermissionsExt,
            sync::Arc,
            time::{Duration, Instant},
        };

        fn wait(service: &Service, owner: &str, id: JobId) -> State {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let status = service.status(owner, id).unwrap();
                if !matches!(status.state, State::Queued | State::Running) {
                    return status.state;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("store");
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let node = d.path().join("capture-producer");
        std::fs::write(&node, b"#!/bin/sh\ncat >/dev/null\nprintf 'media'\nprintf '{\"event\":\"capture_complete\",\"frames\":2}\\n' >&2\n").unwrap();
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o700)).unwrap();
        let sh = std::fs::canonicalize("/bin/sh").unwrap();
        let tools = Tools {
            node,
            browser: sh.clone(),
            ffmpeg: sh,
            gl: BrowserGl::Default,
        };
        let journal = d.path().join("capture.journal");
        let start = || {
            Service::start_durable(
                tools.clone(),
                ArtifactStore::open(
                    &root,
                    Limits {
                        bytes: 100_000,
                        count: 5,
                    },
                )
                .unwrap(),
                Config {
                    queue_capacity: 4,
                    history: 8,
                    max_fills: 8,
                },
                &journal,
            )
            .unwrap()
        };
        let request = || Request {
            owner: "owner".into(),
            fill: "radar".into(),
            capture: Capture {
                width: 320,
                height: 180,
                fps: 5,
                frames: 2,
                document: "test".into(),
                background: Background::Opaque,
                windy: None,
                capture: CaptureOptions::default(),
                output_cadence: None,
            },
            maximum_bytes: 100,
            timeout: Duration::from_secs(10),
            disposable_preview: false,
        };
        let op = "scheduled-submit";
        let path = d.path().join("receipts");
        let ledger = Ledger::durable(&path).unwrap();
        let digest = digest_hex(b"capture body");
        let old_token = correlation_token("owner", op, "first slot", &digest);
        assert_eq!(
            ledger.reserve("owner", op, "first slot", &digest),
            Ok(Reserve::Fresh)
        );
        let service = start();
        let Submitted::Accepted(old) = service
            .submit_scheduled_correlated(request(), &old_token)
            .unwrap()
        else {
            panic!("new capture")
        };
        let State::Succeeded { artifact } = wait(&service, "owner", old) else {
            panic!("first capture did not succeed")
        };
        let Submitted::Accepted(newer) = service.submit(request()).unwrap() else {
            panic!("manual capture must be new")
        };
        assert!(matches!(
            wait(&service, "owner", newer),
            State::Succeeded { .. }
        ));
        service.shutdown();
        drop(service);
        drop(ledger);

        let service = start();
        let ledger = Arc::new(Ledger::durable(&path).unwrap());
        let pending = ledger.pending_scheduled_correlations().unwrap();
        let token = pending
            .get("owner")
            .and_then(|tokens| tokens.first())
            .unwrap();
        assert!(
            matches!(service.lookup_correlated("owner", "radar", token), Some((id, State::Succeeded { artifact: found })) if id == old && found == artifact)
        );
        service
            .install_reclaim_protection(move || {
                Ok(ReclaimProtection {
                    artifacts: std::collections::BTreeSet::new(),
                    pending: ledger.pending_scheduled_correlations()?,
                })
            })
            .unwrap();
        let new_token = correlation_token("owner", op, "next slot", &digest);
        let Submitted::Accepted(pressure) = service
            .submit_scheduled_correlated(request(), &new_token)
            .unwrap()
        else {
            panic!("new pressure capture")
        };
        assert!(matches!(
            wait(&service, "owner", pressure),
            State::Failed {
                kind: ErrorKind::StorageFull
            }
        ));
        assert!(service.pin(&artifact, "owner").is_ok());
    }

    #[test]
    fn canvas_cadence_maps_exactly_and_rejects_unrepresentable_rates() {
        assert_eq!(
            canvas_output_cadence(30000, 1001),
            Some(OutputCadence {
                num: 30000,
                den: 1001
            })
        );
        assert_eq!(
            Provider::default()
                .with_canvas_cadence(25, 1)
                .output_cadence(),
            Some(OutputCadence { num: 25, den: 1 })
        );
        for (num, den) in [(0, 1), (-25, 1), (25, 0), (25, -1), (1, 2), (i64::MAX, 1)] {
            assert_eq!(canvas_output_cadence(num, den), None, "{num}/{den}");
        }
    }

    #[test]
    fn player_targeted_capture_requires_a_known_canvas_cadence() {
        let unknown = Provider::default();
        assert!(matches!(
            unknown.submit(&operator(), "k", &body(Some("vt-1"))),
            Err(ControlError::Conflict(_))
        ));
        // Untargeted captures still pass validation (then: no service).
        assert!(matches!(
            unknown.submit(&operator(), "k", &body(None)),
            Err(ControlError::EngineBusy)
        ));
        // With the canvas cadence known, the conformed request validates.
        let known = Provider::default().with_canvas_cadence(30000, 1001);
        assert!(matches!(
            known.submit(&operator(), "k", &body(Some("vt-1"))),
            Err(ControlError::EngineBusy)
        ));
    }
}
