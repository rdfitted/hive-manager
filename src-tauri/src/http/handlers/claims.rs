use std::path::Path as FsPath;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::claims::{self, ClaimChange, ClaimOverlap, ClaimsError, ClaimsSnapshot, ClaimsStore, RegisterClaim, RepoKey, UpdateClaim};
use crate::domain::event::{Event, EventType, Severity};
use crate::events::EventBus;
use crate::http::error::ApiError;
use crate::http::state::AppState;
use crate::storage::StorageError;

use super::validate_session_id;

#[derive(Deserialize)]
pub struct ListClaimsQuery {
    session_id: Option<String>,
}

pub async fn register(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Json(input): Json<RegisterClaim>,
) -> Result<(StatusCode, Json<ClaimChange>), ApiError> {
    let key = RepoKey::parse(key).map_err(|error| claims_error(error.into()))?;
    validate_session_id(&input.session_id)?;
    let changed = tokio::task::spawn_blocking({
        let key = key.clone();
        let storage = state.storage.clone();
        move || {
            let session = storage.load_session(&input.session_id).map_err(|error| match error {
                StorageError::SessionNotFound(_) => ApiError::not_found("claimant session not found"),
                other => claims_error(other.into()),
            })?;
            if claims::repo_key(FsPath::new(&session.project_path)).map_err(claims_error)? != key {
                return Err(ApiError::bad_request("claimant session belongs to another repository"));
            }
            ClaimsStore::new(storage.base_dir()).register(&key, input).map_err(claims_error)
        }
    }).await.map_err(join_error)??;
    emit_overlaps(&state.event_bus, &key, &changed.overlaps).await;
    Ok((StatusCode::CREATED, Json(changed)))
}

pub async fn update(
    State(state): State<Arc<AppState>>,
    Path((key, id)): Path<(String, Uuid)>,
    Json(input): Json<UpdateClaim>,
) -> Result<Json<ClaimChange>, ApiError> {
    let key = RepoKey::parse(key).map_err(|error| claims_error(error.into()))?;
    let store = ClaimsStore::new(state.storage.base_dir());
    let store_key = key.clone();
    let changed = tokio::task::spawn_blocking(move || store.update(&store_key, id, input))
        .await.map_err(join_error)?.map_err(claims_error)?;
    emit_overlaps(&state.event_bus, &key, &changed.overlaps).await;
    Ok(Json(changed))
}

pub async fn list(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Query(query): Query<ListClaimsQuery>,
) -> Result<Json<ClaimsSnapshot>, ApiError> {
    let key = RepoKey::parse(key).map_err(|error| claims_error(error.into()))?;
    if let Some(session_id) = &query.session_id {
        validate_session_id(session_id)?;
    }
    let store = ClaimsStore::new(state.storage.base_dir());
    let snapshot = tokio::task::spawn_blocking(move || store.list(&key))
        .await.map_err(join_error)?.map_err(claims_error)?;
    Ok(Json(match query.session_id {
        Some(session_id) => snapshot.into_session(&session_id),
        None => snapshot,
    }))
}

pub(crate) fn claims_error(error: ClaimsError) -> ApiError {
    match error {
        ClaimsError::Invalid(message) => ApiError::bad_request(message),
        ClaimsError::NotFound => ApiError::not_found("claim not found"),
        other => {
            tracing::warn!(error = %other, "claims registry operation failed");
            ApiError::internal("claims registry operation failed")
        }
    }
}

fn join_error(error: tokio::task::JoinError) -> ApiError {
    tracing::warn!(%error, "claims registry task failed");
    ApiError::internal("claims registry task failed")
}

async fn emit_overlaps(bus: &EventBus, key: &RepoKey, overlaps: &[ClaimOverlap]) {
    for overlap in overlaps {
        for session_id in &overlap.session_ids {
            let event = Event {
                id: Uuid::new_v4().to_string(),
                session_id: session_id.clone(),
                cell_id: None,
                agent_id: None,
                event_type: EventType::ClaimsOverlap,
                timestamp: overlap.first_seen_at,
                payload: json!({ "repo_key": key, "overlap": overlap }),
                severity: Severity::Warning,
            };
            if let Err(error) = bus.publish(event).await {
                tracing::warn!(%error, %session_id, "failed to publish persisted claims overlap");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn claims_overlap_event_reaches_both_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let bus = EventBus::new(dir.path().to_path_buf());
        let mut subscriber = bus.subscribe();
        let key = RepoKey::parse("a".repeat(64)).unwrap();
        let overlap = ClaimOverlap {
            claim_ids: [Uuid::new_v4(), Uuid::new_v4()],
            session_ids: ["session-a".to_owned(), "session-b".to_owned()],
            first_seen_at: chrono::Utc::now(),
            ended_at: None,
        };
        emit_overlaps(&bus, &key, std::slice::from_ref(&overlap)).await;
        for id in &overlap.session_ids {
            let event = subscriber.try_recv().unwrap();
            assert_eq!(&event.session_id, id);
            let value = serde_json::to_value(event).unwrap();
            assert_eq!(value["event_type"], "claims.overlap");
            assert_eq!(value["payload"]["repo_key"], key.as_str());
        }
    }
}
