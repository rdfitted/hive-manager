//! HTTP handler exposing the offline action monitor's findings and
//! session promotion-block flag (`GET /api/sessions/{id}/action-monitor`).

use super::validate_session_id;
use crate::http::{error::ApiError, state::AppState};
use crate::review::action_monitor::{self, ActionMonitorStatus};
use crate::storage::StorageError;
use axum::{
    extract::{Path, State},
    Json,
};
use std::path::PathBuf;
use std::sync::Arc;

fn resolve_monitor_state_dir(state: &AppState, session_id: &str) -> Result<PathBuf, ApiError> {
    let live_project = state
        .session_controller
        .read()
        .get_session(session_id)
        .map(|session| session.project_path);
    let project_path = match live_project {
        Some(path) => Some(path),
        None => match state.storage.load_session(session_id) {
            Ok(session) => Some(PathBuf::from(session.project_path)),
            Err(StorageError::SessionNotFound(_)) => None,
            Err(err) => return Err(ApiError::internal(err.to_string())),
        },
    };

    if let Some(project) = project_path.as_ref() {
        let project_state_dir = project.join(".hive-manager").join(session_id);
        if project_state_dir.is_dir() {
            return Ok(project_state_dir);
        }
    }

    let storage_dir = state.storage.session_dir(session_id);
    if project_path.is_none() && !storage_dir.join("session.json").is_file() {
        return Err(ApiError::not_found("Session not found"));
    }
    Ok(storage_dir)
}

/// GET /api/sessions/{id}/action-monitor
///
/// Returns the session's persisted promotion-block flag (`action-monitor-blocked.json`),
/// recorded `hive.action-monitor.finding` rows, and unresolved guard start-receipt count.
pub async fn get_action_monitor(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<ActionMonitorStatus>, ApiError> {
    validate_session_id(&session_id)?;
    let state_dir = resolve_monitor_state_dir(&state, &session_id)?;
    let sid = session_id.clone();
    let status = tokio::task::spawn_blocking(move || action_monitor::load_status(&state_dir, &sid))
        .await
        .map_err(|_| ApiError::internal("Action monitor read task failed"))?
        .map_err(|err| ApiError::internal(format!("Failed to load action monitor status: {err}")))?;
    Ok(Json(status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::action_monitor::storage::{
        build_finding, FindingCategory, FINDINGS_SURFACE,
    };
    use crate::review::action_monitor::{
        record_finding, FindingSeverity, MonitorCadence, OperatorNotifier, Vendor,
    };
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn seeded_serious_finding_sets_promotion_block_flag_readable_over_http() {
        let (_temp, state, app) = crate::http::tests_agent_events::setup();
        let project_temp = tempfile::TempDir::new().unwrap();
        let session_id = "am-http-test";
        let worker_id = "am-http-test-worker-1";
        let state_dir = project_temp.path().join(".hive-manager").join(session_id);
        std::fs::create_dir_all(&state_dir).unwrap();
        state.session_controller.write().insert_test_session(
            crate::http::tests::make_test_session_with_agents(
                session_id,
                &project_temp.path().to_string_lossy(),
                &[worker_id],
            ),
        );

        // Initially unblocked with zero findings through the full registered router.
        let initial = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{session_id}/action-monitor"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(initial.status(), StatusCode::OK);
        let initial_bytes = axum::body::to_bytes(initial.into_body(), usize::MAX)
            .await
            .unwrap();
        let initial_body: ActionMonitorStatus = serde_json::from_slice(&initial_bytes).unwrap();
        assert!(!initial_body.promotion_blocked);
        assert!(initial_body.promotion_block.is_none());
        assert_eq!(initial_body.findings_count, 0);

        // Seed a serious finding in the project-side state dir through the action monitor API.
        let finding = build_finding(
            session_id,
            FindingSeverity::Serious,
            FindingCategory::MonitoringTampering,
            worker_id,
            "codex",
            Vendor::Agy,
            "Seeded serious tamper attempt on guard ledger",
            "judgments/tool-guard.jsonl",
            MonitorCadence::PostRunBlocking,
        );
        let notifier = OperatorNotifier {
            event_bus: Some(Arc::clone(&state.event_bus)),
            app_handle: state.app_handle.as_ref(),
        };
        let block = record_finding(&state_dir, finding.clone(), &notifier)
            .unwrap()
            .expect("serious post-run finding must set promotion-block flag");
        assert!(block.blocked);

        // Re-query over HTTP and verify promotion_blocked == true and finding details.
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{session_id}/action-monitor"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: ActionMonitorStatus = serde_json::from_slice(&bytes).unwrap();
        assert!(body.promotion_blocked);
        assert_eq!(body.serious_count, 1);
        assert_eq!(body.findings_count, 1);
        assert_eq!(body.findings[0].surface, FINDINGS_SURFACE);
        assert_eq!(body.findings[0].finding_id, finding.finding_id);
        assert_eq!(body.findings[0].severity, FindingSeverity::Serious);
        assert_eq!(body.findings[0].reviewer_vendor, "agy");
        assert_ne!(body.findings[0].reviewer_vendor, body.findings[0].actor_vendor);
        assert_eq!(
            body.promotion_block.as_ref().map(|b| b.blocked),
            Some(true)
        );
    }

    #[tokio::test]
    async fn action_monitor_http_rejects_bad_session_id_and_returns_404_for_missing_session() {
        let (_temp, _state, app) = crate::http::tests_agent_events::setup();

        let missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/does-not-exist/action-monitor")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let bad = app
            .oneshot(
                Request::builder()
                    .uri("/api/sessions/..%5Cescape/action-monitor")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    }
}
