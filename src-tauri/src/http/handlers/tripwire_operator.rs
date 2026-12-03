//! Operator resume over HTTP, and the Queen wake-up after any Resume (#499).

use super::tripwire::{resolve_async, TripwireDecision};
use crate::http::{error::ApiError, state::AppState};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Deserialize)]
pub(crate) struct ResumeRequest {
    /// The incident `id` from `GET /api/sessions/{id}/tripwire`. A freeze that
    /// changed since it was read is refused, never resumed blind.
    incident_id: String,
}

/// `POST /api/sessions/{id}/tripwire/resume`, operator token only. The same
/// code path as the UI's Resume button. Abort stays UI-only.
pub(crate) async fn resume_tripwire(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<ResumeRequest>,
) -> Result<Json<Value>, ApiError> {
    if !crate::operator_auth::verify(&headers) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "Resuming a frozen hive requires the operator token (X-Hive-Operator-Token)",
        ));
    }
    super::validate_session_id(&session_id)?;
    if state.session_controller.read().get_session(&session_id).is_none() {
        return Err(ApiError::not_found("Session not found"));
    }
    let woken = resume_and_wake_async(&state, &session_id, Some(&request.incident_id), "operator API")
        .await
        .map_err(|message| ApiError::new(StatusCode::CONFLICT, message))?;
    // The resume and the wake-up are separate outcomes: the incident is
    // already cleared, so a failed wake-up is retried as a plain operator
    // message to the Queen, never as a second resume.
    Ok(Json(json!({
        "resumed": true,
        "session_id": session_id,
        "queen_woken": woken.is_ok(),
        "wake_error": woken.err(),
    })))
}

/// Resume the freeze, drain queued deliveries, then tell the Queen. Without the
/// note she sits idle, because nothing else marks the end of a freeze. The outer
/// `Err` means the freeze was not resumed. The inner result is the wake-up delivery alone.
pub(crate) async fn resume_and_wake_async(
    state: &Arc<AppState>,
    session_id: &str,
    incident_id: Option<&str>,
    by: &str,
) -> Result<Result<(), String>, String> {
    let incident = resolve_async(state, session_id, incident_id, TripwireDecision::Resume)
        .await?
        .unwrap_or(Value::Null);
    let owned_state = Arc::clone(state);
    let owned_session = session_id.to_owned();
    let owned_by = by.to_owned();
    let woken = tokio::task::spawn_blocking(move || {
        wake_queen(&owned_state, &owned_session, &incident, &owned_by)
    })
    .await
    .map_err(|_| "Queen wake-up task failed".to_owned())?;
    Ok(woken)
}

fn wake_queen(state: &AppState, session_id: &str, incident: &Value, by: &str) -> Result<(), String> {
    let field = |name: &str| incident.get(name).and_then(Value::as_str).unwrap_or("unknown");
    let message = format!(
        "[HIVE MANAGER] The hive was frozen at {}: seat {}, rule {}, call {} ({}). \
The operator resumed it ({by}). Tool calls run again. Any messages or injects queued \
during the freeze are being delivered in order. Don't repeat the action that tripped the guard.",
        field("ts"),
        field("seat"),
        field("rule_id"),
        field("tool"),
        field("input_summary"),
    );
    let queen = format!("{session_id}-queen");
    match state
        .injection_manager
        .read()
        .operator_inject(session_id, &queen, &message, true)
    {
        Ok(_) => {
            tracing::info!(session_id, by, "Queen woken after tripwire resume");
            Ok(())
        }
        Err(error) => {
            tracing::warn!(session_id, %error, "Could not wake the Queen after tripwire resume");
            Err(format!("The hive resumed, but the Queen was not woken ({error}). Message her directly."))
        }
    }
}
