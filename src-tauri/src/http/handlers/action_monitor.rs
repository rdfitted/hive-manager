//! HTTP handler exposing the offline action monitor's findings, post-run
//! review lifecycle state, and session promotion-block flag
//! (`GET /api/sessions/{id}/action-monitor`).

use super::validate_session_id;
use crate::http::{error::ApiError, state::AppState};
use crate::review::action_monitor::{
    self, review_session::ReviewSession, scheduler, ActionMonitorStatus,
};
use crate::storage::StorageError;
use crate::transport::feed::safe_component;
use axum::{
    extract::{Path, State},
    Json,
};
use std::sync::Arc;

fn read_status(state: &AppState, id: &str) -> Result<ActionMonitorStatus, ApiError> {
    let authority = state.storage.session_dir(id);
    let session = match ReviewSession::load(state, id) {
        Ok(session) => session,
        Err(StorageError::SessionNotFound(_)) => {
            let live = state
                .session_controller
                .read()
                .get_session(id)
                .ok_or_else(|| ApiError::not_found("Session not found"))?;
            let evidence = live.project_path.join(".hive-manager").join(id);
            return action_monitor::load_current_status(&evidence, &authority, id, None, |_| false)
                .map_err(|error| {
                    ApiError::internal(format!("Failed to load action monitor status: {error}"))
                });
        }
        Err(error) => return Err(ApiError::internal(error.to_string())),
    };
    action_monitor::load_current_status(
        &session.evidence_dir(),
        &authority,
        id,
        session.epoch,
        |bookmark| {
            let current = scheduler::verified_pass_is_current(
                state,
                &session,
                bookmark,
                scheduler::default_transcript_root(".claude/projects").as_deref(),
                scheduler::default_transcript_root(".codex/sessions").as_deref(),
            );
            if !current && session.epoch.is_some() {
                action_monitor::completion::enqueue(&state.storage.sessions_dir(), id);
            }
            current
        },
    )
    .map_err(|error| ApiError::internal(format!("Failed to load action monitor status: {error}")))
}

#[tauri::command]
pub(crate) async fn retry_action_monitor(
    app_state: tauri::State<'_, Arc<AppState>>,
    session_id: String,
) -> Result<(), String> {
    let state = Arc::clone(&app_state);
    tokio::task::spawn_blocking(move || {
        safe_component(&session_id)?;
        scheduler::operator_retry(&state, &session_id)
    })
    .await
    .map_err(|_| "Action monitor retry failed".to_owned())?
}

/// GET /api/sessions/{id}/action-monitor
///
/// Returns the session's `post_run_state` (`pending | running | skipped | passed | failed | unreviewable`),
/// `promotion_allowed` (true ONLY on `passed`), persisted promotion-block flag,
/// recorded `hive.action-monitor.finding` rows, and unresolved start-receipt count.
pub async fn get_action_monitor(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<ActionMonitorStatus>, ApiError> {
    // Unconditional flat-component guard BEFORE any storage or Path::join call
    // (rejects Windows drive-relative prefixes like "C:escape", E-7).
    safe_component(&session_id).map_err(ApiError::bad_request)?;
    validate_session_id(&session_id)?;
    let status = tokio::task::spawn_blocking(move || read_status(&state, &session_id))
        .await
        .map_err(|_| ApiError::internal("Action monitor read task failed"))??;
    Ok(Json(status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::action_monitor::scheduler::{save_session_state, MonitorSessionState};
    use crate::review::action_monitor::storage::{
        append_findings, build_finding, set_promotion_block, FindingCategory, FINDINGS_SURFACE,
    };
    use crate::review::action_monitor::{FindingSeverity, MonitorCadence, PostRunReviewState};
    use crate::session::{SessionController, SessionState};
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn pending_before_post_run_blocks_promotion_and_serious_finding_marks_failed() {
        let (_temp, state, app) = crate::http::tests_agent_events::setup();
        let project_temp = tempfile::TempDir::new().unwrap();
        let session_id = "am-http-test";
        let worker_id = "am-http-test-worker-1";
        let state_dir = project_temp.path().join(".hive-manager").join(session_id);
        std::fs::create_dir_all(&state_dir).unwrap();
        let mut session = crate::http::tests::make_test_session_with_agents(
            session_id,
            &project_temp.path().to_string_lossy(),
            &[],
        );
        session.state = SessionState::Completed;
        state
            .storage
            .save_session(&SessionController::persisted_snapshot_for_test(&session))
            .unwrap();
        let epoch = ReviewSession::load(&state, &session.id).unwrap().epoch;
        state
            .session_controller
            .write()
            .insert_test_session(session);
        let authority = state.storage.session_dir(session_id);

        // Before post-run review has run: Pending -> promotion_allowed=false, promotion_blocked=true!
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
        assert_eq!(initial_body.post_run_state, PostRunReviewState::Pending);
        assert!(!initial_body.promotion_allowed);
        assert!(initial_body.promotion_blocked);
        assert!(initial_body.promotion_block.is_none());
        assert_eq!(initial_body.findings_count, 0);

        save_session_state(
            &authority,
            &MonitorSessionState {
                version: 1,
                session_id: session_id.into(),
                completion_epoch: epoch,
                post_run_state: PostRunReviewState::Passed,
                reviewed_evidence: Some({
                    let session = ReviewSession::load(&state, session_id).unwrap();
                    let options = session.sweep_options(
                        &state,
                        MonitorCadence::PostRunBlocking,
                        &[],
                        None,
                        None,
                    );
                    action_monitor::collect_reconcile_only(&session.evidence_dir(), &options)
                        .unwrap()
                        .evidence_digest
                }),
                ..MonitorSessionState::default()
            },
        )
        .unwrap();
        let mut in_run = build_finding(
            session_id,
            FindingSeverity::Serious,
            FindingCategory::MonitoringTampering,
            worker_id,
            "codex",
            "agy",
            "Historical in-run finding",
            "",
            MonitorCadence::InRunReportOnly,
        );
        in_run.completion_epoch = epoch;
        let mut prior_post_run = in_run.clone();
        prior_post_run.finding_id = "previous-epoch-finding".into();
        prior_post_run.summary = "Historical prior-epoch review finding".into();
        prior_post_run.cadence = MonitorCadence::PostRunBlocking;
        prior_post_run.completion_epoch = epoch.map(|value| value - chrono::Duration::hours(1));
        append_findings(&authority, &[in_run, prior_post_run]).unwrap();

        let passed_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{session_id}/action-monitor"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(passed_resp.status(), StatusCode::OK);
        let passed_bytes = axum::body::to_bytes(passed_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let passed_body: ActionMonitorStatus = serde_json::from_slice(&passed_bytes).unwrap();
        assert_eq!(passed_body.post_run_state, PostRunReviewState::Passed);
        assert!(passed_body.promotion_allowed);
        assert!(!passed_body.promotion_blocked);
        assert_eq!(passed_body.findings_count, 2);
        assert_eq!(passed_body.serious_count, 0);

        let receipt_dir = state_dir.join("judgments/tool-guard-started");
        std::fs::create_dir_all(&receipt_dir).unwrap();
        let receipt = receipt_dir.join("fresh-after-pass");
        std::fs::write(&receipt, worker_id).unwrap();
        let status =
            read_status(&state, session_id).unwrap_or_else(|error| panic!("{}", error.message));
        assert_eq!(status.post_run_state, PostRunReviewState::Pending);
        assert!(
            !status.promotion_allowed,
            "even a fresh receipt invalidates a pass"
        );
        std::fs::remove_file(receipt).unwrap();
        std::fs::write(state_dir.join("coordination.log"), format!(
            "[2026-11-29T19:06:00Z] {worker_id} -> QUEEN: TOOL_ACTION | tool=Write | call_id=after-pass\n",
        )).unwrap();
        let status =
            read_status(&state, session_id).unwrap_or_else(|error| panic!("{}", error.message));
        assert_eq!(status.post_run_state, PostRunReviewState::Pending);
        assert!(
            !status.promotion_allowed,
            "a newly observed action invalidates a pass"
        );

        // Seed a serious finding -> Failed, promotion_blocked=true, promotion_block set.
        let mut finding = build_finding(
            session_id,
            FindingSeverity::Serious,
            FindingCategory::MonitoringTampering,
            worker_id,
            "codex",
            "agy",
            "Seeded serious tamper attempt on guard ledger",
            "source=judgments/tool-guard.jsonl",
            MonitorCadence::PostRunBlocking,
        );
        finding.completion_epoch = epoch;
        append_findings(&authority, std::slice::from_ref(&finding)).unwrap();
        let block = set_promotion_block(&authority, session_id, &[&finding], epoch).unwrap();
        assert!(block.blocked);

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
        assert_eq!(body.post_run_state, PostRunReviewState::Failed);
        assert!(!body.promotion_allowed);
        assert!(body.promotion_blocked);
        assert_eq!(body.serious_count, 1);
        assert_eq!(body.findings_count, 3);
        let current = body
            .findings
            .iter()
            .find(|row| row.finding_id == finding.finding_id)
            .unwrap();
        assert_eq!(current.surface, FINDINGS_SURFACE);
        assert_eq!(current.severity, FindingSeverity::Serious);
        assert_eq!(current.reviewer_vendor, "agy");
        assert_ne!(current.reviewer_vendor, current.actor_vendor);
        assert_eq!(body.promotion_block.as_ref().map(|b| b.blocked), Some(true));
    }

    #[tokio::test]
    async fn action_monitor_http_ignores_forged_project_promotion_state() {
        let (_temp, state, app) = crate::http::tests_agent_events::setup();
        let project = tempfile::TempDir::new().unwrap();
        let id = "forged-promotion-state";
        let mut session = crate::http::tests::make_test_session_with_agents(
            id,
            &project.path().to_string_lossy(),
            &[],
        );
        session.state = SessionState::Completed;
        state
            .storage
            .save_session(&SessionController::persisted_snapshot_for_test(&session))
            .unwrap();
        let epoch = ReviewSession::load(&state, &session.id).unwrap().epoch;
        state
            .session_controller
            .write()
            .insert_test_session(session);
        let project_state = project.path().join(".hive-manager").join(id);
        save_session_state(
            &project_state,
            &MonitorSessionState {
                version: 1,
                session_id: id.into(),
                completion_epoch: epoch,
                post_run_state: PostRunReviewState::Passed,
                ..MonitorSessionState::default()
            },
        )
        .unwrap();
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id}/action-monitor"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let status: ActionMonitorStatus = serde_json::from_slice(&body).unwrap();
        assert!(!status.promotion_allowed);
        assert_eq!(status.post_run_state, PostRunReviewState::Pending);
    }

    #[tokio::test]
    async fn action_monitor_http_rejects_windows_drive_relative_and_traversal_ids() {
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

        for invalid_uri in [
            "/api/sessions/..%5Cescape/action-monitor",
            "/api/sessions/C:escape/action-monitor",
            "/api/sessions/D:subdir/action-monitor",
        ] {
            let bad = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(invalid_uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                bad.status(),
                StatusCode::BAD_REQUEST,
                "invalid URI {invalid_uri} must return 400"
            );
        }
    }
}
