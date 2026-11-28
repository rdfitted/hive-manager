//! Cross-lane HTTP integration tests for Antigravity (`agy`) parity and per-lane
//! model-preference spawning (#475).

use super::tests::{make_test_session_with_agents, setup_test_app_with_controller_at};
use super::tests_agent_events::setup;
use crate::adapters::AntigravityAdapter;
use crate::http::state::AppState;
use crate::orchestrator::work_graph::schema::{
    BindingRef, NodeContract, NodeKind, NodeStatus, TaskGraph, WorkNode,
};
use crate::pty::{AgentRole, AgentStatus};
use crate::coordination::StateManager;
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use chrono::Utc;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const SESSION_ID: &str = "agy-parity-http";
const AGENT_ID: &str = "agy-parity-http-worker-1";
const QUEEN_ID: &str = "agy-parity-http-queen";

const AGY_HISTORY_MATCH: &str = include_str!("../delivery/fixtures/agy-history-match.jsonl");
const AGY_HISTORY_NEGATIVES: &str = include_str!("../delivery/fixtures/agy-history-negatives.jsonl");
const AGY_PTY_COMPOSER_EMPTY: &[u8] = include_bytes!("../delivery/fixtures/agy-pty-composer-empty.bin");

fn setup_agy_inject_hive(
    project_path: PathBuf,
    pty_seed: &[u8],
) -> (tempfile::TempDir, Arc<AppState>, Router) {
    let (temp, state, app) = setup();
    let mut session = make_test_session_with_agents(
        SESSION_ID,
        "agy parity fixture",
        &[AGENT_ID, QUEEN_ID],
    );
    session.project_path = project_path.clone();
    session.no_git = true;
    session.agents[0].role = AgentRole::Worker {
        index: 1,
        parent: None,
    };
    session.agents[0].status = AgentStatus::Running;
    session.agents[0].config.cli = "antigravity".to_string();
    session.agents[0].config.model = Some("gemini-4-neon-high".to_string());
    session.agents[1].role = AgentRole::Queen;
    session.agents[1].status = AgentStatus::Running;

    let project_str = project_path.to_string_lossy().into_owned();
    {
        let pty = state.pty_manager.read();
        pty.create_session(
            AGENT_ID.to_string(),
            AgentRole::Worker {
                index: 1,
                parent: None,
            },
            "agy",
            &[],
            Some(&project_str),
            120,
            40,
        )
        .unwrap();
        pty.create_session(
            QUEEN_ID.to_string(),
            AgentRole::Queen,
            "claude",
            &[],
            Some(&project_str),
            120,
            40,
        )
        .unwrap();
        pty.record_output_for_test(AGENT_ID, pty_seed);
    }

    std::fs::create_dir_all(state.storage.session_dir(SESSION_ID)).unwrap();
    state.session_controller.read().insert_test_session(session);
    (temp, state, app)
}

async fn post_json(app: Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        panic!(
            "POST {uri} returned {status}. JSON decode failed ({error}). Response body was {:?}",
            String::from_utf8_lossy(&bytes)
        )
    });
    (status, json)
}

#[tokio::test]
#[should_panic(expected = "returned 200 OK. JSON decode failed")]
async fn post_json_rejects_plain_text_success_reply() {
    let app = Router::new().route(
        "/inject",
        axum::routing::post(|| async { (StatusCode::OK, "plain-text injection reply") }),
    );

    post_json(app, "/inject", json!({})).await;
}

async fn get_json(app: Router, uri: &str) -> (StatusCode, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn wait_for_written_nonce(state: &AppState, agent_id: &str) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let writes = state
                .pty_manager
                .read()
                .write_records_for_test(agent_id)
                .unwrap_or_default();
            for write in writes {
                let text = String::from_utf8_lossy(&write);
                if let Some(start) = text.find("[hive-msg:") {
                    let rest = &text[start..];
                    if let Some(end) = rest.find(']') {
                        return rest[..=end].to_owned();
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("injected payload must carry a [hive-msg:<hex>] nonce")
}

fn transcript_history_path(state: &AppState) -> PathBuf {
    let dir = state
        .storage
        .base_dir()
        .join("transcript-test-home/.gemini/antigravity-cli");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("history.jsonl")
}

fn json_escaped_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let quoted = serde_json::to_string(raw.as_ref()).unwrap();
    quoted[1..quoted.len() - 1].to_string()
}

fn spawn_history_writer_from_template(
    state: Arc<AppState>,
    template: &'static str,
    template_workspace: &'static str,
    target_workspace: PathBuf,
    timestamp_ms: i64,
) -> tokio::task::JoinHandle<String> {
    tokio::spawn(async move {
        let nonce = wait_for_written_nonce(&state, AGENT_ID).await;
        let rendered = template
            .replace(template_workspace, &json_escaped_path(&target_workspace))
            .replace("[hive-msg:a1b2c3d4]", &nonce)
            .replace("1795800000000", &timestamp_ms.to_string())
            .replace("1795800005000", &timestamp_ms.to_string());
        std::fs::write(transcript_history_path(&state), rendered).unwrap();
        nonce
    })
}

fn init_git_project() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    for args in [
        vec!["init", "-q"],
        vec![
            "-c",
            "user.email=hive@example.com",
            "-c",
            "user.name=Hive Test",
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "agy parity http fixture",
        ],
    ] {
        let output = std::process::Command::new("git")
            .args(&args)
            .current_dir(project.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git fixture {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    project
}

#[tokio::test]
async fn agy_inject_reaches_transcript_confirmed_from_fixture_history_when_idle() {
    assert!(
        AntigravityAdapter::composer_is_idle(AGY_PTY_COMPOSER_EMPTY, (120, 40)),
        "empty composer fixture at 120x40 must be positively idle"
    );
    let workspace_root = tempfile::tempdir().unwrap();
    let seat_1 = workspace_root.path().join("seat-1");
    std::fs::create_dir_all(&seat_1).unwrap();

    let (_temp, state, app) = setup_agy_inject_hive(seat_1.clone(), AGY_PTY_COMPOSER_EMPTY);
    let writer = spawn_history_writer_from_template(
        Arc::clone(&state),
        AGY_HISTORY_MATCH,
        r"C:\\hive-test\\seat-1",
        seat_1,
        Utc::now().timestamp_millis() + 1_000,
    );

    let (status, response) = post_json(
        app,
        &format!("/api/sessions/{SESSION_ID}/inject"),
        json!({
            "target_agent_id": AGENT_ID,
            "message": "Parity idle inject"
        }),
    )
    .await;
    writer.await.unwrap();

    assert_eq!(status, StatusCode::OK, "inject failed: {response}");
    assert_eq!(response["submit_confirmed"], json!(true), "{response}");
    assert_eq!(response["submit_confirmation_basis"], "transcript-confirmed");
    assert_eq!(response["submit_confirmation_source"], "transcript");
    assert_eq!(response["submit_attempts"], 1);
}

#[tokio::test]
async fn agy_inject_rejects_the_old_smoke_route_and_missing_target() {
    let workspace = tempfile::tempdir().unwrap();
    let (_temp, _state, app) =
        setup_agy_inject_hive(workspace.path().to_path_buf(), AGY_PTY_COMPOSER_EMPTY);
    let body = json!({"message": "Check 4 parity probe"}).to_string();
    for (uri, status) in [
        (
            format!("/api/sessions/{SESSION_ID}/agents/{AGENT_ID}/inject"),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("/api/sessions/{SESSION_ID}/inject"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let request = Request::post(uri.as_str())
            .header("content-type", "application/json")
            .body(Body::from(body.clone()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status, "POST {uri}");
    }
}

#[tokio::test]
async fn agy_inject_busy_composer_stays_transcript_pending_busy() {
    let mut busy_pty = AGY_PTY_COMPOSER_EMPTY.to_vec();
    busy_pty.extend_from_slice(
        "\x1b[2J\x1b[H\u{2500}\u{2500}\u{2500}\u{2500}\r\n> \r\n\u{2500}\u{2500}\u{2500}\u{2500}\r\nesc to cancel                                                                             auto \u{00b7} Gemini 4 Hydrogen \u{00b7} low\r\n"
            .as_bytes(),
    );
    assert!(
        !AntigravityAdapter::composer_is_idle(&busy_pty, (120, 40)),
        "busy composer footer must not read as idle"
    );

    let workspace_root = tempfile::tempdir().unwrap();
    let seat_1 = workspace_root.path().join("seat-1");
    std::fs::create_dir_all(&seat_1).unwrap();

    let (_temp, state, app) = setup_agy_inject_hive(seat_1.clone(), &busy_pty);
    let writer = spawn_history_writer_from_template(
        Arc::clone(&state),
        AGY_HISTORY_MATCH,
        r"C:\\hive-test\\seat-1",
        seat_1,
        Utc::now().timestamp_millis() + 1_000,
    );

    let (status, response) = post_json(
        app,
        &format!("/api/sessions/{SESSION_ID}/inject"),
        json!({
            "target_agent_id": AGENT_ID,
            "message": "Parity busy inject"
        }),
    )
    .await;
    writer.await.unwrap();

    assert_eq!(status, StatusCode::OK, "inject failed: {response}");
    assert_eq!(
        response.get("submit_confirmed"),
        Some(&Value::Null),
        "{response}"
    );
    assert_eq!(
        response["submit_confirmation_basis"],
        "transcript-pending-busy"
    );
    assert_eq!(response["submit_confirmation_source"], "transcript");
    assert_eq!(
        response["submit_attempts"], 1,
        "matching history row suppresses duplicate Enter even while busy"
    );
}

#[tokio::test]
async fn agy_inject_wrong_workspace_history_never_confirms() {
    let workspace_root = tempfile::tempdir().unwrap();
    let seat_1 = workspace_root.path().join("seat-1");
    let seat_2 = workspace_root.path().join("seat-2");
    std::fs::create_dir_all(&seat_1).unwrap();
    std::fs::create_dir_all(&seat_2).unwrap();

    let wrong_workspace_line = format!(
        "{}\n",
        AGY_HISTORY_NEGATIVES
            .lines()
            .next()
            .expect("negatives fixture line 0 must exist")
    );
    let wrong_workspace_line: &'static str = Box::leak(wrong_workspace_line.into_boxed_str());

    let (_temp, state, app) = setup_agy_inject_hive(seat_1, AGY_PTY_COMPOSER_EMPTY);
    let writer = spawn_history_writer_from_template(
        Arc::clone(&state),
        wrong_workspace_line,
        r"C:\\hive-test\\seat-2",
        seat_2,
        Utc::now().timestamp_millis() + 1_000,
    );

    let (status, response) = post_json(
        app,
        &format!("/api/sessions/{SESSION_ID}/inject"),
        json!({
            "target_agent_id": AGENT_ID,
            "message": "Parity wrong-workspace inject"
        }),
    )
    .await;
    writer.await.unwrap();

    assert_eq!(status, StatusCode::OK, "inject failed: {response}");
    assert!(
        matches!(
            response.get("submit_confirmed"),
            Some(Value::Null | Value::Bool(false))
        ),
        "wrong-workspace history line must have unconfirmed or pending evidence: {response}"
    );
    assert_ne!(
        response["submit_confirmation_basis"], "transcript-confirmed",
        "wrong-workspace history line must never produce transcript-confirmed: {response}"
    );
}

#[tokio::test]
async fn mixed_lineup_preference_fixture_spawns_p1_to_p3_with_right_cli_and_model() {
    let project = init_git_project();
    let storage_root = tempfile::tempdir().unwrap();
    let pref_dir = tempfile::tempdir().unwrap();
    let pref_path = pref_dir.path().join("model-preferences.json");

    let mixed_prefs = r#"{
  "schema_version": 1,
  "updated": "2026-11-28",
  "roles": {
    "master_planner": {
      "prefer": [
        { "cli": "claude", "model": "opus", "effort": "high" }
      ]
    },
    "queen": {
      "prefer": [
        { "cli": "claude", "model": "opus", "effort": "high" }
      ]
    },
    "principal_design": {
      "prefer": [
        { "cli": "antigravity", "model": "gemini-4-neon-high", "effort": "high", "when": "P1 design" },
        { "cli": "codex", "model": "gpt-6.2-sol", "effort": "high", "when": "P3 codex slot" }
      ]
    },
    "principal_mechanical_or_large": {
      "prefer": [
        {
          "cli": "antigravity",
          "model": "gemini-pro-orchestrator",
          "effort": "high",
          "orchestrator": { "planner": "gemini-4-carbon-high", "executor": "gemini-4-hydrogen-high" }
        }
      ]
    }
  },
  "never": ["gpt-6-astra", "gpt-6.2-astra"]
}"#;
    std::fs::write(&pref_path, mixed_prefs).unwrap();

    let (app, controller, storage) =
        setup_test_app_with_controller_at(storage_root.path().to_path_buf()).await;
    controller
        .read()
        .set_model_preferences_path_override(Some(pref_path));

    let (pref_status, pref_payload) = get_json(app.clone(), "/api/model-preferences").await;
    assert_eq!(pref_status, StatusCode::OK);
    assert_eq!(pref_payload["source"]["kind"], "file");

    let lineup = pref_payload["defaultLineup"]
        .as_array()
        .expect("defaultLineup must be an array");
    assert!(lineup.len() >= 3, "expected at least P1..P3 in {lineup:?}");

    let workers_payload: Vec<Value> = lineup[..3]
        .iter()
        .map(|slot| {
            json!({
                "cli": slot["cli"],
                "model": slot["model"],
                "flags": slot["flags"],
            })
        })
        .collect();

    let (create_status, created) = post_json(
        app.clone(),
        "/api/sessions",
        json!({
            "project_path": project.path().to_string_lossy(),
            "mode": "hive",
            "objective": "Mixed-lineup P1..P3 HTTP parity test",
            "workers": workers_payload,
            "with_evaluator": false,
            "smoke_test": true,
        }),
    )
    .await;
    assert_eq!(
        create_status,
        StatusCode::CREATED,
        "session creation failed: {created}"
    );
    let session_id = created["session_id"].as_str().unwrap().to_string();

    let (detail_status, detail) =
        get_json(app.clone(), &format!("/api/sessions/{session_id}")).await;
    assert_eq!(detail_status, StatusCode::OK);
    assert_eq!(detail["model_preferences_snapshot"]["source"]["kind"], "file");
    assert!(detail["model_preferences_snapshot"]["snapshotAt"].is_string());

    let graph = TaskGraph::new(
        vec![
            WorkNode::new(
                "T1",
                NodeKind::Task,
                "Slot P1 task",
                NodeContract::default(),
                BindingRef::Role("P1".to_string()),
                NodeStatus::Pending,
            ),
            WorkNode::new(
                "T2",
                NodeKind::Task,
                "Slot P2 task",
                NodeContract::default(),
                BindingRef::Role("P2".to_string()),
                NodeStatus::Pending,
            ),
            WorkNode::new(
                "T3",
                NodeKind::Task,
                "Slot P3 task",
                NodeContract::default(),
                BindingRef::Role("P3".to_string()),
                NodeStatus::Pending,
            ),
        ],
        Vec::new(),
    );
    StateManager::new(storage.session_dir(&session_id))
        .write_work_graph(&graph)
        .unwrap();

    let expected = [
        ("T1", "antigravity", "gemini-4-neon-high", false),
        ("T2", "antigravity", "gemini-pro-orchestrator", false),
        ("T3", "codex", "gpt-6.2-sol", true),
    ];

    for (task_id, expected_cli, expected_model, expect_high_effort_flag) in expected {
        let (spawn_status, spawned) = post_json(
            app.clone(),
            &format!("/api/sessions/{session_id}/workers"),
            json!({
                "role_type": "backend",
                "task_id": task_id,
                "initial_task": format!("Execute {task_id}"),
            }),
        )
        .await;
        assert_eq!(
            spawn_status,
            StatusCode::CREATED,
            "spawn for {task_id} failed: {spawned}"
        );
        let worker_id = spawned["worker_id"].as_str().unwrap();

        let session = controller.read().get_session(&session_id).unwrap();
        let worker = session
            .agents
            .iter()
            .find(|agent| agent.id == worker_id)
            .expect("spawned worker must exist in session");
        assert_eq!(worker.config.cli, expected_cli, "{task_id} cli mismatch");
        assert_eq!(
            worker.config.model.as_deref(),
            Some(expected_model),
            "{task_id} model mismatch"
        );
        if expect_high_effort_flag {
            assert!(
                worker
                    .config
                    .flags
                    .iter()
                    .any(|flag| flag.contains("model_reasoning_effort=\"high\"")),
                "{task_id} expected high effort flag, got {:?}",
                worker.config.flags
            );
        } else {
            assert!(
                worker.config.flags.is_empty(),
                "{task_id} expected empty flags, got {:?}",
                worker.config.flags
            );
        }
    }
}
