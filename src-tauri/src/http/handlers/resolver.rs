use std::{collections::HashSet, sync::Arc};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;

use crate::http::{error::ApiError, state::AppState};
use crate::orchestrator::resolver::{Resolver, ResolverError};
use crate::session::{CompletionBlockedError, CompletionError, SessionType};
use crate::storage::StorageError;

use super::{validate_candidate_ids, validate_session_id};

fn completion_blocked_to_api_error(error: CompletionBlockedError) -> ApiError {
    let mut details = std::collections::HashMap::new();
    details.insert(
        "current_state".to_string(),
        serde_json::json!(error.current_state),
    );
    details.insert(
        "unblock_paths".to_string(),
        serde_json::json!(error.unblock_paths),
    );
    details.insert(
        "remaining_quiescence_seconds".to_string(),
        serde_json::json!(error.remaining_quiescence_seconds),
    );
    ApiError::conflict_with_details(error.error, details)
}

fn map_completion_error(error: CompletionError) -> ApiError {
    match error {
        CompletionError::Blocked(blocked) => completion_blocked_to_api_error(blocked),
        CompletionError::NotFound(message) => ApiError::not_found(message),
        CompletionError::Storage(message) => ApiError::internal(message),
    }
}

#[derive(Debug, Deserialize)]
pub struct LaunchResolverRequest {
    pub candidate_ids: Vec<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

pub async fn launch_resolver(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<LaunchResolverRequest>,
) -> Result<Json<crate::domain::ResolverOutput>, ApiError> {
    validate_session_id(&session_id)?;
    validate_candidate_ids(&body.candidate_ids)?;
    crate::http::handlers::tripwire::guard_external_stop(&state, &session_id)
        .map_err(|error| ApiError::new(StatusCode::CONFLICT, error))?;

    if body.candidate_ids.is_empty() {
        return Err(ApiError::bad_request("candidate_ids must not be empty"));
    }

    // Check session exists and is Fusion/Debate mode
    let session = {
        let controller = state.session_controller.read();
        controller.get_session(&session_id)
    };

    let variants = if let Some(ref session) = session {
        match &session.session_type {
            SessionType::Fusion { variants } => Some(variants.clone()),
            SessionType::Debate { variants } => Some(variants.clone()),
            _ => None,
        }
    } else {
        // Fall back to persisted session
        match state.storage.load_session(&session_id) {
            Ok(persisted) => match persisted.session_type {
                crate::storage::SessionTypeInfo::Fusion { variants } => Some(variants),
                crate::storage::SessionTypeInfo::Debate { variants } => Some(variants),
                _ => None,
            },
            Err(StorageError::SessionNotFound(_)) => {
                return Err(ApiError::not_found(format!(
                    "Session {} not found",
                    session_id
                )));
            }
            Err(err) => return Err(ApiError::internal(err.to_string())),
        }
    };

    let variants = match variants {
        Some(variants) => variants,
        None => {
            return Err(ApiError::bad_request(
                "Resolver launch is only available for Fusion or Debate sessions",
            ))
        }
    };

    let allowed_candidates: HashSet<_> = variants.into_iter().collect();
    if let Some(unknown_candidate) = body
        .candidate_ids
        .iter()
        .find(|candidate_id| !allowed_candidates.contains(candidate_id.as_str()))
    {
        return Err(ApiError::bad_request(format!(
            "Unknown candidate ID '{}' for Fusion/Debate session {}",
            unknown_candidate, session_id
        )));
    }

    // Launch resolver
    let resolver_storage = crate::storage::SessionStorage::new_with_base(
        state.storage.base_dir().clone(),
    )
    .map_err(|err| ApiError::internal(format!("Failed to initialize resolver storage: {}", err)))?;
    let resolver = Resolver::new_with_event_bus(resolver_storage, Arc::clone(&state.event_bus));

    // Wait for candidates if timeout specified
    if let Some(timeout_secs) = body.timeout_secs {
        let timeout = std::time::Duration::from_secs(timeout_secs);
        let waiting_session = session_id.clone();
        let candidate_ids = body.candidate_ids.clone();
        let wait_storage =
            crate::storage::SessionStorage::new_with_base(state.storage.base_dir().clone())
                .map_err(|err| {
                    ApiError::internal(format!("Failed to initialize resolver storage: {}", err))
                })?;
        let wait_result = tokio::task::spawn_blocking(move || {
            let resolver = Resolver::new(wait_storage);
            resolver.wait_for_candidates(&waiting_session, &candidate_ids, timeout)
        })
        .await
        .map_err(|err| ApiError::internal(format!("Resolver wait task failed: {}", err)))?;

        crate::http::handlers::tripwire::guard_external_stop(&state, &session_id)
            .map_err(|error| ApiError::new(StatusCode::CONFLICT, error))?;
        wait_result.map_err(|err| match err {
            ResolverError::Timeout => ApiError::new(
                StatusCode::REQUEST_TIMEOUT,
                "Timed out waiting for candidate artifacts",
            ),
            ResolverError::NoCandidates => {
                ApiError::bad_request("No candidate artifacts available")
            }
            other => ApiError::internal(other.to_string()),
        })?;
    }

    let output = resolver
        .launch(&session_id, body.candidate_ids)
        .map_err(|err| match err {
            ResolverError::NoCandidates => {
                ApiError::bad_request("No candidate artifacts available")
            }
            ResolverError::Timeout => {
                ApiError::new(StatusCode::REQUEST_TIMEOUT, "Resolver timed out")
            }
            ResolverError::IncompleteCandidates {
                requested,
                assembled,
            } => ApiError::bad_request(format!(
                "Incomplete candidates: requested {}, assembled {}",
                requested, assembled
            )),
            other => ApiError::internal(other.to_string()),
        })?;

    // Persist output
    resolver
        .persist_output(&session_id, &output)
        .map_err(|err| ApiError::internal(err.to_string()))?;

    state
        .session_controller
        .read()
        .mark_session_completed(&session_id)
        .map_err(map_completion_error)?;

    Ok(Json(output))
}

pub async fn get_resolver_output(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<crate::domain::ResolverOutput>, ApiError> {
    validate_session_id(&session_id)?;

    let session_exists = if {
        let controller = state.session_controller.read();
        controller.get_session(&session_id).is_some()
    } {
        true
    } else {
        match state.storage.load_session(&session_id) {
            Ok(_) => true,
            Err(StorageError::SessionNotFound(_)) => false,
            Err(err) => return Err(ApiError::internal(err.to_string())),
        }
    };

    if !session_exists {
        return Err(ApiError::not_found(format!(
            "Session {} not found",
            session_id
        )));
    }

    let output = state
        .storage
        .load_resolver_output(&session_id)
        .map_err(|err| ApiError::internal(err.to_string()))?
        .ok_or_else(|| {
            ApiError::not_found(format!("Resolver output not found for {}", session_id))
        })?;

    Ok(Json(output))
}
