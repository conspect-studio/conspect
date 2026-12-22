//! Durable assignments are not durable media grants. Re-authorize each mint.
use super::{
    doc, public_base, register_stream_session, screen_cast_dial_target, Action, AppState,
    CastSessionDoc, CastSessionRecord, ControlError, ControlResult, Principal, Response,
    StartCastSessionRequest,
};
use crate::cast_streams::AuthOrigin;
use crate::devices::cast::maintenance::{Intent, Retry};
use crate::routes::cast_streams::{mint_stream, requires_720p_ceiling, CreateCastStream};
use std::time::{SystemTime, UNIX_EPOCH};

fn now() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or_default()
}
fn unavailable() -> ControlError {
    ControlError::Conflict("Cannot save automatic reconnection on this engine".into())
}
async fn load(state: &AppState) -> ControlResult<()> {
    let dir = state
        .boot_model
        .as_ref()
        .ok_or_else(unavailable)?
        .state_dir();
    state
        .cast_sessions
        .maintenance
        .load(&dir)
        .await
        .map_err(|_| unavailable())
}

pub(super) async fn create(
    state: AppState,
    principal: Principal,
    origin: AuthOrigin,
    request: StartCastSessionRequest,
) -> ControlResult<Response> {
    if request.handoff_stream.is_some()
        || request.receiver_session.is_some()
        || request.feed.is_none()
        || request.output.is_some()
    {
        return Err(ControlError::Validation(
            "Choose a feed for automatic reconnection".into(),
        ));
    }
    let owner = match origin {
        AuthOrigin::ApiKey if principal.is_global() => format!("key:{}", principal.key_id),
        AuthOrigin::LocalAdmin if state.auth_disabled => "local".into(),
        _ => {
            return Err(ControlError::Conflict(
                "Automatic reconnection requires an unrestricted persistent operator key".into(),
            ))
        }
    };
    screen_cast_dial_target(&request.address, &state.dial_policy).await?;
    let intent = Intent {
        id: format!("cast-session-{}", uuid::Uuid::new_v4()),
        owner,
        prior_media: None,
        limit_to_720p: requires_720p_ceiling(&state, &principal, &request.address),
        address: request.address,
        name: request.name,
        feed: request.feed.ok_or_else(unavailable)?,
    };
    tokio::spawn(async move {
        let _guard = state.cast_sessions.transitions.lock().await;
        load(&state).await?;
        let store = &state.cast_sessions.maintenance;
        let count = store
            .all()
            .iter()
            .filter(|i| i.owner == intent.owner)
            .count();
        if count >= crate::cast_streams::MAX_STREAMS_PER_PRINCIPAL {
            return Err(ControlError::Conflict(
                "This operator already maintains eight displays".into(),
            ));
        }
        store.insert(intent.clone()).await.map_err(|_| {
            ControlError::Conflict(
                "Cannot save display. Check existing assignments and storage.".into(),
            )
        })?;
        let result = activate(&state, &intent).await;
        if !matches!(&result,Ok(response) if response.status().is_success()) {
            store.remove(&intent.id).await.map_err(|_| {
                ControlError::Conflict(
                    "Display saved but failed to start. Cancel retries on the Cast page.".into(),
                )
            })?;
        }
        result
    })
    .await
    .map_err(|_| unavailable())?
}

async fn activate(state: &AppState, intent: &Intent) -> ControlResult<Response> {
    let (principal, origin) = if intent.owner == "local" && state.auth_disabled {
        (Principal::local_admin(), AuthOrigin::LocalAdmin)
    } else {
        let key = intent.owner.strip_prefix("key:").ok_or_else(unavailable)?;
        let principal = state
            .api_keys
            .principal_for_key(key)
            .filter(Principal::is_global)
            .ok_or_else(unavailable)?;
        (principal, AuthOrigin::ApiKey)
    };
    principal.role.require(Action::Write)?;
    crate::auth::authorize_object(&principal, &intent.id)?;
    let base = match public_base(state) {
        Ok(base) => base,
        Err(response) => return Ok(*response),
    };
    let create = CreateCastStream {
        feed: Some(intent.feed.clone()),
        output: None,
    };
    let minted = match tokio::time::timeout(
        std::time::Duration::from_secs(15),
        mint_stream(
            state,
            &principal,
            origin,
            &create,
            intent.limit_to_720p || requires_720p_ceiling(state, &principal, &intent.address),
        ),
    )
    .await
    .map_err(|_| unavailable())??
    {
        Ok(minted) => minted,
        Err(response) => return Ok(response),
    };
    let request = StartCastSessionRequest {
        maintain: true,
        address: intent.address.clone(),
        name: intent.name.clone(),
        feed: create.feed,
        output: None,
        handoff_stream: None,
        receiver_session: None,
    };
    register_stream_session(
        state,
        &principal,
        &request,
        &base,
        minted,
        Some(intent.id.clone()),
    )
    .await
}

pub(super) fn pending(state: &AppState, intent: Intent) -> CastSessionDoc {
    doc(
        state,
        CastSessionRecord {
            id: intent.id,
            address: intent.address,
            name: intent.name,
            player_state: Some("connecting".into()),
            ..CastSessionRecord::default()
        },
    )
}

pub(crate) async fn reconcile(state: &AppState) {
    if state.boot_model.is_none() {
        return;
    }
    if load(state).await.is_err() {
        tracing::warn!("Cannot read cast assignments; preserving the journal and skipping restore");
        return;
    }
    let store = &state.cast_sessions.maintenance;
    // Bounded by the journal cap. Do not put every healthy display behind
    // an unrelated receiver’s DNS timeout during engine restart.
    let mut checks = tokio::task::JoinSet::new();
    for intent in store.all() {
        let id = &intent.id;
        if state.cast_sessions.get(id).is_some()
            || store
                .retry(id)
                .is_some_and(|r| r.next_retry_unix_ms > now())
        {
            continue;
        }
        let policy = state.dial_policy.clone();
        checks.spawn(async move {
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                screen_cast_dial_target(&intent.address, &policy),
            )
            .await;
            (intent, matches!(result, Ok(Ok(()))))
        });
    }
    while let Some(check) = checks.join_next().await {
        let Ok((intent, screened)) = check else {
            tracing::warn!("Cast target check interrupted; retrying next cycle");
            continue;
        };
        let id = &intent.id;
        let _guard = state.cast_sessions.transitions.lock().await;
        if store.get(id).is_none()
            || state.cast_sessions.get(id).is_some()
            || state.cast_sessions.retiring(id)
        {
            continue;
        }
        let reason = if screened {
            if matches!(activate(state,&intent).await, Ok(response) if response.status().is_success())
            {
                continue;
            }
            "unavailable"
        } else {
            "network"
        };
        let attempt = store.retry(id).map_or(1, |r| r.attempt.saturating_add(1));
        let delay = (5_u64 << attempt.saturating_sub(1).min(4)).min(60);
        store.set_retry(
            id,
            Some(Retry {
                attempt,
                delay_seconds: delay,
                next_retry_unix_ms: now() + delay * 1000,
                reason: reason.into(),
            }),
        );
    }
}
