use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::claims::RepoKey;
use crate::conductor_view::admission::{AdmissionQueue, Entry, QueueError, QueueSnapshot};
use crate::conductor_view::{self, reaper, HiveView};
use crate::http::error::ApiError;
use crate::http::state::AppState;

use super::claims::claims_error;
use super::sessions::CreateSessionRequest;

const DEFAULT_TAIL: usize = 20;
const MAX_TAIL: usize = 100;

#[derive(Deserialize)]
pub struct HivesQuery {
    tail: Option<usize>,
}

#[derive(Serialize)]
pub struct HivesResponse {
    pub repo_key: RepoKey,
    pub hives: Vec<HiveView>,
    pub reaper_candidates: Vec<reaper::ReaperCandidate>,
}

pub async fn hives(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Query(query): Query<HivesQuery>,
) -> Result<Json<HivesResponse>, ApiError> {
    let repo_key = RepoKey::parse(key).map_err(|error| claims_error(error.into()))?;
    let tail = query.tail.unwrap_or(DEFAULT_TAIL).min(MAX_TAIL);
    let active = state.session_controller.read().list_sessions();
    let hives = conductor_view::list_hives(state.storage.clone(), active, repo_key.clone(), tail)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "conductor view read failed");
            ApiError::internal("conductor view read failed")
        })?;
    let reaper_candidates = reaper::live_candidates(&state, &hives);
    Ok(Json(HivesResponse {
        repo_key,
        hives,
        reaper_candidates,
    }))
}

pub async fn enqueue(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<Value>,
) -> Result<(StatusCode, Json<Entry>), ApiError> {
    serde_json::from_value::<CreateSessionRequest>(payload.clone())
        .map_err(|error| ApiError::bad_request(format!("invalid session payload: {error}")))?;
    let queue = AdmissionQueue::new(state.storage.base_dir());
    let entry = tokio::task::spawn_blocking(move || queue.enqueue(payload)).await.map_err(join_error)?.map_err(queue_error)?;
    Ok((StatusCode::ACCEPTED, Json(entry)))
}

pub async fn list(State(state): State<Arc<AppState>>) -> Result<Json<QueueSnapshot>, ApiError> {
    let queue = AdmissionQueue::new(state.storage.base_dir());
    let snapshot = tokio::task::spawn_blocking(move || queue.list()).await.map_err(join_error)?.map_err(queue_error)?;
    Ok(Json(snapshot))
}

pub async fn pause(State(state): State<Arc<AppState>>) -> Result<StatusCode, ApiError> {
    set_pause(&state, true).await
}

pub async fn resume(State(state): State<Arc<AppState>>) -> Result<StatusCode, ApiError> {
    set_pause(&state, false).await
}

async fn set_pause(state: &AppState, paused: bool) -> Result<StatusCode, ApiError> {
    let queue = AdmissionQueue::new(state.storage.base_dir());
    tokio::task::spawn_blocking(move || queue.set_paused(paused)).await.map_err(join_error)?.map_err(queue_error)?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn cancel(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    let queue = AdmissionQueue::new(state.storage.base_dir());
    tokio::task::spawn_blocking(move || queue.cancel(id)).await.map_err(join_error)?.map_err(queue_error)?;
    Ok(StatusCode::NO_CONTENT)
}

fn queue_error(error: QueueError) -> ApiError {
    match error {
        QueueError::NotFound => ApiError::not_found("admission entry not found"),
        QueueError::NotPending => ApiError::new(StatusCode::CONFLICT, "admission entry is no longer pending"),
        other => {
            tracing::warn!(error = %other, "admission queue operation failed");
            ApiError::internal("admission queue operation failed")
        }
    }
}

fn join_error(error: tokio::task::JoinError) -> ApiError {
    queue_error(error.into())
}
