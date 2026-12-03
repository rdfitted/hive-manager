use super::validate_session_id;
use crate::cred_broker::approval;
use crate::guard::frozen;
use crate::http::{error::ApiError, state::AppState};
use crate::session::{tripwire, Session};
use crate::storage::StorageError;
use axum::{
    extract::{Path, State},
    Json,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

static OPERATOR_DECISION: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TripwireDecision {
    Resume,
    Abort,
    Clear,
    DismissAlert,
}

#[derive(Default, Serialize)]
pub(crate) struct OperatorReview {
    #[serde(flatten)]
    tripwire: tripwire::Status,
    stopped: bool,
    approvals: Vec<ApprovalReview>,
    approval_error: Option<String>,
}

#[derive(Serialize)]
struct ApprovalReview {
    invocation_id: Uuid,
    review_binding: String,
    seat: String,
    command_label: String,
    expires_at: DateTime<Utc>,
}

fn session(state: &AppState, session_id: &str) -> Result<Session, ApiError> {
    validate_session_id(session_id)?;
    state
        .session_controller
        .read()
        .get_session(session_id)
        .ok_or_else(|| ApiError::not_found("Session not found"))
}

fn review_session(
    state: &AppState,
    session_id: &str,
) -> Result<(PathBuf, Option<Session>), ApiError> {
    validate_session_id(session_id)?;
    // The persisted fallback joins the ID into storage paths. On Windows a
    // drive-relative ID such as `C:x` makes Path::join discard the base, so only
    // plain [A-Za-z0-9_-] IDs may reach it (same rule as guard_external_stop).
    crate::transport::feed::safe_component(session_id)
        .map_err(|_| ApiError::bad_request("Invalid session ID"))?;
    if let Some(session) = state.session_controller.read().get_session(session_id) {
        return Ok((session.project_path.clone(), Some(session)));
    }
    persisted_project(state, session_id)
        .map_err(ApiError::internal)?
        .map(|path| (path, None))
        .ok_or_else(|| ApiError::not_found("Session not found"))
}

/// HTTP can inspect the redacted freeze record. A seat credential conveys no
/// authority to resolve it. Resume is on HTTP only behind the operator token
/// (`tripwire_operator::resume_tripwire`, #499). Abort and Clear stay Tauri-only.
pub(crate) async fn get_tripwire(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<tripwire::Status>, ApiError> {
    tokio::task::spawn_blocking(move || {
        let (project, _) = review_session(&state, &session_id)?;
        tripwire::load(&tripwire::state_dir(&project, &session_id))
            .map(Json)
            .map_err(|error| ApiError::internal(format!("Could not read tripwire: {error}")))
    })
    .await
    .map_err(|_| ApiError::internal("Tripwire read failed"))?
}

#[tauri::command]
pub(crate) async fn get_tripwire_status(
    app_state: tauri::State<'_, Arc<AppState>>,
    session_id: String,
) -> Result<OperatorReview, String> {
    let state = Arc::clone(&app_state);
    tokio::task::spawn_blocking(move || review_status(&state, &session_id))
        .await
        .map_err(|_| "Tripwire read failed".to_owned())?
}

#[tauri::command]
pub(crate) async fn resolve_tripwire(
    app_state: tauri::State<'_, Arc<AppState>>,
    session_id: String,
    incident_id: Option<String>,
    decision: TripwireDecision,
) -> Result<(), String> {
    let state = Arc::clone(&app_state);
    match decision {
        // #499: a Resume also wakes the Queen.
        // A failed wake-up is logged; the operator is at the app and can message
        // the Queen. Resume itself succeeded, so it is not reported as an error.
        TripwireDecision::Resume => super::tripwire_operator::resume_and_wake_async(
            &state,
            &session_id,
            incident_id.as_deref(),
            "Resume button",
        )
        .await
        .map(|_woken| ()),
        decision => resolve_async(&state, &session_id, incident_id.as_deref(), decision)
            .await
            .map(|_| ()),
    }
}

#[tauri::command]
pub(crate) async fn resolve_credential_approval(
    app_state: tauri::State<'_, Arc<AppState>>,
    session_id: String,
    invocation_id: Uuid,
    review_binding: String,
    approved: bool,
) -> Result<(), String> {
    let state = Arc::clone(&app_state);
    tokio::task::spawn_blocking(move || {
        decide_credential(
            &state,
            &session_id,
            invocation_id,
            &review_binding,
            approved,
        )
    })
    .await
    .map_err(|_| "Credential approval update failed".to_owned())?
}

pub(crate) fn guard_external_stop(state: &AppState, session_id: &str) -> Result<(), String> {
    crate::transport::feed::safe_component(session_id)
        .map_err(|_| "Cannot resolve tripwire state for an invalid session ID".to_owned())?;
    let live_project = state
        .session_controller
        .read()
        .get_session(session_id)
        .map(|session| session.project_path);
    let project = match live_project {
        Some(project) => Some(project),
        None => persisted_project(state, session_id)?,
    };
    let Some(project) = project else {
        return Ok(());
    };
    tripwire::ensure_unfrozen(&tripwire::state_dir(&project, session_id))
        .map_err(|error| error.to_string())
}

fn persisted_project(state: &AppState, session_id: &str) -> Result<Option<PathBuf>, String> {
    match state.storage.load_session(session_id) {
        Ok(session) if FsPath::new(&session.project_path).is_absolute() => {
            Ok(Some(session.project_path.into()))
        }
        Ok(_) => Err(
            "tripwire_state_unavailable: the persisted session requires an absolute project path"
                .into(),
        ),
        Err(StorageError::SessionNotFound(_)) => Ok(None),
        Err(error) => {
            tracing::warn!(session_id, %error, "Could not resolve persisted tripwire state");
            Err("tripwire_state_unavailable: could not read persisted session metadata".into())
        }
    }
}

fn review_status(state: &AppState, session_id: &str) -> Result<OperatorReview, String> {
    let (project, session) = review_session(state, session_id).map_err(|e| e.message)?;
    let dir = tripwire::state_dir(&project, session_id);
    let mut review = OperatorReview {
        tripwire: tripwire::load(&dir).map_err(|e| format!("Could not read tripwire: {e}"))?,
        stopped: review_stopped(session.as_ref()),
        ..OperatorReview::default()
    };
    if let Some(session) = session.filter(|_| !review.stopped) {
        match list_approvals(&dir, &session) {
            Ok(approvals) => review.approvals = approvals,
            Err(error) => review.approval_error = Some(error),
        }
    }
    Ok(review)
}

fn review_stopped(session: Option<&Session>) -> bool {
    // A persisted session has no running controller here. The operator can
    // clear its incident, then use the normal cold-resume flow.
    session.is_none_or(|session| tripwire::is_stopped(&session.state))
}

fn list_approvals(dir: &FsPath, session: &Session) -> Result<Vec<ApprovalReview>, String> {
    Ok(approval::list_pending(dir)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|row| {
            row.session == session.id && session.agents.iter().any(|agent| agent.id == row.seat)
        })
        .map(|row| ApprovalReview {
            invocation_id: row.invocation_id,
            review_binding: row.review_binding(),
            seat: row.seat,
            command_label: row.command_label,
            expires_at: row.expires_at,
        })
        .collect())
}

fn decide_credential(
    state: &AppState,
    session_id: &str,
    invocation_id: Uuid,
    review_binding: &str,
    approved: bool,
) -> Result<(), String> {
    let _guard = OPERATOR_DECISION.lock();
    let session = session(state, session_id).map_err(|e| e.message)?;
    let dir = tripwire::state_dir(&session.project_path, session_id);
    if approved {
        tripwire::ensure_unfrozen(&dir).map_err(|error| error.to_string())?;
    }
    if tripwire::is_stopped(&session.state)
        || !list_approvals(&dir, &session)?
            .iter()
            .any(|row| row.invocation_id == invocation_id && row.review_binding == review_binding)
    {
        return Err("The credential approval changed. Review the current request.".into());
    }
    approval::decide_reviewed(&dir, invocation_id, review_binding, approved)
        .map_err(|e| e.to_string())
}

/// Core synchronous state transition under `OPERATOR_DECISION` + per-session
/// frozen-queue lock. Returns `(resolved_incident_or_alert, should_drain)`.
fn resolve_core(
    state: &AppState,
    session_id: &str,
    incident_id: Option<&str>,
    decision: TripwireDecision,
) -> Result<(Option<serde_json::Value>, bool), String> {
    // The hook publishes with create-if-absent. Serialize operator actions so a
    // stale second Resume cannot remove a newly published incident.
    let _guard = OPERATOR_DECISION.lock();
    let (project, session) = review_session(state, session_id).map_err(|e| e.message)?;
    let dir = tripwire::state_dir(&project, session_id);
    if matches!(decision, TripwireDecision::DismissAlert) {
        let Some(expected_id) = incident_id else {
            return Err("The tripwire alert changed. Review the current alert.".into());
        };
        // F7: compare and remove the alert atomically under the guard AdmissionLock
        // so a concurrently updated alert cannot be silently dismissed.
        let cleared = frozen::clear_alert_if_matches(&dir, expected_id)
            .map_err(|e| format!("Could not dismiss the alert: {e}"))?;
        let Some(alert) = cleared else {
            return Err("The tripwire alert changed. Review the current alert.".into());
        };
        let value = serde_json::to_value(tripwire::Alert::from_parts(expected_id.to_owned(), alert)).ok();
        return Ok((value, false));
    }

    // Hold the per-session frozen-queue lock across freeze-marker clear / abort /
    // discard so concurrent enqueues cannot race Resume, Abort, or Clear (F4).
    let session_lock = state.frozen_session_lock(session_id);
    let _queue_guard = session_lock.lock();
    let status = tripwire::load(&dir).map_err(|e| format!("Could not read tripwire: {e}"))?;
    if !status.frozen
        || incident_id
            != status
                .incident
                .as_ref()
                .map(|incident| incident.id.as_str())
    {
        return Err("The tripwire incident changed. Review the current incident.".into());
    }

    let incident = status
        .incident
        .as_ref()
        .and_then(|incident| serde_json::to_value(incident).ok());
    let should_drain = match (review_stopped(session.as_ref()), decision) {
        (false, TripwireDecision::Resume) if incident_id.is_none() => {
            return Err("Cannot resume with an unreadable tripwire record".into());
        }
        (false, TripwireDecision::Resume) => {
            frozen::clear(&dir).map_err(|e| format!("Could not clear the freeze: {e}"))?;
            true
        }
        (true, TripwireDecision::Clear) => {
            frozen::clear(&dir).map_err(|e| format!("Could not clear the freeze: {e}"))?;
            state.discard_frozen_deliveries_locked(session_id, Some(&dir), "tripwire_clear");
            false
        }
        // Keep the marker available for review after stopping the session.
        (false, TripwireDecision::Abort) => {
            state.session_controller.read().stop_session(session_id)?;
            state.discard_frozen_deliveries_locked(session_id, Some(&dir), "tripwire_abort");
            false
        }
        _ => return Err("The session state changed. Review the current incident.".into()),
    };
    Ok((incident, should_drain))
}

/// Async operator resolution: runs the state transition on the blocking pool
/// and drains queued deliveries asynchronously through the live injection path.
pub(crate) async fn resolve_async(
    state: &Arc<AppState>,
    session_id: &str,
    incident_id: Option<&str>,
    decision: TripwireDecision,
) -> Result<Option<serde_json::Value>, String> {
    let owned_state = Arc::clone(state);
    let owned_session = session_id.to_owned();
    let owned_incident = incident_id.map(str::to_owned);
    let (incident, should_drain) = tokio::task::spawn_blocking(move || {
        resolve_core(
            &owned_state,
            &owned_session,
            owned_incident.as_deref(),
            decision,
        )
    })
    .await
    .map_err(|_| "Tripwire update failed".to_owned())??;
    if should_drain {
        // #522 F4: run the drain as its own task so dropping this future (for
        // example a client disconnect) cannot stop it between a write and its
        // commit, which would replay that delivery on the next resume.
        let drain_state = Arc::clone(state);
        let drain_session = session_id.to_owned();
        let _ = tokio::spawn(async move {
            drain_frozen_deliveries_async(&drain_state, &drain_session).await;
        })
        .await;
    }
    Ok(incident)
}

/// Returns the incident that was resolved, read under the same lock that checked
/// it, so a caller reporting it never describes a different freeze (#499).
#[cfg(test)]
pub(crate) fn resolve(
    state: &Arc<AppState>,
    session_id: &str,
    incident_id: Option<&str>,
    decision: TripwireDecision,
) -> Result<Option<serde_json::Value>, String> {
    let (incident, should_drain) = resolve_core(state, session_id, incident_id, decision)?;
    if should_drain {
        drain_frozen_deliveries_sync(state, session_id);
    }
    Ok(incident)
}

#[cfg(test)]
fn drain_frozen_deliveries_sync(state: &Arc<AppState>, session_id: &str) {
    let owned_state = Arc::clone(state);
    let owned_session = session_id.to_owned();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
            tokio::task::block_in_place(|| {
                handle.block_on(drain_frozen_deliveries_async(&owned_state, &owned_session));
            });
            return;
        }
    }
    let _ = std::thread::spawn(move || {
        if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            rt.block_on(drain_frozen_deliveries_async(&owned_state, &owned_session));
        }
    })
    .join();
}

/// Drains queued messages one item at a time in FIFO order under the per-session
/// drain lock (#522 F4):
/// - Re-checks frozen/stopped before EVERY item (including conversations).
/// - Routes injections through `inject::execute_queued_injection` (full per-target
///   transaction lock, baseline, nonce inheritance, observe-and-retry).
/// - Peeks instead of popping: the item stays queued (on disk and in the
///   capacity count) until it is delivered, and is re-checked against
///   frozen/stopped/discarded immediately before the write, after every other
///   lock is held, so a re-freeze, Abort or Clear mid-drain stops delivery.
/// - On failure: leaves the item at the front, emits
///   `EventType::FrozenDeliveryFailed`, and stops draining (never drops silently
///   and never replays already-committed items).
pub(crate) async fn drain_frozen_deliveries_async(state: &Arc<AppState>, session_id: &str) {
    use crate::http::state::QueuedFrozenDelivery;
    let drain_lock = state.frozen_drain_lock(session_id);
    let _drain_guard = drain_lock.lock().await;
    while let Some((generation, item)) = state.peek_next_frozen_delivery_if_unfrozen(session_id) {
        match &item {
            QueuedFrozenDelivery::Conversation {
                agent_id,
                from,
                content,
                authenticated_actor,
            } => {
                // The transcript write runs under the queue lock after a final
                // frozen/stopped/discarded check, so Abort or Clear can never be
                // followed by this write (#522 F4 fix-confirm).
                let gate_state = Arc::clone(state);
                let gate_session = session_id.to_owned();
                let gate: crate::storage::ConversationWriteGate =
                    Box::new(move |write| {
                        gate_state
                            .with_frozen_delivery_gate(&gate_session, generation, write)
                            .map_or(Ok(false), |result| result.map(|()| true))
                    });
                match state
                    .storage
                    .append_conversation_message_from_gated(
                        session_id,
                        agent_id,
                        from,
                        content,
                        authenticated_actor.clone(),
                        gate,
                    )
                    .await
                {
                    // Re-frozen, stopped or discarded: nothing was written.
                    Ok(None) => break,
                    Ok(Some(message)) => {
                        state.commit_frozen_delivery(session_id, generation);
                        if let Err(error) = state
                            .emit_conversation_message(session_id, agent_id, &message)
                            .await
                        {
                            tracing::warn!(
                                session_id,
                                agent_id,
                                %error,
                                "Delivered queued conversation message but failed to emit event"
                            );
                        }
                    }
                    Err(error) => {
                        let err_msg = error.to_string();
                        tracing::warn!(
                            session_id,
                            agent_id,
                            error = %err_msg,
                            "Failed to deliver queued conversation message on resume; left queued"
                        );
                        state.report_frozen_delivery_failed(session_id, &item, &err_msg);
                        break;
                    }
                }
            }
            QueuedFrozenDelivery::OperatorInject { .. }
            | QueuedFrozenDelivery::QueenInject { .. }
            | QueuedFrozenDelivery::EvaluatorInject { .. } => {
                match super::inject::execute_queued_injection(state, session_id, generation, &item)
                    .await
                {
                    Ok(true) => {
                        state.commit_frozen_delivery(session_id, generation);
                    }
                    // Re-frozen, stopped or discarded before the write: nothing
                    // was written; stop draining.
                    Ok(false) => break,
                    Err(error) => {
                        tracing::warn!(
                            session_id,
                            target = item.target_label(),
                            kind = item.kind_label(),
                            %error,
                            "Failed to deliver queued injection on resume; left queued"
                        );
                        state.report_frozen_delivery_failed(session_id, &item, &error);
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn review_session_refuses_drive_relative_ids() {
        // A drive-relative ID would make Path::join escape the session stores.
        for id in ["C:fixture", "c:x", "a:b", "id with space", ""] {
            assert!(crate::transport::feed::safe_component(id).is_err(), "{id}");
        }
        assert!(crate::transport::feed::safe_component("7b4be531-9aac-4725-a4c1-6706ed05c996").is_ok());
    }

    use super::*;
    use crate::guard::frozen::FreezeRecord;
    use crate::pty::{AgentRole, PtyManager};
    use axum::{
        body::Body,
        http::{Request, StatusCode},
        Router,
    };
    use std::{
        ffi::OsString,
        io::Write,
        process::{Command, Stdio},
        time::Duration,
    };
    use tower::ServiceExt;

    const SESSION: &str = "0170d724-23d6-4d98-a25b-3aade764af8c";
    const WORKER: &str = "0170d724-23d6-4d98-a25b-3aade764af8c-worker-1";
    const QUEEN: &str = "0170d724-23d6-4d98-a25b-3aade764af8c-queen";

    fn fixture() -> (tempfile::TempDir, Arc<AppState>, Router) {
        let (temp, state, router) = crate::http::tests_agent_events::setup();
        state.set_registry(Arc::new(crate::actions::build_registry()));
        state.storage.create_session_dir(SESSION).unwrap();
        state.session_controller.read().insert_test_session(
            crate::http::tests::make_test_session_with_agents(
                SESSION,
                temp.path().to_str().unwrap(),
                &[WORKER],
            ),
        );
        (temp, state, router)
    }

    fn freeze(dir: &std::path::Path, when: &str) {
        std::fs::create_dir_all(dir).unwrap();
        frozen::freeze(
            dir,
            &FreezeRecord {
                ts: when.into(),
                seat: WORKER.into(),
                vendor: "codex".into(),
                tool: "Bash".into(),
                reason_code: "policy_denied".into(),
                rule_id: "protected_hook_settings".into(),
                input_summary: "Change protected hook settings".into(),
            },
        )
        .unwrap();
    }

    #[test]
    #[ignore = "launched with fixture-only guard state"]
    fn fixture_guard() {
        let args = ["hook", "--vendor", "codex", "--session", SESSION, "--seat"]
            .map(OsString::from)
            .into_iter()
            .chain([
                std::env::var_os("TRIPWIRE_FIXTURE_SEAT").unwrap(),
                "--state-dir".into(),
                std::env::var_os("TRIPWIRE_FIXTURE_DIR").unwrap(),
            ]);
        assert_eq!(crate::guard::run_cli(args), 0);
    }

    fn guarded_call(dir: &FsPath, worktree: &FsPath, seat: &str, tool_command: &str) -> String {
        crate::guard::provision(dir, seat, Some(worktree)).unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        crate::process::hide_std_console_window(&mut command);
        let mut child = command
            .args([
                "--exact",
                "http::handlers::tripwire::tests::fixture_guard",
                "--ignored",
                "--nocapture",
            ])
            .env_clear()
            .env("TRIPWIRE_FIXTURE_SEAT", seat)
            .env("TRIPWIRE_FIXTURE_DIR", dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let payload = serde_json::json!({
            "session_id": "fixture-cli", "hook_event_name": "PreToolUse",
            "cwd": worktree, "tool_name": "Bash", "tool_use_id": "fixture-call",
            "tool_input": { "command": tool_command },
        });
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&serde_json::to_vec(&payload).unwrap())
            .unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success());
        String::from_utf8(result.stdout).unwrap()
    }

    #[tokio::test]
    async fn tripwire_persists_across_manager_restart_and_only_operator_can_resume() {
        let (temp, state, router) = fixture();
        let dir = tripwire::state_dir(temp.path(), SESSION);
        let worktree = temp.path().join("worktree");
        std::fs::create_dir(&worktree).unwrap();
        // A single non-kill-switch tripwire denies + raises an alert without freezing the Queen (#522).
        let worker_alert = guarded_call(
            &dir,
            &worktree,
            WORKER,
            "Set-Content .codex/hooks.json fixture",
        );
        assert!(worker_alert.contains("\"permissionDecision\":\"deny\""));
        assert!(!frozen::is_frozen(&dir).unwrap());
        let alert_status = tripwire::load(&dir).unwrap();
        assert!(!alert_status.frozen);
        assert!(alert_status.alert.is_some());
        let queen_allowed = guarded_call(&dir, &worktree, QUEEN, "git status");
        assert!(
            !queen_allowed.contains("\"permissionDecision\":\"deny\""),
            "single non-kill-switch tripwire must not freeze Queen: {queen_allowed}"
        );

        // guard_kill_switch has freeze = "always" and freezes immediately on the first hit.
        let worker = guarded_call(
            &dir,
            &worktree,
            WORKER,
            "export HIVE_TOOL_GUARD=off",
        );
        assert!(worker.contains("\"permissionDecision\":\"deny\""));
        let queen = guarded_call(&dir, &worktree, QUEEN, "git status");
        assert!(queen.contains("\"permissionDecision\":\"deny\""));
        let ledger = std::fs::read_to_string(
            dir.join("judgments")
                .join(crate::guard::ledger::LEDGER_FILE),
        )
        .unwrap();
        let queen_row: crate::guard::DecisionRow =
            serde_json::from_str(ledger.lines().last().unwrap()).unwrap();
        assert_eq!(queen_row.seat, QUEEN);
        assert_eq!(queen_row.reason_code, "hive_frozen");
        let worker_token = state
            .pty_manager
            .read()
            .mint_heartbeat_token_for_test(WORKER, SESSION, false);
        assert_eq!(
            state
                .pty_manager
                .read()
                .authenticate_heartbeat(SESSION, &worker_token)
                .unwrap()
                .0,
            WORKER
        );

        let restarted = PtyManager::new();
        let project = temp.path().to_owned();
        restarted
            .set_session_projects(Arc::new(move |id| (id == SESSION).then(|| project.clone())));
        restarted.attach_managed_guard();
        let role = AgentRole::Worker {
            index: 1,
            parent: None,
        };
        let err = restarted
            .create_session(WORKER.into(), role, "codex", &[], None, 120, 40)
            .unwrap_err();
        assert!(err.to_string().contains("hive_frozen"), "{err}");
        assert!(restarted
            .write(WORKER, b"fixture")
            .unwrap_err()
            .to_string()
            .contains("hive_frozen"));
        assert!(restarted.ensure_input_unfrozen(QUEEN).is_err());
        assert!(restarted
            .ensure_input_unfrozen(&format!("scratch:{SESSION}:fixture"))
            .is_err());

        let path = format!("/api/sessions/{SESSION}/tripwire");
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path.as_str())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let status: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status["frozen"], true);
        assert_eq!(status["incident"]["seat"], WORKER);

        for decision in ["resume", "abort", "clear"] {
            let request = Request::post(path.as_str())
                .header("X-Hive-Agent-Token", &worker_token)
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "decision": decision }).to_string(),
                ))
                .unwrap();
            assert_eq!(
                router.clone().oneshot(request).await.unwrap().status(),
                StatusCode::METHOD_NOT_ALLOWED
            );
        }
        assert!(frozen::is_frozen(&dir).unwrap());

        let incident_id = status["incident"]["id"].as_str().unwrap();
        resolve(&state, SESSION, Some(incident_id), TripwireDecision::Resume).unwrap();
        assert!(!frozen::is_frozen(&dir).unwrap());
        assert!(restarted.ensure_input_unfrozen(WORKER).is_ok());

        freeze(&dir, "2026-11-29T19:15:00Z");
        assert!(resolve(&state, SESSION, Some(incident_id), TripwireDecision::Resume).is_err());
        assert!(frozen::is_frozen(&dir).unwrap());
    }

    #[tokio::test]
    async fn tripwire_abort_keeps_the_incident_reviewable_until_the_operator_clears_it() {
        let (temp, state, router) = fixture();
        let dir = tripwire::state_dir(temp.path(), SESSION);
        freeze(&dir, "2026-11-29T19:14:00Z");
        let token = state
            .pty_manager
            .read()
            .mint_heartbeat_token_for_test(WORKER, SESSION, false);
        for (method, path, body) in [
            (
                "POST",
                format!("/api/sessions/{SESSION}/stop"),
                Body::empty(),
            ),
            ("DELETE", format!("/api/sessions/{SESSION}"), Body::empty()),
            (
                "POST",
                format!("/api/sessions/{SESSION}/close"),
                Body::empty(),
            ),
            (
                "POST",
                "/api/actions/session.stop".into(),
                Body::from(serde_json::json!({"id": SESSION}).to_string()),
            ),
        ] {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header("X-Hive-Agent-Token", &token)
                .header("content-type", "application/json")
                .body(body)
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
        }

        let status = review_status(&state, SESSION).unwrap();
        let incident = status.tripwire.incident.unwrap().id;
        assert!(resolve(&state, SESSION, Some(&incident), TripwireDecision::Clear).is_err());
        resolve(&state, SESSION, Some(&incident), TripwireDecision::Abort).unwrap();
        assert!(state
            .session_controller
            .read()
            .get_session(SESSION)
            .unwrap()
            .state
            .is_terminal());
        assert!(frozen::is_frozen(&dir).unwrap());
        let review = review_status(&state, SESSION).unwrap();
        assert!(review.stopped && review.tripwire.frozen);
        assert_eq!(review.tripwire.incident.unwrap().id, incident);
        assert!(resolve(&state, SESSION, Some("stale"), TripwireDecision::Clear).is_err());
        assert!(resolve(&state, SESSION, Some(&incident), TripwireDecision::Resume).is_err());
        assert!(frozen::is_frozen(&dir).unwrap());

        resolve(&state, SESSION, Some(&incident), TripwireDecision::Clear).unwrap();
        let cleared = review_status(&state, SESSION).unwrap();
        assert!(cleared.stopped && !cleared.tripwire.frozen);
        assert!(!frozen::is_frozen(&dir).unwrap());
        assert!(state.pty_manager.read().instance_id(WORKER).is_none());
    }

    #[test]
    fn tripwire_unreadable_marker_can_be_cleared_after_abort() {
        let (temp, state, _) = fixture();
        let dir = tripwire::state_dir(temp.path(), SESSION);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(frozen::FLAG_FILE), b"unreadable incident").unwrap();

        assert!(resolve(&state, SESSION, None, TripwireDecision::Resume).is_err());
        resolve(&state, SESSION, None, TripwireDecision::Abort).unwrap();
        let review = review_status(&state, SESSION).unwrap();
        assert!(review.stopped && review.tripwire.frozen);
        assert!(review.tripwire.incident.is_none());
        resolve(&state, SESSION, None, TripwireDecision::Clear).unwrap();
        assert!(!frozen::is_frozen(&dir).unwrap());
    }

    #[test]
    fn review_round_two_abort_reports_partial_stop_and_preserves_the_incident() {
        let (temp, state, _) = fixture();
        let dir = tripwire::state_dir(temp.path(), SESSION);
        let scratch_id = format!("scratch:{SESSION}:abort-test");
        let controller = state.session_controller.read();
        controller.insert_test_session(crate::http::tests::make_test_session_with_agents(
            SESSION, temp.path().to_str().unwrap(), &[WORKER, QUEEN],
        ));
        controller.insert_scratch_pty_ownership_for_test(SESSION, &scratch_id);
        {
            let manager = state.pty_manager.read();
            manager.create_session(
                WORKER.into(), AgentRole::Worker { index: 1, parent: None },
                "claude", &["--stub-tree-kill-fails-once"], None, 80, 24,
            ).unwrap();
            manager.create_session(QUEEN.into(), AgentRole::Queen, "claude", &[], None, 80, 24)
                .unwrap();
            manager.create_session(
                scratch_id.clone(), AgentRole::ScratchShell, "powershell",
                &["--stub-tree-kill-fails-once"], None, 80, 24,
            ).unwrap();
        }
        drop(controller);
        freeze(&dir, "2026-11-29T19:14:00Z");
        let current = review_status(&state, SESSION).unwrap();
        let incident = current.tripwire.incident.unwrap().id;

        let error = resolve(&state, SESSION, Some(&incident), TripwireDecision::Abort).unwrap_err();
        assert!(error.contains(&format!("{WORKER}: failed to stop")), "{error}");
        assert!(error.contains(&format!("{scratch_id}: failed to stop")), "{error}");
        assert!(error.contains(&format!("{QUEEN}: stopped")), "{error}");
        assert!(review_status(&state, SESSION).unwrap().tripwire.frozen);
        assert!(state.pty_manager.read().instance_id(WORKER).is_some());
        assert!(state.pty_manager.read().instance_id(QUEEN).is_none());
        assert!(state.session_controller.read().owns_scratch_pty_for_test(SESSION, &scratch_id));

        resolve(&state, SESSION, Some(&incident), TripwireDecision::Abort).unwrap();
        assert!(state.session_controller.read().get_session(SESSION).unwrap().state.is_terminal());
        assert!(!state.session_controller.read().owns_scratch_pty_for_test(SESSION, &scratch_id));
        assert!(frozen::is_frozen(&dir).unwrap());
    }

    #[tokio::test]
    async fn review_round_two_frozen_approval_keeps_the_pending_prompt() {
        use crate::actions::{ActionContext, Caller};
        use serde_json::json;

        let (temp, state, _) = fixture();
        let dir = tripwire::state_dir(temp.path(), SESSION);
        {
            let manager = state.pty_manager.read();
            manager.create_session(
                WORKER.into(), AgentRole::Worker { index: 1, parent: None },
                "claude", &[], None, 80, 24,
            ).unwrap();
            manager.attach_managed_guard();
        }
        let mut requester = ActionContext::new(Caller::Http, state.clone());
        requester.requester_agent_id = Some(WORKER.into());
        let issued = state.registry().dispatch("approval.request", &requester, json!({
            "session_id": SESSION, "target_agent_id": WORKER, "title": "Fixture approval"
        })).await.unwrap();
        let approval_id = issued["data"]["approvalId"].as_str().unwrap();
        let context = ActionContext::new(Caller::Frontend, state.clone());
        let decision = json!({"session_id": SESSION, "approval_id": approval_id, "decision": "approved"});

        freeze(&dir, "2026-11-29T19:14:00Z");
        let error = state.registry().dispatch("approval.resolve", &context, decision.clone())
            .await.unwrap_err();
        assert!(error.message.starts_with("hive_frozen:"), "{}", error.message);
        assert!(state.pending_approvals.lock().contains_key(approval_id));

        frozen::clear(&dir).unwrap();
        let delivered = state.registry().dispatch("approval.resolve", &context, decision)
            .await.unwrap();
        assert_eq!(delivered["delivered"], true);
        assert!(!state.pending_approvals.lock().contains_key(approval_id));
    }

    #[tokio::test]
    async fn tripwire_refuses_external_terminal_transitions() {
        let (temp, state, router) = fixture();
        let dir = tripwire::state_dir(temp.path(), SESSION);
        freeze(&dir, "2026-11-29T19:14:00Z");
        let token = state
            .pty_manager
            .read()
            .mint_heartbeat_token_for_test(WORKER, SESSION, false);
        let incident_id = review_status(&state, SESSION)
            .unwrap()
            .tripwire
            .incident
            .unwrap()
            .id;

        for (method, path, body) in [
            (
                "POST",
                format!("/api/sessions/{SESSION}/complete"),
                Body::empty(),
            ),
            (
                "POST",
                format!("/api/sessions/{SESSION}/continue"),
                Body::empty(),
            ),
            (
                "POST",
                "/api/actions/session.continue_after_planning".into(),
                Body::from(serde_json::json!({"id": SESSION}).to_string()),
            ),
            (
                "DELETE",
                format!("/api/sessions/{SESSION}/agents/{WORKER}"),
                Body::empty(),
            ),
            (
                "DELETE",
                format!(
                    "/api/sessions/{SESSION}/cells/{}",
                    crate::session::cell_status::PRIMARY_CELL_ID
                ),
                Body::empty(),
            ),
            (
                "POST",
                format!("/api/sessions/{SESSION}/resolver/launch"),
                Body::from(serde_json::json!({"candidate_ids": ["variant-a"]}).to_string()),
            ),
            (
                "POST",
                format!("/api/sessions/{SESSION}/fusion/select-winner"),
                Body::from(serde_json::json!({"variant": "variant-a"}).to_string()),
            ),
        ] {
            let request = Request::builder()
                .method(method)
                .uri(path.as_str())
                .header("X-Hive-Agent-Token", &token)
                .header("content-type", "application/json")
                .body(body)
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT, "{method} {path}");
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(
                json["error"].as_str().unwrap().starts_with("hive_frozen"),
                "{method} {path}"
            );

            let review = review_status(&state, SESSION).unwrap();
            assert!(review.tripwire.frozen);
            assert_eq!(review.tripwire.incident.unwrap().id, incident_id);
        }

        let session = state
            .session_controller
            .read()
            .get_session(SESSION)
            .unwrap();
        assert!(matches!(
            session.state,
            crate::session::SessionState::Running
        ));
        assert!(matches!(
            session.agents[0].status,
            crate::pty::AgentStatus::Running
        ));
    }

    fn save_quiet_persisted_fusion(state: &AppState, project: &FsPath) {
        let quiet_since = Utc::now() - chrono::Duration::minutes(20);
        let stored: crate::storage::PersistedSession = serde_json::from_value(serde_json::json!({
            "id": SESSION,
            "session_type": { "Fusion": { "variants": ["variant-a"] } },
            "project_path": project,
            "created_at": quiet_since,
            "last_activity_at": quiet_since,
            "agents": [],
            "state": "Running"
        }))
        .unwrap();
        state.storage.save_session(&stored).unwrap();
        let controller = state.session_controller.read();
        assert!(controller.get_session(SESSION).is_none());
        assert!(controller.can_complete_session(SESSION).is_ok());
    }

    #[tokio::test]
    async fn tripwire_refuses_completion_of_a_frozen_persisted_only_session() {
        let (temp, state, router) = crate::http::tests_agent_events::setup();
        save_quiet_persisted_fusion(&state, temp.path());
        let dir = tripwire::state_dir(temp.path(), SESSION);
        freeze(&dir, "2026-11-29T19:14:00Z");

        let request = Request::post(format!("/api/sessions/{SESSION}/complete"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            state.storage.load_session(SESSION).unwrap().state,
            "Running"
        );
        assert!(frozen::is_frozen(&dir).unwrap());
    }

    #[tokio::test]
    async fn tripwire_reports_unavailable_state_for_a_relative_persisted_project() {
        let (_temp, state, router) = crate::http::tests_agent_events::setup();
        save_quiet_persisted_fusion(&state, FsPath::new("relative-project"));

        let request = Request::post(format!("/api/sessions/{SESSION}/complete"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json["error"],
            "tripwire_state_unavailable: the persisted session requires an absolute project path"
        );
        assert_eq!(
            state.storage.load_session(SESSION).unwrap().state,
            "Running"
        );
    }

    #[test]
    fn guard_operator_can_review_and_clear_a_persisted_freeze_after_restart() {
        let (temp, state, _) = crate::http::tests_agent_events::setup();
        save_quiet_persisted_fusion(&state, temp.path());
        let dir = tripwire::state_dir(temp.path(), SESSION);
        freeze(&dir, "2026-11-29T19:14:00Z");

        let review = review_status(&state, SESSION).unwrap();
        assert!(review.tripwire.frozen && review.stopped);
        let incident = review.tripwire.incident.unwrap();
        assert_eq!(
            serde_json::to_value(&incident).unwrap()["rule_id"],
            "protected_hook_settings"
        );

        assert!(resolve(&state, SESSION, Some("stale"), TripwireDecision::Clear).is_err());
        assert!(resolve(&state, SESSION, Some(&incident.id), TripwireDecision::Resume).is_err());
        assert!(guard_external_stop(&state, SESSION).is_err());
        resolve(&state, SESSION, Some(&incident.id), TripwireDecision::Clear).unwrap();

        assert!(!review_status(&state, SESSION).unwrap().tripwire.frozen);
        assert!(guard_external_stop(&state, SESSION).is_ok());
        assert_eq!(state.storage.load_session(SESSION).unwrap().state, "Running");
    }

    #[test]
    fn review_round_two_close_reports_a_stop_failure_and_can_retry() {
        let (temp, state, _) = fixture();
        let dir = tripwire::state_dir(temp.path(), SESSION);
        let mut session = state.session_controller.read().get_session(SESSION).unwrap();
        session.no_git = true;
        let original_state = session.state.clone();
        state.session_controller.read().insert_test_session(session);
        state.pty_manager.read().create_session(
            WORKER.into(), AgentRole::Worker { index: 1, parent: None },
            "claude", &["--stub-tree-kill-fails-once"], None, 80, 24,
        ).unwrap();
        freeze(&dir, "2026-11-29T19:14:00Z");

        let controller = state.session_controller.read();
        let error = controller.close_session(SESSION).unwrap_err();
        assert!(error.contains(WORKER), "{error}");
        assert_eq!(controller.get_session(SESSION).unwrap().state, original_state);
        assert!(state.pty_manager.read().instance_id(WORKER).is_some());
        drop(controller);
        assert!(review_status(&state, SESSION).unwrap().tripwire.frozen);

        state.session_controller.read().close_session(SESSION).unwrap();
        assert!(matches!(state.session_controller.read().get_session(SESSION).unwrap().state,
            crate::session::SessionState::Closed));
        assert!(frozen::is_frozen(&dir).unwrap());
    }

    #[test]
    fn tripwire_rejects_a_drive_relative_id_before_resolving_persisted_state() {
        let (_temp, state, _) = crate::http::tests_agent_events::setup();
        let error = guard_external_stop(&state, "C:fixture").unwrap_err();
        assert!(error.contains("invalid session ID"));
    }

    #[tokio::test]
    async fn tripwire_refuses_resolver_launch_when_the_hive_freezes_during_the_wait() {
        let (temp, state, router) = fixture();
        {
            let controller = state.session_controller.read();
            let mut session = controller.get_session(SESSION).unwrap();
            session.session_type = crate::session::SessionType::Fusion {
                variants: vec!["variant-a".into()],
            };
            controller.insert_test_session(session);
        }
        let request = Request::post(format!("/api/sessions/{SESSION}/resolver/launch"))
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({
                    "candidate_ids": ["variant-a"], "timeout_secs": 5
                })
                .to_string(),
            ))
            .unwrap();
        let mut response = Box::pin(router.oneshot(request));
        // The route's first suspension is the candidate-artifact wait. Keep
        // the artifact absent until the request has reached that point.
        assert!(futures::poll!(response.as_mut()).is_pending());
        freeze(
            &tripwire::state_dir(temp.path(), SESSION),
            "2026-11-29T19:14:00Z",
        );
        state
            .storage
            .save_artifact(
                SESSION,
                "variant-a",
                &crate::domain::ArtifactBundle {
                    summary: Some("Fixture artifact".into()),
                    changed_files: Vec::new(),
                    commits: Vec::new(),
                    branch: "fixture-variant".into(),
                    test_results: None,
                    diff_summary: None,
                    unresolved_issues: Vec::new(),
                    confidence: None,
                    recommended_next_step: None,
                },
            )
            .unwrap();

        let response = response.await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json["error"].as_str().unwrap().starts_with("hive_frozen"));
        assert!(review_status(&state, SESSION).unwrap().tripwire.frozen);
        assert!(state
            .storage
            .load_resolver_output(SESSION)
            .unwrap()
            .is_none());
    }

    #[test]
    fn tripwire_blocks_the_protocol_input_branch_as_well_as_pty_input() {
        let (temp, state, _) = fixture();
        let manager = PtyManager::new();
        manager
            .create_session(
                WORKER.into(),
                AgentRole::Worker {
                    index: 1,
                    parent: None,
                },
                "fixture-shell",
                &[],
                None,
                80,
                24,
            )
            .unwrap();
        let project = temp.path().to_owned();
        manager.set_session_projects(Arc::new(move |id| (id == SESSION).then(|| project.clone())));
        manager.attach_managed_guard();
        manager.attach_transports(Arc::clone(state.transports()));
        let manager = Arc::new(parking_lot::RwLock::new(manager));
        let injection = crate::coordination::InjectionManager::new(
            Arc::clone(&manager),
            crate::storage::SessionStorage::new_with_base(temp.path().join("fixture-injection"))
                .unwrap(),
        );
        let transport = crate::http::tests_transport::FakeTransport::new();
        state
            .transports()
            .register(SESSION, WORKER, None, transport)
            .unwrap();

        let dir = tripwire::state_dir(temp.path(), SESSION);
        freeze(&dir, "2026-11-29T19:14:00Z");
        let frozen = injection.write_to_agent(WORKER, "confirm", true);
        assert!(matches!(frozen, Err(error) if error.to_string().contains("hive_frozen")));

        let status = review_status(&state, SESSION).unwrap();
        let incident = status.tripwire.incident.unwrap();
        resolve(
            &state,
            SESSION,
            Some(&incident.id),
            TripwireDecision::Resume,
        )
        .unwrap();
        let allowed = injection.write_to_agent(WORKER, "confirm", true).unwrap();
        assert_eq!(allowed.protocol_delivery.unwrap().confirmed, Some(true));
        manager.read().kill(WORKER).unwrap();
    }

    #[tokio::test]
    async fn tripwire_review_only_accepts_an_operator_decision_for_the_displayed_invocation() {
        let (temp, state, router) = fixture();
        let token = state
            .pty_manager
            .read()
            .mint_heartbeat_token_for_test(WORKER, SESSION, false);

        for approved in [false, true] {
            let run =
                crate::cred_broker::run_prod_write_fixture(temp.path(), SESSION, WORKER).unwrap();
            let displayed = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let review = review_status(&state, SESSION).unwrap();
                    if let Some(row) = review.approvals.into_iter().next() {
                        break row;
                    }
                    assert!(
                        !run.is_finished(),
                        "broker exited before publishing an approval"
                    );
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("broker published its pending invocation");
            assert!(!run.is_finished(), "broker waits for operator review");
            let request = Request::post(format!("/api/sessions/{SESSION}/tripwire"))
                .header("X-Hive-Agent-Token", &token)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::json!({
                    "invocationId": displayed.invocation_id, "reviewBinding": displayed.review_binding,
                    "approved": approved,
                }).to_string())).unwrap();
            assert_eq!(
                router.clone().oneshot(request).await.unwrap().status(),
                StatusCode::METHOD_NOT_ALLOWED
            );
            assert!(decide_credential(
                &state,
                SESSION,
                displayed.invocation_id,
                "old-binding",
                approved
            )
            .is_err());
            assert_eq!(review_status(&state, SESSION).unwrap().approvals.len(), 1);
            assert!(
                !run.is_finished(),
                "seat and stale decisions leave the invocation pending"
            );
            decide_credential(
                &state,
                SESSION,
                displayed.invocation_id,
                &displayed.review_binding,
                approved,
            )
            .unwrap();
            let outcome = tokio::time::timeout(Duration::from_secs(15), run)
                .await
                .expect("broker completed after operator decision")
                .unwrap();
            if approved {
                assert_eq!(outcome.unwrap(), 0);
            } else {
                assert!(matches!(
                    outcome,
                    Err(crate::cred_broker::Failure::ApprovalRejected)
                ));
            }
            assert!(review_status(&state, SESSION).unwrap().approvals.is_empty());
            assert!(decide_credential(
                &state,
                SESSION,
                displayed.invocation_id,
                &displayed.review_binding,
                !approved
            )
            .is_err());
        }
    }

    #[test]
    fn review_r1_f7_dismiss_alert_uses_atomic_match_under_guard_lock() {
        let (temp, state, _) = fixture();
        let dir = tripwire::state_dir(temp.path(), SESSION);
        let worktree = temp.path().join("worktree");
        std::fs::create_dir(&worktree).unwrap();
        let _ = guarded_call(&dir, &worktree, WORKER, "Set-Content .codex/hooks.json first");
        let first_id = tripwire::load(&dir).unwrap().alert.expect("first alert").id;

        // A second hit replaces the alert; dismissing with the stale first_id must fail and keep the newer alert.
        let _ = guarded_call(&dir, &worktree, WORKER, "Set-Content .codex/hooks.json second");
        let second_id = tripwire::load(&dir).unwrap().alert.expect("second alert").id;
        assert_ne!(first_id, second_id);

        assert!(resolve(
            &state,
            SESSION,
            Some(&first_id),
            TripwireDecision::DismissAlert
        )
        .is_err());
        assert_eq!(
            tripwire::load(&dir).unwrap().alert.expect("newer alert kept").id,
            second_id
        );

        // Dismissing with the current second_id succeeds and removes the alert.
        resolve(
            &state,
            SESSION,
            Some(&second_id),
            TripwireDecision::DismissAlert
        )
        .unwrap();
        assert!(tripwire::load(&dir).unwrap().alert.is_none());
    }
}
