use crate::coordination::InjectionManager;
use crate::coordination::{PeerMessageRecord, StateManager};
use crate::domain::WorkspaceStrategy;
use crate::events::EventBus;
use crate::http::routes::create_router;
use crate::http::state::AppState;
use crate::orchestrator::work_graph::{
    BindingRef, NodeContract, NodeKind, NodeStatus, TaskGraph, WorkNode,
};
use crate::pty::PtyManager;
use crate::pty::{AgentConfig, AgentRole, AgentStatus};
use crate::session::{
    AgentInfo, AuthStrategy, Session, SessionController, SessionState, SessionType,
    DEFAULT_MAX_QA_ITERATIONS,
};
use crate::storage::{
    ConversationMessage, PersistedSession, QaInconclusiveCheckpoint, SessionStorage, SessionTypeInfo,
};
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use parking_lot::RwLock;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tower::ServiceExt;

static KNOWLEDGE_ENV_LOCK: Mutex<()> = Mutex::new(());

struct ScopedEnvironmentVariable {
    key: &'static str,
    previous: Option<OsString>,
}

impl ScopedEnvironmentVariable {
    fn set(key: &'static str, value: impl AsRef<OsStr>) -> Self {
        let previous = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, previous }
    }
}

impl Drop for ScopedEnvironmentVariable {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.as_ref() {
            std::env::set_var(self.key, previous);
        } else {
            std::env::remove_var(self.key);
        }
    }
}

/// Helper to get the default max_qa_iterations for test fixtures
pub(super) fn test_default_max_qa_iterations() -> u8 {
    DEFAULT_MAX_QA_ITERATIONS
}

/// Prefix of the per-process temp root every isolated test store lives under (#288).
const TEST_STORAGE_PREFIX: &str = "hive-manager-tests-";

static TEST_STORAGE_ROOT: std::sync::OnceLock<TempDir> = std::sync::OnceLock::new();

/// Remove roots left behind by earlier test processes. A `TempDir` held in a static is
/// never dropped, so each run leaks one root; sweeping stale ones on the next run keeps
/// the operator's temp directory bounded.
fn sweep_stale_test_storage_roots() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(60 * 60);
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(TEST_STORAGE_PREFIX) {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .map(|modified| modified < cutoff)
            .unwrap_or(false);
        if stale {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn test_storage_root() -> &'static std::path::Path {
    TEST_STORAGE_ROOT
        .get_or_init(|| {
            sweep_stale_test_storage_roots();
            tempfile::Builder::new()
                .prefix(TEST_STORAGE_PREFIX)
                .tempdir()
                .expect("temp root for isolated test storage")
        })
        .path()
}

/// A fresh storage base directory for one test app (#288).
///
/// Before this existed every helper below called the production constructor, which
/// resolves to the operator's real `%APPDATA%\hive-manager`, so every local `cargo test`
/// left thousands of fixture sessions in the running app. The production constructor now
/// refuses to construct under `cfg(test)`; this is the only sanctioned base for test
/// storage.
pub(super) fn isolated_storage_base() -> std::path::PathBuf {
    let base = test_storage_root().join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&base).expect("create isolated storage base");
    base
}

/// #288 guard: the production constructor must be unreachable from the test binary.
#[test]
fn session_storage_new_is_disabled_under_cfg_test() {
    let error = SessionStorage::new().err().expect("new() must refuse under cfg(test)");
    assert!(error.to_string().contains("#288"), "unexpected error: {error}");
}

async fn setup_test_app() -> axum::Router {
    let base_dir = isolated_storage_base();
    let storage = Arc::new(SessionStorage::new_with_base(base_dir.clone()).unwrap());
    let config = Arc::new(tokio::sync::RwLock::new(storage.load_config().unwrap()));
    let pty_manager = Arc::new(RwLock::new(PtyManager::new()));
    let session_controller = Arc::new(RwLock::new(SessionController::new(pty_manager.clone())));
    session_controller.write().set_storage(storage.clone());
    let injection_manager = Arc::new(RwLock::new(InjectionManager::new(
        pty_manager.clone(),
        SessionStorage::new_with_base(base_dir).unwrap(),
    )));
    let event_bus = EventBus::new(storage.base_dir().clone());
    let app_state_db = Arc::new(crate::storage::ApplicationStateDb::open_in_memory().unwrap());
    let queue_repo = Arc::new(crate::storage::QueueRepo::new(app_state_db.clone()));
    queue_repo.ensure_schema().unwrap();
    let queue_manager = Arc::new(crate::coordination::QueueManager::new(
        queue_repo,
        event_bus.clone(),
    ));
    let state = Arc::new(AppState::new(
        config,
        pty_manager,
        session_controller,
        injection_manager,
        storage,
        event_bus,
        app_state_db,
        queue_manager,
        None,
    ));
    state.set_registry(Arc::new(crate::actions::build_registry()));

    create_router(state)
}

async fn setup_test_state() -> Arc<AppState> {
    let base_dir = isolated_storage_base();
    let storage = Arc::new(SessionStorage::new_with_base(base_dir.clone()).unwrap());
    let config = Arc::new(tokio::sync::RwLock::new(storage.load_config().unwrap()));
    let pty_manager = Arc::new(RwLock::new(PtyManager::new()));
    let session_controller = Arc::new(RwLock::new(SessionController::new(pty_manager.clone())));
    session_controller.write().set_storage(storage.clone());
    let injection_manager = Arc::new(RwLock::new(InjectionManager::new(
        pty_manager.clone(),
        SessionStorage::new_with_base(base_dir).unwrap(),
    )));
    let event_bus = EventBus::new(storage.base_dir().clone());
    let app_state_db = Arc::new(crate::storage::ApplicationStateDb::open_in_memory().unwrap());
    let queue_repo = Arc::new(crate::storage::QueueRepo::new(app_state_db.clone()));
    queue_repo.ensure_schema().unwrap();
    let queue_manager = Arc::new(crate::coordination::QueueManager::new(
        queue_repo,
        event_bus.clone(),
    ));
    let state = Arc::new(AppState::new(
        config,
        pty_manager,
        session_controller,
        injection_manager,
        storage,
        event_bus,
        app_state_db,
        queue_manager,
        None,
    ));
    state.set_registry(Arc::new(crate::actions::build_registry()));
    state
}

/// Setup test app with a specific storage base dir (hermetic). Returns router, controller, and the storage.
pub(super) async fn setup_test_app_with_controller_at(
    base_dir: std::path::PathBuf,
) -> (
    axum::Router,
    Arc<RwLock<SessionController>>,
    Arc<SessionStorage>,
) {
    let storage = Arc::new(SessionStorage::new_with_base(base_dir.clone()).unwrap());
    let config = Arc::new(tokio::sync::RwLock::new(storage.load_config().unwrap()));
    let pty_manager = Arc::new(RwLock::new(PtyManager::new()));
    let session_controller = Arc::new(RwLock::new(SessionController::new(pty_manager.clone())));
    session_controller.write().set_storage(storage.clone());
    let injection_manager = Arc::new(RwLock::new(InjectionManager::new(
        pty_manager.clone(),
        SessionStorage::new_with_base(base_dir).unwrap(),
    )));
    let event_bus = EventBus::new(storage.base_dir().clone());
    let app_state_db =
        Arc::new(crate::storage::ApplicationStateDb::open(storage.base_dir()).unwrap());
    let queue_repo = Arc::new(crate::storage::QueueRepo::new(app_state_db.clone()));
    queue_repo.ensure_schema().unwrap();
    let queue_manager = Arc::new(crate::coordination::QueueManager::new(
        queue_repo,
        event_bus.clone(),
    ));
    let state = Arc::new(AppState::new(
        config,
        pty_manager,
        session_controller.clone(),
        injection_manager,
        storage.clone(),
        event_bus,
        app_state_db,
        queue_manager,
        None,
    ));
    state.set_registry(Arc::new(crate::actions::build_registry()));

    (create_router(state), session_controller, storage)
}

/// Like [`setup_test_app_with_controller_at`] but also hands back the `AppState`,
/// so a test can reach the PTY manager and the durable queue directly (e.g. to
/// register a live PTY, or to seed a leaked queue row).
pub(super) async fn setup_test_app_full(
    base_dir: std::path::PathBuf,
) -> (
    axum::Router,
    Arc<RwLock<SessionController>>,
    Arc<SessionStorage>,
    Arc<AppState>,
) {
    let storage = Arc::new(SessionStorage::new_with_base(base_dir.clone()).unwrap());
    let config = Arc::new(tokio::sync::RwLock::new(storage.load_config().unwrap()));
    let pty_manager = Arc::new(RwLock::new(PtyManager::new()));
    let session_controller = Arc::new(RwLock::new(SessionController::new(pty_manager.clone())));
    session_controller.write().set_storage(storage.clone());
    let injection_manager = Arc::new(RwLock::new(InjectionManager::new(
        pty_manager.clone(),
        SessionStorage::new_with_base(base_dir).unwrap(),
    )));
    let event_bus = EventBus::new(storage.base_dir().clone());
    let app_state_db =
        Arc::new(crate::storage::ApplicationStateDb::open(storage.base_dir()).unwrap());
    let queue_repo = Arc::new(crate::storage::QueueRepo::new(app_state_db.clone()));
    queue_repo.ensure_schema().unwrap();
    let queue_manager = Arc::new(crate::coordination::QueueManager::new(
        queue_repo,
        event_bus.clone(),
    ));
    let state = Arc::new(AppState::new(
        config,
        pty_manager,
        session_controller.clone(),
        injection_manager,
        storage.clone(),
        event_bus,
        app_state_db,
        queue_manager,
        None,
    ));
    state.set_registry(Arc::new(crate::actions::build_registry()));

    (
        create_router(state.clone()),
        session_controller,
        storage,
        state,
    )
}

/// Register a live stub PTY for `agent_id` so code gated on PTY liveness is
/// reachable from tests.
pub(super) fn register_live_pty(state: &AppState, agent_id: &str, role: AgentRole) {
    state
        .pty_manager
        .write()
        .create_session(agent_id.to_string(), role, "cmd", &[], None, 80, 24)
        .expect("stub PTY creation should succeed");
}

async fn setup_isolated_test_app_with_controller() -> (
    TempDir,
    axum::Router,
    Arc<RwLock<SessionController>>,
    Arc<SessionStorage>,
) {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, storage) =
        setup_test_app_with_controller_at(storage_dir.path().to_path_buf()).await;
    (storage_dir, app, controller, storage)
}

/// Setup an isolated test app whose persisted `config.json` already carries operator settings.
///
/// `AppState.config` is a snapshot taken once, when the router is constructed, so a test that needs
/// the HTTP handlers to *observe* a config value must write that value before construction —
/// saving it afterwards has no effect on the running app. The shared setup helpers are deliberately
/// left alone (many tests depend on their default config); this variant seeds the storage base dir
/// first and then delegates to the existing `setup_test_app_with_controller_at` seam.
async fn setup_isolated_test_app_with_config(
    seed_config: impl FnOnce(&mut crate::storage::AppConfig),
) -> (TempDir, axum::Router) {
    let storage_dir = TempDir::new().unwrap();
    let seed_storage = SessionStorage::new_with_base(storage_dir.path().to_path_buf()).unwrap();
    let mut config = seed_storage.load_config().unwrap();
    seed_config(&mut config);
    seed_storage.save_config(&config).unwrap();

    let (app, _controller, _storage) =
        setup_test_app_with_controller_at(storage_dir.path().to_path_buf()).await;
    (storage_dir, app)
}

/// Setup test app and return both the router and session controller for inserting test sessions
async fn setup_test_app_with_controller() -> (axum::Router, Arc<RwLock<SessionController>>) {
    let base_dir = isolated_storage_base();
    let storage = Arc::new(SessionStorage::new_with_base(base_dir.clone()).unwrap());
    let config = Arc::new(tokio::sync::RwLock::new(storage.load_config().unwrap()));
    let pty_manager = Arc::new(RwLock::new(PtyManager::new()));
    let session_controller = Arc::new(RwLock::new(SessionController::new(pty_manager.clone())));
    session_controller.write().set_storage(storage.clone());
    let injection_manager = Arc::new(RwLock::new(InjectionManager::new(
        pty_manager.clone(),
        SessionStorage::new_with_base(base_dir).unwrap(),
    )));
    let event_bus = EventBus::new(storage.base_dir().clone());
    let app_state_db = Arc::new(crate::storage::ApplicationStateDb::open_in_memory().unwrap());
    let queue_repo = Arc::new(crate::storage::QueueRepo::new(app_state_db.clone()));
    queue_repo.ensure_schema().unwrap();
    let queue_manager = Arc::new(crate::coordination::QueueManager::new(
        queue_repo,
        event_bus.clone(),
    ));
    let state = Arc::new(AppState::new(
        config,
        pty_manager,
        session_controller.clone(),
        injection_manager,
        storage,
        event_bus,
        app_state_db,
        queue_manager,
        None,
    ));
    state.set_registry(Arc::new(crate::actions::build_registry()));

    (create_router(state), session_controller)
}

fn run_git_for_test(repo_path: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(repo_path)
        .status()
        .expect("run git command");
    assert!(status.success(), "git {:?} should succeed", args);
}

fn init_git_repo_for_launch_fixture(repo_path: &Path) {
    run_git_for_test(repo_path, &["init", "-q"]);
    run_git_for_test(repo_path, &["config", "user.email", "hive@example.com"]);
    run_git_for_test(repo_path, &["config", "user.name", "Hive Test"]);
    std::fs::write(repo_path.join("README.md"), "launch fixture\n").expect("write fixture file");
    run_git_for_test(repo_path, &["add", "README.md"]);
    run_git_for_test(repo_path, &["commit", "-q", "-m", "initial commit"]);
}

pub(super) fn make_test_session(id: &str, project_path: &str) -> Session {
    let now = chrono::Utc::now();
    Session {
        id: id.to_string(),
        name: None,
        color: None,
        session_type: SessionType::Hive { worker_count: 1 },
        project_path: PathBuf::from(project_path),
        state: SessionState::Running,
        created_at: now,
        last_activity_at: now,
        agents: vec![],
        default_cli: "claude".to_string(),
        default_model: Some("opus".to_string()),
        default_principal_cli: None,
        default_principal_model: None,
        default_principal_flags: Vec::new(),
        execution_policy: crate::domain::HiveExecutionPolicy::default(),
        qa_workers: Vec::new(),
        max_qa_iterations: test_default_max_qa_iterations(),
        qa_timeout_secs: 300,
        qa_inconclusive_at: None,
        auth_strategy: AuthStrategy::default(),
        worktree_path: None,
        worktree_branch: None,
        no_git: false,
        agent_resume_report: Vec::new(),
        resume_report: None,
    }
}

pub(super) fn make_test_session_with_agents(id: &str, project_path: &str, agent_ids: &[&str]) -> Session {
    let agents: Vec<AgentInfo> = agent_ids
        .iter()
        .enumerate()
        .map(|(i, aid)| AgentInfo {
            work_state: None,
            transcript_spawned_at: None,
            provider_session_id: None,
            transcript_session_id: None,
            id: (*aid).to_string(),
            role: AgentRole::Worker {
                index: (i + 1) as u8,
                parent: None,
            },
            status: AgentStatus::Running,
            config: AgentConfig::default(),
            parent_id: None,
            role_definition_id: None,
            role_definition_version: None,
            commit_sha: None,
            base_commit_sha: None,
        })
        .collect();
    let now = chrono::Utc::now();
    Session {
        id: id.to_string(),
        name: None,
        color: None,
        session_type: SessionType::Hive { worker_count: 1 },
        project_path: PathBuf::from(project_path),
        state: SessionState::Running,
        created_at: now,
        last_activity_at: now,
        agents,
        default_cli: "claude".to_string(),
        default_model: Some("opus".to_string()),
        default_principal_cli: None,
        default_principal_model: None,
        default_principal_flags: Vec::new(),
        execution_policy: crate::domain::HiveExecutionPolicy::default(),
        qa_workers: Vec::new(),
        max_qa_iterations: test_default_max_qa_iterations(),
        qa_timeout_secs: 300,
        qa_inconclusive_at: None,
        auth_strategy: AuthStrategy::default(),
        worktree_path: None,
        worktree_branch: None,
        no_git: false,
        agent_resume_report: Vec::new(),
        resume_report: None,
    }
}

fn make_test_agent(id: &str, role: AgentRole) -> AgentInfo {
    AgentInfo {
        work_state: None,
        transcript_spawned_at: None,
        provider_session_id: None,
        transcript_session_id: None,
        id: id.to_string(),
        role,
        status: AgentStatus::Running,
        config: AgentConfig::default(),
        parent_id: None,
        role_definition_id: None,
        role_definition_version: None,
        commit_sha: None,
        base_commit_sha: None,
    }
}

fn make_quiet_test_session(id: &str, project_path: &str, agents: Vec<AgentInfo>) -> Session {
    let quiet_since = chrono::Utc::now() - chrono::Duration::minutes(11);
    let mut session = make_test_session(id, project_path);
    session.created_at = quiet_since - chrono::Duration::minutes(1);
    session.last_activity_at = quiet_since;
    session.agents = agents;
    session
}

fn make_test_session_for_completion(
    id: &str,
    project_path: &str,
    state: SessionState,
    last_activity_at: chrono::DateTime<chrono::Utc>,
    with_evaluator: bool,
) -> Session {
    let mut session = make_test_session(id, project_path);
    session.state = state;
    session.last_activity_at = last_activity_at;
    session.created_at = last_activity_at - chrono::Duration::minutes(1);
    if with_evaluator {
        session.agents.push(AgentInfo {
            work_state: None,
            transcript_spawned_at: None,
            provider_session_id: None,
            transcript_session_id: None,
            id: format!("{id}-evaluator"),
            role: AgentRole::Evaluator,
            status: AgentStatus::Completed,
            config: AgentConfig::default(),
            parent_id: None,
            role_definition_id: None,
            role_definition_version: None,
            commit_sha: None,
            base_commit_sha: None,
        });
    } else {
        session.session_type = SessionType::Fusion {
            variants: vec!["variant-a".to_string()],
        };
    }
    session
}

fn heartbeat_fixture_token(controller: &Arc<RwLock<SessionController>>, session_id: &str, agent_id: &str) -> String {
    controller.read().heartbeat_token_for_test(session_id, agent_id)
}

async fn post_test_heartbeat(
    app: &axum::Router,
    controller: &Arc<RwLock<SessionController>>,
    session_id: &str,
    agent_id: &str,
    status: &str,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{session_id}/heartbeat"))
                .header("X-Hive-Agent-Token", heartbeat_fixture_token(controller, session_id, agent_id))
                .header("Content-Type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "agent_id": agent_id,
                        "status": status,
                        "summary": format!("test {status} heartbeat")
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn post_test_completion(
    app: &axum::Router,
    session_id: &str,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{session_id}/complete"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}


async fn assert_hive_completion_accepted(
    response: axum::response::Response,
    controller: &Arc<RwLock<SessionController>>,
    session_id: &str,
) {
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["completion_pending"], true);

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !controller.read().get_session(session_id)
            .is_some_and(|session| matches!(session.state, SessionState::Completed))
        {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
    }).await.expect("the accepted Hive completion must finish");
}

#[tokio::test]
async fn test_health_check() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_cors_allows_app_and_non_browser_origins_but_rejects_other_pages() {
    let app = setup_test_app().await;

    let no_origin_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_origin_response.status(), StatusCode::OK);

    let allowed_origin_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .header("origin", "tauri://localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(allowed_origin_response.status(), StatusCode::OK);
    assert_eq!(
        allowed_origin_response
            .headers()
            .get("access-control-allow-origin")
            .and_then(|value| value.to_str().ok()),
        Some("tauri://localhost")
    );

    let dev_origin_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .header("origin", "http://localhost:1420")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dev_origin_response.status(), StatusCode::OK);

    let disallowed_origin_response = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .header("origin", "https://untrusted.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(disallowed_origin_response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn test_cli_health_lists_every_supported_cli_with_stable_schema() {
    let response = setup_test_app()
        .await
        .oneshot(
            Request::builder()
                .uri("/api/cli-health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let clis = json["clis"].as_array().expect("clis should be an array");
    assert_eq!(clis.len(), crate::adapters::VALID_CLIS.len());

    for expected_cli in crate::adapters::VALID_CLIS {
        let health = clis
            .iter()
            .find(|health| health["cli"] == *expected_cli)
            .unwrap_or_else(|| panic!("missing CLI health entry for {expected_cli}"));
        assert!(health["resolved"].is_boolean());
        assert!(health["binPath"].is_null() || health["binPath"].is_string());
        assert!(matches!(
            health["loggedIn"].as_str(),
            Some("yes" | "no" | "unknown")
        ));
        assert!(health["detail"].is_string());
        assert!(health["staleHint"].is_boolean());
    }
}

#[tokio::test]
async fn test_preset_catalogue_returns_all_entries_with_matching_expansions() {
    let response = setup_test_app()
        .await
        .oneshot(
            Request::builder()
                .uri("/api/preset-catalogue")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let presets = json["presets"]
        .as_array()
        .expect("presets should be an array");
    assert_eq!(presets.len(), 115);

    for preset in presets {
        let provider = preset["provider"]
            .as_str()
            .expect("provider should be a string");
        assert!(crate::adapters::is_valid_cli(provider), "unsupported catalogue provider {provider}");
        let id = preset["id"].as_str().expect("id should be a string");
        let expansion = crate::cli::tier_ladder::expand_preset(provider, id)
            .unwrap_or_else(|| panic!("endpoint returned unknown preset {provider}/{id}"));
        assert_eq!(preset["model"], expansion.resolved.model);
        assert_eq!(preset["flags"], serde_json::json!(expansion.resolved.flags));
        assert!(preset["label"]
            .as_str()
            .is_some_and(|label| !label.is_empty()));
        assert!(preset.get("cost_rank").is_none());
        assert!(preset.get("costRank").is_none());
    }
}

async fn setup_session_files_fixture(
    session_id: &str,
) -> (
    TempDir,
    TempDir,
    axum::Router,
    Arc<SessionStorage>,
    PathBuf,
) {
    let (storage_dir, app, controller, storage) =
        setup_isolated_test_app_with_controller().await;
    let project_dir = TempDir::new().unwrap();
    let session_root = project_dir
        .path()
        .join(".hive-manager")
        .join(session_id);
    std::fs::create_dir_all(&session_root).unwrap();
    controller.read().insert_test_session(make_test_session(
        session_id,
        project_dir.path().to_string_lossy().as_ref(),
    ));
    (storage_dir, project_dir, app, storage, session_root)
}

#[cfg(unix)]
fn create_file_symlink_for_test(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn create_file_symlink_for_test(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

#[tokio::test]
async fn test_session_files_prefers_project_side_root_and_reads_text() {
    let session_id = "session-files-happy";
    let (_storage_dir, _project_dir, app, storage, session_root) =
        setup_session_files_fixture(session_id).await;
    std::fs::create_dir_all(session_root.join("tasks")).unwrap();
    std::fs::write(session_root.join("plan.md"), "# Project-side plan\n").unwrap();
    std::fs::write(
        session_root.join("tasks").join("worker-1-task.md"),
        "## Status: ACTIVE\n",
    )
    .unwrap();

    let fallback = storage.session_dir(session_id);
    std::fs::create_dir_all(&fallback).unwrap();
    std::fs::write(fallback.join("fallback-only.md"), "wrong root\n").unwrap();

    let list_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{session_id}/files"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(list_response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let paths = json["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(paths.contains(&"plan.md"));
    assert!(paths.contains(&"tasks"));
    assert!(paths.contains(&"tasks/worker-1-task.md"));
    assert!(!paths.contains(&"fallback-only.md"));

    let content_response = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/sessions/{session_id}/files/content?path=plan.md"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(content_response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(content_response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["path"], "plan.md");
    assert_eq!(json["content"], "# Project-side plan\n");
}

#[tokio::test]
async fn test_session_files_listing_skips_dangling_and_escaping_symlinks() {
    let session_id = "session-files-list-symlinks";
    let (_storage_dir, project_dir, app, _storage, session_root) =
        setup_session_files_fixture(session_id).await;
    std::fs::write(session_root.join("good.txt"), "safe\n").unwrap();

    let outside = project_dir.path().join("outside-secret.txt");
    std::fs::write(&outside, "secret\n").unwrap();
    for (target, link_name) in [
        (project_dir.path().join("missing.txt"), "dangling.txt"),
        (outside.clone(), "escape.txt"),
    ] {
        if let Err(error) = create_file_symlink_for_test(&target, &session_root.join(link_name)) {
            #[cfg(windows)]
            if error.kind() == std::io::ErrorKind::PermissionDenied {
                return;
            }
            panic!("failed to create symlink fixture: {error}");
        }
    }

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{session_id}/files"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let serialized = String::from_utf8(body.to_vec()).unwrap();
    let json: serde_json::Value = serde_json::from_str(&serialized).unwrap();
    let paths = json["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(paths.contains(&"good.txt"));
    assert!(!paths.contains(&"dangling.txt"));
    assert!(!paths.contains(&"escape.txt"));
    assert!(!serialized.contains("outside-secret.txt"));
    assert!(paths.iter().all(|path| !Path::new(path).is_absolute()));
}

#[tokio::test]
async fn test_session_files_rejects_path_traversal() {
    let session_id = "session-files-traversal";
    let (_storage_dir, project_dir, app, _storage, _session_root) =
        setup_session_files_fixture(session_id).await;
    std::fs::write(project_dir.path().join("outside.txt"), "secret\n").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/sessions/{session_id}/files/content?path=..%2F..%2Foutside.txt"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_session_files_rejects_symlink_escape() {
    let session_id = "session-files-symlink";
    let (_storage_dir, project_dir, app, _storage, session_root) =
        setup_session_files_fixture(session_id).await;
    let outside = project_dir.path().join("outside.txt");
    std::fs::write(&outside, "secret\n").unwrap();
    let link = session_root.join("escape.txt");
    if let Err(error) = create_file_symlink_for_test(&outside, &link) {
        #[cfg(windows)]
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            return;
        }
        panic!("failed to create symlink fixture: {error}");
    }

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/sessions/{session_id}/files/content?path=escape.txt"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_session_files_rejects_files_over_size_cap() {
    let session_id = "session-files-large";
    let (_storage_dir, _project_dir, app, _storage, session_root) =
        setup_session_files_fixture(session_id).await;
    std::fs::write(session_root.join("large.txt"), vec![b'a'; 500 * 1024 + 1]).unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/sessions/{session_id}/files/content?path=large.txt"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn test_session_files_rejects_binary_content() {
    let session_id = "session-files-binary";
    let (_storage_dir, _project_dir, app, _storage, session_root) =
        setup_session_files_fixture(session_id).await;
    std::fs::write(session_root.join("binary.dat"), b"header\0payload").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/sessions/{session_id}/files/content?path=binary.dat"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn test_list_sessions_empty() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_get_nonexistent_session() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/nonexistent")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_patch_session_updates_name_and_color() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-patch-session");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-patch",
        temp_dir.to_str().unwrap(),
    ));

    let body = serde_json::json!({
        "name": "Alpha Session",
        "color": "#7aa2f7"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/sessions/session-patch")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(
        response_json.get("name").unwrap().as_str().unwrap(),
        "Alpha Session"
    );
    assert_eq!(
        response_json.get("color").unwrap().as_str().unwrap(),
        "#7aa2f7"
    );

    let session = controller.read().get_session("session-patch").unwrap();
    assert_eq!(session.name.as_deref(), Some("Alpha Session"));
    assert_eq!(session.color.as_deref(), Some("#7aa2f7"));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_patch_session_omitted_field_preserves_existing_value() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-patch-preserve-color");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(Session {
        id: "session-preserve".to_string(),
        name: Some("Original".to_string()),
        color: Some("#7aa2f7".to_string()),
        session_type: SessionType::Hive { worker_count: 1 },
        project_path: temp_dir.clone(),
        state: SessionState::Running,
        created_at: chrono::Utc::now(),
        last_activity_at: chrono::Utc::now(),
        agents: vec![],
        default_cli: "claude".to_string(),
        default_model: Some("opus".to_string()),
        default_principal_cli: None,
        default_principal_model: None,
        default_principal_flags: Vec::new(),
        execution_policy: crate::domain::HiveExecutionPolicy::default(),
        qa_workers: Vec::new(),
        max_qa_iterations: test_default_max_qa_iterations(),
        qa_timeout_secs: 300,
        qa_inconclusive_at: None,
        auth_strategy: AuthStrategy::default(),
        worktree_path: None,
        worktree_branch: None,
        no_git: false,
        agent_resume_report: Vec::new(),
        resume_report: None,
    });

    let body = serde_json::json!({
        "name": "Renamed"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/sessions/session-preserve")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let session = controller.read().get_session("session-preserve").unwrap();
    assert_eq!(session.name.as_deref(), Some("Renamed"));
    assert_eq!(session.color.as_deref(), Some("#7aa2f7"));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_patch_session_null_clears_field() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-patch-clear-color");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(Session {
        id: "session-clear".to_string(),
        name: Some("Original".to_string()),
        color: Some("#7aa2f7".to_string()),
        session_type: SessionType::Hive { worker_count: 1 },
        project_path: temp_dir.clone(),
        state: SessionState::Running,
        created_at: chrono::Utc::now(),
        last_activity_at: chrono::Utc::now(),
        agents: vec![],
        default_cli: "claude".to_string(),
        default_model: Some("opus".to_string()),
        default_principal_cli: None,
        default_principal_model: None,
        default_principal_flags: Vec::new(),
        execution_policy: crate::domain::HiveExecutionPolicy::default(),
        qa_workers: Vec::new(),
        max_qa_iterations: test_default_max_qa_iterations(),
        qa_timeout_secs: 300,
        qa_inconclusive_at: None,
        auth_strategy: AuthStrategy::default(),
        worktree_path: None,
        worktree_branch: None,
        no_git: false,
        agent_resume_report: Vec::new(),
        resume_report: None,
    });

    let body = serde_json::json!({
        "color": null
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/sessions/session-clear")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let session = controller.read().get_session("session-clear").unwrap();
    assert_eq!(session.name.as_deref(), Some("Original"));
    assert_eq!(session.color, None);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_patch_session_rejects_invalid_color() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-patch-invalid-color");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-patch-color",
        temp_dir.to_str().unwrap(),
    ));

    let body = serde_json::json!({
        "name": "Alpha Session",
        "color": "not-a-color"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/sessions/session-patch-color")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_patch_session_rejects_whitespace_name() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-patch-whitespace-name");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-patch-whitespace",
        temp_dir.to_str().unwrap(),
    ));

    let body = serde_json::json!({
        "name": "   ",
        "color": "#7aa2f7"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/sessions/session-patch-whitespace")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_patch_session_rejects_invalid_name() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-patch-invalid-name");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-patch-name",
        temp_dir.to_str().unwrap(),
    ));

    let body = serde_json::json!({
        "name": "../escape",
        "color": "#7aa2f7"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/sessions/session-patch-name")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_patch_session_updates_persisted_session_not_loaded_in_memory() {
    let (app, _controller, storage) =
        setup_test_app_with_controller_at(isolated_storage_base()).await;
    let session_id = format!("persisted-patch-{}", uuid::Uuid::new_v4());
    let session_dir = storage.session_dir(&session_id);
    let _ = std::fs::remove_dir_all(&session_dir);

    let persisted = PersistedSession {
        id: session_id.clone(),
        name: Some("Stored".to_string()),
        color: Some("#7aa2f7".to_string()),
        session_type: SessionTypeInfo::Hive { worker_count: 1 },
        project_path: std::env::temp_dir()
            .join("hive-test-persisted-update")
            .to_string_lossy()
            .to_string(),
        created_at: chrono::Utc::now(),
        last_activity_at: None,
        agents: vec![],
        state: "Completed".to_string(),
        default_cli: "claude".to_string(),
        default_model: Some("opus".to_string()),
        default_principal_cli: None,
        default_principal_model: None,
        default_principal_flags: Vec::new(),
        execution_policy: crate::domain::HiveExecutionPolicy::default(),
        qa_workers: Vec::new(),
        max_qa_iterations: test_default_max_qa_iterations(),
        qa_timeout_secs: 300,
        qa_inconclusive_at: None,
        auth_strategy: String::new(),
        worktree_path: None,
        worktree_branch: None,
        no_git: false,
    };
    storage.save_session(&persisted).unwrap();

    let body = serde_json::json!({
        "name": "Persisted Rename"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/sessions/{}", session_id))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let updated = storage.load_session(&session_id).unwrap();
    assert_eq!(updated.name.as_deref(), Some("Persisted Rename"));
    assert_eq!(updated.color.as_deref(), Some("#7aa2f7"));

    let _ = std::fs::remove_dir_all(storage.session_dir(&session_id));
}

// --- Knowledge graph endpoint tests ---

fn write_knowledge_fixture(root: &Path, relative: &str, contents: impl AsRef<[u8]>) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

#[tokio::test]
async fn test_knowledge_endpoints_enforce_allowlist_edges_and_id_preview() {
    let _environment_lock = KNOWLEDGE_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let wiki = TempDir::new().unwrap();
    let project = TempDir::new().unwrap();
    let _wiki_root = ScopedEnvironmentVariable::set("HIVE_WIKI_ROOT", wiki.path());

    write_knowledge_fixture(
        wiki.path(),
        "patterns/source.md",
        r#"---
title: Public Source
last_updated: 2026-07-18
cross_refs:
  - wiki/practices/cross.md
  - agents/dossier.md
---
# Source body
[[Wiki Target]]
-> global: patterns/global.md
-> related: [[Body Related]] (typed annotation)
<- from: research/from.md
"#,
    );
    write_knowledge_fixture(wiki.path(), "practices/cross.md", "# Cross\n");
    write_knowledge_fixture(
        wiki.path(),
        "practices/wiki-target.md",
        "---\ntitle: Wiki Target\n---\n# Wiki target\n",
    );
    write_knowledge_fixture(wiki.path(), "patterns/global.md", "# Global\n");
    write_knowledge_fixture(
        wiki.path(),
        "practices/body-related.md",
        "---\ntitle: Body Related\n---\n# Related\n",
    );
    write_knowledge_fixture(wiki.path(), "research/from.md", "# From\n");
    // `agents/` used to be excluded by a compiled-in folder enum. The folder set is now discovered
    // from the wiki root, so this page is part of the operator's memory system like any other —
    // and the `agents/private-dossier.md` cross-ref above must now resolve to a real edge.
    write_knowledge_fixture(
        wiki.path(),
        "agents/dossier.md",
        "---\ntitle: Agent Dossier\n---\n# Dossier body\n",
    );
    // Root-level markdown sits in no folder and was unreachable by construction; it now arrives
    // under the synthetic `root` prefix.
    write_knowledge_fixture(wiki.path(), "index.md", "# Wiki Index\n");
    // Previously hidden by `is_forbidden_name`.
    write_knowledge_fixture(wiki.path(), "patterns/log.md", "# Patterns Log\n");
    write_knowledge_fixture(
        wiki.path(),
        "patterns/oversized.md",
        vec![b'x'; 1024 * 1024 + 1],
    );
    write_knowledge_fixture(
        project.path(),
        ".ai-docs/project-dna.md",
        "---\ntitle: Project DNA\n---\n# Local knowledge\n",
    );
    write_knowledge_fixture(
        project.path(),
        ".ai-docs/architecture.md",
        "# Not an allow-listed project file\n",
    );

    let (_storage_dir, app, controller, _storage) =
        setup_isolated_test_app_with_controller().await;
    controller
        .read()
        .insert_test_session(make_test_session_with_agents(
            "session-knowledge",
            project.path().to_str().unwrap(),
            &["worker-1"],
        ));

    let graph_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/knowledge/graph?session_id=session-knowledge")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(graph_response.status(), StatusCode::OK);
    let graph = read_json_body(graph_response).await;
    let nodes = graph["nodes"].as_array().unwrap();
    let node_ids: std::collections::HashSet<_> = nodes
        .iter()
        .filter_map(|node| node["id"].as_str())
        .collect();
    assert!(node_ids.contains("patterns/source"));
    assert!(node_ids.contains(".project/project-dna"));
    assert!(!node_ids.contains(".project/architecture"));
    // Everything the old allowlist and denylist hid is now reachable over the API.
    assert!(node_ids.contains("agents/dossier"));
    assert!(node_ids.contains("root/index"));
    assert!(node_ids.contains("patterns/log"));
    // Still omitted, but now for a reason the client can name and explain.
    assert!(!node_ids.contains("patterns/oversized"));
    assert!(graph["truncated"].as_bool().unwrap());

    let omissions = graph["omissions"].as_array().unwrap();
    assert_eq!(
        omissions
            .iter()
            .filter_map(|omission| omission["reason"].as_str())
            .collect::<Vec<_>>(),
        vec!["file_too_large"],
        "the only omission here is the oversized page, and the report must say exactly that"
    );
    let too_large = &omissions[0];
    assert_eq!(too_large["count"], 1);
    assert_eq!(
        too_large["examples"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|example| example.as_str())
            .collect::<Vec<_>>(),
        vec!["patterns/oversized"]
    );
    assert!(too_large["detail"]
        .as_str()
        .unwrap()
        .contains("larger than the read limit"));

    let edges = graph["edges"].as_array().unwrap();
    let edge_kinds: std::collections::HashSet<_> = edges
        .iter()
        .filter_map(|edge| edge["kind"].as_str())
        .collect();
    assert_eq!(
        edge_kinds,
        std::collections::HashSet::from([
            "cross_ref",
            "wikilink",
            "global",
            "related",
            "from",
        ])
    );
    assert!(edges.iter().all(|edge| {
        edge["source"]
            .as_str()
            .is_some_and(|id| node_ids.contains(id))
            && edge["target"]
                .as_str()
                .is_some_and(|id| node_ids.contains(id))
    }));

    // The `agents/` cross-ref resolves now that the folder is reachable.
    assert!(edges.iter().any(|edge| {
        edge["source"] == "patterns/source"
            && edge["target"] == "agents/dossier"
            && edge["kind"] == "cross_ref"
    }));

    let serialized_graph = serde_json::to_string(&graph).unwrap();
    assert!(!serialized_graph.contains(wiki.path().to_string_lossy().as_ref()));
    assert!(!serialized_graph.contains(project.path().to_string_lossy().as_ref()));

    let preview_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(
                    "/api/knowledge/page?id=patterns%2Fsource&session_id=session-knowledge",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(preview_response.status(), StatusCode::OK);
    let preview = read_json_body(preview_response).await;
    assert_eq!(preview["id"], "patterns/source");
    assert_eq!(preview["path"], "patterns/source.md");
    assert!(preview["content"].as_str().unwrap().contains("# Source body"));
    assert!(!preview["content"].as_str().unwrap().contains("title: Public Source"));
    assert!(!serde_json::to_string(&preview)
        .unwrap()
        .contains(wiki.path().to_string_lossy().as_ref()));

    // A previously-hidden page is now previewable end to end.
    let agents_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/knowledge/page?id=agents%2Fdossier&session_id=session-knowledge")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(agents_response.status(), StatusCode::OK);
    let agents_preview = read_json_body(agents_response).await;
    assert_eq!(agents_preview["folder"], "agents");
    assert!(agents_preview["content"]
        .as_str()
        .unwrap()
        .contains("Dossier body"));
    assert!(agents_preview["omissions"].as_array().unwrap().is_empty());
    assert!(!agents_preview["truncated"].as_bool().unwrap());

    // Traversal and absolute forms are still rejected before any filesystem work happens. These
    // are shape violations, not folder-membership violations, so discovery does not weaken them.
    for invalid_id in [
        "patterns%2F..%2Fagents%2Fdossier",
        "%2Fpatterns%2Fsource",
        "clients%2F..%2Fagents%2Fdossier",
        "patterns%5Csource",
        "C%3A%2Fpatterns%2Fsource",
        "patterns%2F.%2Fsource",
        ".project%2Farchitecture",
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/knowledge/page?id={invalid_id}&session_id=session-knowledge"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    let missing_response = app
        .oneshot(
            Request::builder()
                .uri(
                    "/api/knowledge/page?id=patterns%2Fmissing&session_id=session-knowledge",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_response.status(), StatusCode::NOT_FOUND);
}

/// Issue #158: relationship/entity folders are first-class Atlas citizens, including the nested
/// `clients/<slug>/dashboard.md` shape. That shape does not exist in the live corpus yet, so it
/// only exists here as a synthetic fixture — this test is what keeps it working.
#[tokio::test]
async fn test_knowledge_entity_folders_scan_nested_pages_and_cross_link_graph_halves() {
    let _environment_lock = KNOWLEDGE_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let wiki = TempDir::new().unwrap();
    let _wiki_root = ScopedEnvironmentVariable::set("HIVE_WIKI_ROOT", wiki.path());

    write_knowledge_fixture(
        wiki.path(),
        "clients/acme/dashboard.md",
        "---\ntitle: Acme Dashboard\nlast_updated: 2026-07-18\n---\n# Acme\n\
         [[Beta Partner]]\n[[vendors/gamma]]\n",
    );
    write_knowledge_fixture(
        wiki.path(),
        "partners/beta.md",
        "---\ntitle: Beta Partner\n---\n# Beta\n",
    );
    write_knowledge_fixture(
        wiki.path(),
        "vendors/gamma.md",
        "---\ntitle: Gamma Vendor\n---\n# Gamma\n",
    );
    write_knowledge_fixture(
        wiki.path(),
        "operations/runbook.md",
        "---\ntitle: Runbook\n---\n# Runbook\n<- from: ../clients/acme/dashboard.md\n",
    );
    // The operational half of the graph reaching across into the entity half.
    write_knowledge_fixture(
        wiki.path(),
        "patterns/engagement.md",
        "---\ntitle: Engagement Pattern\ncross_refs:\n  - clients/acme/dashboard.md\n---\n\
         # Engagement\n[[partners/beta]]\n",
    );
    // Discovered like every other folder now — the folder set comes from the wiki root, not from
    // a compiled-in list of blessed names.
    write_knowledge_fixture(
        wiki.path(),
        "agents/recruiting/candidate.md",
        "---\ntitle: Candidate Dossier\n---\n# Candidate notes\n",
    );

    let (_storage_dir, app, _controller, _storage) =
        setup_isolated_test_app_with_controller().await;

    let graph_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/knowledge/graph")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(graph_response.status(), StatusCode::OK);
    let graph = read_json_body(graph_response).await;
    let nodes = graph["nodes"].as_array().unwrap();
    let node_ids: std::collections::HashSet<_> = nodes
        .iter()
        .filter_map(|node| node["id"].as_str())
        .collect();

    for expected in [
        "clients/acme/dashboard",
        "partners/beta",
        "vendors/gamma",
        "operations/runbook",
        "patterns/engagement",
        "agents/recruiting/candidate",
    ] {
        assert!(node_ids.contains(expected), "missing node {expected}");
    }
    assert!(!graph["truncated"].as_bool().unwrap());
    assert!(graph["omissions"].as_array().unwrap().is_empty());

    let dashboard = nodes
        .iter()
        .find(|node| node["id"] == "clients/acme/dashboard")
        .expect("nested client dashboard node");
    assert_eq!(dashboard["title"], "Acme Dashboard");
    assert_eq!(dashboard["folder"], "clients");
    assert_eq!(dashboard["path"], "clients/acme/dashboard.md");
    assert_eq!(dashboard["last_updated"], "2026-07-18");
    // Two inbound (patterns cross_ref, operations from) and two outbound (partner, vendor).
    assert_eq!(dashboard["in_degree"], 2);
    assert_eq!(dashboard["out_degree"], 2);

    let edges = graph["edges"].as_array().unwrap();
    let has_edge = |source: &str, target: &str, kind: &str| {
        edges.iter().any(|edge| {
            edge["source"] == source && edge["target"] == target && edge["kind"] == kind
        })
    };
    // Entity <-> entity, resolved by title and by explicit nested path.
    assert!(has_edge(
        "clients/acme/dashboard",
        "partners/beta",
        "wikilink"
    ));
    assert!(has_edge(
        "clients/acme/dashboard",
        "vendors/gamma",
        "wikilink"
    ));
    // Operational -> entity: the cross-half edges that join the two halves of the graph.
    assert!(has_edge(
        "patterns/engagement",
        "clients/acme/dashboard",
        "cross_ref"
    ));
    assert!(has_edge("patterns/engagement", "partners/beta", "wikilink"));
    // A parent-relative hint into an entity root now resolves (it did not before #158).
    assert!(has_edge(
        "operations/runbook",
        "clients/acme/dashboard",
        "from"
    ));
    assert!(edges.iter().all(|edge| {
        edge["source"]
            .as_str()
            .is_some_and(|id| node_ids.contains(id))
            && edge["target"]
                .as_str()
                .is_some_and(|id| node_ids.contains(id))
    }));

    let page_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/knowledge/page?id=clients%2Facme%2Fdashboard")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(page_response.status(), StatusCode::OK);
    let page = read_json_body(page_response).await;
    assert_eq!(page["id"], "clients/acme/dashboard");
    assert_eq!(page["path"], "clients/acme/dashboard.md");
    assert_eq!(page["folder"], "clients");
    assert!(page["content"].as_str().unwrap().contains("# Acme"));
    assert!(!page["content"].as_str().unwrap().contains("title: Acme"));

    // The formerly-excluded folder is reachable through the preview path too.
    let agents_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/knowledge/page?id=agents%2Frecruiting%2Fcandidate")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(agents_response.status(), StatusCode::OK);
    let agents_page = read_json_body(agents_response).await;
    assert_eq!(agents_page["folder"], "agents");
    assert_eq!(agents_page["path"], "agents/recruiting/candidate.md");

    // No absolute filesystem path may appear in any response body. Compare against both the raw
    // path and its JSON-escaped form -- on Windows the raw backslashes are re-escaped on the wire,
    // so a raw-only check would miss a real leak.
    let wiki_display = wiki.path().to_string_lossy().to_string();
    let wiki_json_escaped = serde_json::to_string(&wiki_display)
        .unwrap()
        .trim_matches('"')
        .to_string();
    for body in [
        serde_json::to_string(&graph).unwrap(),
        serde_json::to_string(&page).unwrap(),
        serde_json::to_string(&agents_page).unwrap(),
    ] {
        assert!(!body.contains(&wiki_display), "leaked wiki path: {body}");
        assert!(
            !body.contains(&wiki_json_escaped),
            "leaked escaped wiki path: {body}"
        );
    }
}

/// The operator-narrowing *wiring*, end to end: `knowledge_wiki_folders` in the persisted config
/// must actually reach `scan_knowledge` / `preview_knowledge_page` via the HTTP handlers.
///
/// Every other narrowing test calls the pure `resolve_wiki_folders_from` directly and hands its
/// result straight to the scanner, which bypasses `resolve_wiki_folders(state)` — the sole call
/// site that reads config. Gutting that function to `WIKI_FOLDERS.to_vec()` left the whole suite
/// green while silently defeating the narrowing an operator configured for privacy, so an operator
/// who set `["patterns"]` to keep client/partner/vendor pages out of the Atlas would still get all
/// seven folders scanned and rendered. This test is the one that goes red.
#[tokio::test]
async fn test_knowledge_operator_folder_narrowing_reaches_graph_and_page_endpoints() {
    let _environment_lock = KNOWLEDGE_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let wiki = TempDir::new().unwrap();
    let _wiki_root = ScopedEnvironmentVariable::set("HIVE_WIKI_ROOT", wiki.path());

    write_knowledge_fixture(
        wiki.path(),
        "patterns/kept.md",
        "---\ntitle: Kept Pattern\n---\n# Kept pattern body\n",
    );
    // Both excluded folders are *allow-listed* in the compiled-in `WIKI_FOLDERS`. That is the point:
    // their absence below can only come from operator config, so the assertions cannot pass
    // vacuously the way they would against a never-allow-listed folder like `agents/`.
    write_knowledge_fixture(
        wiki.path(),
        "clients/acme/dashboard.md",
        "---\ntitle: Acme Client Dashboard\n---\n# Confidential client engagement\n",
    );
    write_knowledge_fixture(
        wiki.path(),
        "vendors/gamma.md",
        "---\ntitle: Gamma Vendor\n---\n# Vendor contract terms\n",
    );

    let (_storage_dir, app) = setup_isolated_test_app_with_config(|config| {
        config.knowledge_wiki_folders = Some(vec!["patterns".to_string()]);
    })
    .await;

    let graph_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/knowledge/graph")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(graph_response.status(), StatusCode::OK);
    let graph = read_json_body(graph_response).await;
    let node_ids: std::collections::HashSet<_> = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|node| node["id"].as_str())
        .collect();

    assert!(
        node_ids.contains("patterns/kept"),
        "the configured folder must still be scanned, got {node_ids:?}"
    );
    for excluded in ["clients/acme/dashboard", "vendors/gamma"] {
        assert!(
            !node_ids.contains(excluded),
            "config narrowing did not reach the graph endpoint; {excluded} was scanned anyway \
             (nodes: {node_ids:?})"
        );
    }

    // The narrowed-out page must not be previewable either. It 404s rather than 400s because ID
    // validation stays on the compiled-in superset by design, so the status code does not leak
    // which folders the operator switched off.
    let excluded_page_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/knowledge/page?id=clients%2Facme%2Fdashboard")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(excluded_page_response.status(), StatusCode::NOT_FOUND);
    let excluded_body = axum::body::to_bytes(excluded_page_response.into_body(), usize::MAX)
        .await
        .unwrap();
    let excluded_body = String::from_utf8_lossy(&excluded_body);
    assert!(
        !excluded_body.contains("Confidential client engagement"),
        "narrowed-out page leaked its content: {excluded_body}"
    );

    // Control: the configured folder is still fully readable, so the assertions above are about
    // narrowing rather than a wholesale broken scan.
    let kept_page_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/knowledge/page?id=patterns%2Fkept")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(kept_page_response.status(), StatusCode::OK);
    let kept_page = read_json_body(kept_page_response).await;
    assert_eq!(kept_page["id"], "patterns/kept");
    assert!(kept_page["content"]
        .as_str()
        .unwrap()
        .contains("# Kept pattern body"));

    // Nothing from the narrowed-out folders may appear anywhere in the graph payload either.
    let graph_body = serde_json::to_string(&graph).unwrap();
    for leaked in ["Acme Client Dashboard", "Gamma Vendor", "clients/", "vendors/"] {
        assert!(
            !graph_body.contains(leaked),
            "narrowed-out folder leaked {leaked} into the graph: {graph_body}"
        );
    }
}

/// The fail-closed property, pinned through the HTTP stack rather than against the pure resolver.
///
/// An operator config that names only unrecognized folders is still an operator-supplied privacy
/// boundary, and must select nothing. If it instead fell back to the compiled-in default, a single
/// typo would silently republish `clients/`, `partners/`, and `vendors/` into the Atlas the
/// operator believed excluded them — and the resolver-level tests alone would not catch it, since
/// the wiring layer is exactly where a previous regression went undetected.
#[tokio::test]
async fn test_knowledge_unrecognized_folder_config_fails_closed_at_endpoints() {
    let _environment_lock = KNOWLEDGE_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let wiki = TempDir::new().unwrap();
    let _wiki_root = ScopedEnvironmentVariable::set("HIVE_WIKI_ROOT", wiki.path());

    write_knowledge_fixture(
        wiki.path(),
        "patterns/kept.md",
        "---\ntitle: Kept Pattern\n---\n# Kept pattern body\n",
    );
    write_knowledge_fixture(
        wiki.path(),
        "clients/acme/dashboard.md",
        "---\ntitle: Acme Client Dashboard\n---\n# Confidential client engagement\n",
    );
    write_knowledge_fixture(
        wiki.path(),
        "vendors/gamma.md",
        "---\ntitle: Gamma Vendor\n---\n# Vendor contract terms\n",
    );

    // A typo for `clients`. The intent is exclusionary, so the failure mode must be an empty
    // Atlas, never a fully-populated one.
    let (_storage_dir, app) = setup_isolated_test_app_with_config(|config| {
        config.knowledge_wiki_folders = Some(vec!["cleints".to_string()]);
    })
    .await;

    let graph_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/knowledge/graph")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(graph_response.status(), StatusCode::OK);
    let graph = read_json_body(graph_response).await;
    let nodes = graph["nodes"].as_array().unwrap();
    assert!(
        nodes.is_empty(),
        "an unrecognized narrowing must fail closed, but the scan fell back to the default set \
         and produced nodes: {nodes:?}"
    );

    let excluded_page_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/knowledge/page?id=clients%2Facme%2Fdashboard")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(excluded_page_response.status(), StatusCode::NOT_FOUND);
    let excluded_body = axum::body::to_bytes(excluded_page_response.into_body(), usize::MAX)
        .await
        .unwrap();
    let excluded_body = String::from_utf8_lossy(&excluded_body);
    assert!(
        !excluded_body.contains("Confidential client engagement"),
        "fail-open narrowing leaked client page content: {excluded_body}"
    );
}

#[tokio::test]
async fn test_knowledge_project_pages_are_bound_to_the_requested_session() {
    let _environment_lock = KNOWLEDGE_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let wiki = TempDir::new().unwrap();
    let project_a = TempDir::new().unwrap();
    let project_b = TempDir::new().unwrap();
    let _wiki_root = ScopedEnvironmentVariable::set("HIVE_WIKI_ROOT", wiki.path());

    write_knowledge_fixture(
        project_a.path(),
        ".ai-docs/project-dna.md",
        "---\ntitle: Project Alpha\n---\n# Alpha-only knowledge\n",
    );
    write_knowledge_fixture(
        project_b.path(),
        ".ai-docs/project-dna.md",
        "---\ntitle: Project Beta\n---\n# Beta-only knowledge\n",
    );

    let (_storage_dir, app, controller, _storage) =
        setup_isolated_test_app_with_controller().await;
    controller
        .read()
        .insert_test_session(make_test_session_with_agents(
            "session-alpha",
            project_a.path().to_str().unwrap(),
            &["session-alpha-worker-1"],
        ));
    controller
        .read()
        .insert_test_session(make_test_session_with_agents(
            "session-beta",
            project_b.path().to_str().unwrap(),
            &["session-beta-worker-1"],
        ));

    for (session_id, expected_title, expected_body, excluded_body) in [
        (
            "session-alpha",
            "Project Alpha",
            "Alpha-only knowledge",
            "Beta-only knowledge",
        ),
        (
            "session-beta",
            "Project Beta",
            "Beta-only knowledge",
            "Alpha-only knowledge",
        ),
    ] {
        let graph_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/knowledge/graph?session_id={session_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(graph_response.status(), StatusCode::OK);
        let graph = read_json_body(graph_response).await;
        let project_node = graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"] == ".project/project-dna")
            .expect("session-scoped project node");
        assert_eq!(project_node["title"], expected_title);

        let page_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/knowledge/page?id=.project%2Fproject-dna&session_id={session_id}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(page_response.status(), StatusCode::OK);
        let page = read_json_body(page_response).await;
        assert!(page["content"].as_str().unwrap().contains(expected_body));
        assert!(!page["content"].as_str().unwrap().contains(excluded_body));
    }

    let global_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/knowledge/graph")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(global_response.status(), StatusCode::OK);
    let global_graph = read_json_body(global_response).await;
    assert!(global_graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|node| node["folder"] != ".project"));

    let unknown_session = app
        .oneshot(
            Request::builder()
                .uri("/api/knowledge/graph?session_id=session-missing")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unknown_session.status(), StatusCode::NOT_FOUND);
}

/// A corpus larger than the *old* 400-node ceiling must now come back whole and unflagged, and the
/// cap must still bind — with a named reason and an accurate count — when a caller asks for one.
#[tokio::test]
async fn test_knowledge_graph_serves_a_corpus_past_the_old_cap_and_reports_a_requested_cap() {
    let _environment_lock = KNOWLEDGE_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let wiki = TempDir::new().unwrap();
    let _wiki_root = ScopedEnvironmentVariable::set("HIVE_WIKI_ROOT", wiki.path());

    let corpus = 450;
    for index in 0..corpus {
        write_knowledge_fixture(
            wiki.path(),
            &format!("patterns/page-{index:03}.md"),
            format!("# Page {index}\n"),
        );
    }

    let app = setup_test_app().await;
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/knowledge/graph")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let graph = read_json_body(response).await;
    assert_eq!(
        graph["nodes"].as_array().unwrap().len(),
        corpus,
        "a growing personal wiki must not be silently cut"
    );
    assert!(!graph["truncated"].as_bool().unwrap());
    assert!(graph["omissions"].as_array().unwrap().is_empty());

    let capped_response = app
        .oneshot(
            Request::builder()
                .uri("/api/knowledge/graph?max_nodes=50")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(capped_response.status(), StatusCode::OK);
    let capped = read_json_body(capped_response).await;
    assert_eq!(capped["nodes"].as_array().unwrap().len(), 50);
    assert!(capped["truncated"].as_bool().unwrap());
    let omissions = capped["omissions"].as_array().unwrap();
    assert_eq!(omissions.len(), 1);
    assert_eq!(omissions[0]["reason"], "node_cap_reached");
    assert_eq!(
        omissions[0]["count"], 400,
        "the count must cover every skipped page, not just the one the scan stopped on"
    );
    assert!(!omissions[0]["examples"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn test_knowledge_graph_missing_root_returns_empty_graph() {
    let _environment_lock = KNOWLEDGE_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let missing_parent = TempDir::new().unwrap();
    let missing_root = missing_parent.path().join("does-not-exist");
    let _wiki_root = ScopedEnvironmentVariable::set("HIVE_WIKI_ROOT", &missing_root);

    let app = setup_test_app().await;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/knowledge/graph")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let graph = read_json_body(response).await;
    assert!(graph["nodes"].as_array().unwrap().is_empty());
    assert!(graph["edges"].as_array().unwrap().is_empty());
}

// --- Session-scoped learnings endpoint tests ---

#[tokio::test]
async fn test_session_scoped_list_learnings_returns_404_for_nonexistent_session() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/nonexistent-id/learnings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_session_scoped_project_dna_returns_404_for_nonexistent_session() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/nonexistent-id/project-dna")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_session_scoped_list_learnings_for_valid_session() {
    let (app, controller) = setup_test_app_with_controller().await;

    // Insert a test session with a temp dir as project path
    let temp_dir = std::env::temp_dir().join("hive-test-session-a");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller
        .read()
        .insert_test_session(make_test_session("session-a", temp_dir.to_str().unwrap()));

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-a/learnings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    // Cleanup
    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_session_scoped_project_dna_for_valid_session() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-session-dna");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller
        .read()
        .insert_test_session(make_test_session("session-dna", temp_dir.to_str().unwrap()));

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-dna/project-dna")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_legacy_learnings_works_with_single_session() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-single-session");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-single",
        temp_dir.to_str().unwrap(),
    ));

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/learnings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Old endpoint should work when only one project is active
    assert_eq!(response.status(), StatusCode::OK);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_legacy_learnings_returns_error_with_multiple_projects() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir_a = std::env::temp_dir().join("hive-test-multi-a");
    let temp_dir_b = std::env::temp_dir().join("hive-test-multi-b");
    let _ = std::fs::create_dir_all(&temp_dir_a);
    let _ = std::fs::create_dir_all(&temp_dir_b);

    // Insert two sessions with different project paths
    controller.read().insert_test_session(make_test_session(
        "session-multi-a",
        temp_dir_a.to_str().unwrap(),
    ));
    controller.read().insert_test_session(make_test_session(
        "session-multi-b",
        temp_dir_b.to_str().unwrap(),
    ));

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/learnings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Old endpoint should return 400 with helpful error when multiple projects active
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let _ = std::fs::remove_dir_all(&temp_dir_a);
    let _ = std::fs::remove_dir_all(&temp_dir_b);
}

#[tokio::test]
async fn test_session_scoped_learnings_work_with_multiple_projects() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir_a = std::env::temp_dir().join("hive-test-scoped-a");
    let temp_dir_b = std::env::temp_dir().join("hive-test-scoped-b");
    let _ = std::fs::create_dir_all(&temp_dir_a);
    let _ = std::fs::create_dir_all(&temp_dir_b);

    controller
        .read()
        .insert_test_session(make_test_session("scoped-a", temp_dir_a.to_str().unwrap()));
    controller
        .read()
        .insert_test_session(make_test_session("scoped-b", temp_dir_b.to_str().unwrap()));

    // Session-scoped endpoint should work even with multiple projects
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/scoped-a/learnings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let _ = std::fs::remove_dir_all(&temp_dir_a);
    let _ = std::fs::remove_dir_all(&temp_dir_b);
}

#[tokio::test]
async fn test_session_scoped_submit_learning_validates_input() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-submit-validation");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-submit",
        temp_dir.to_str().unwrap(),
    ));

    // Submit with empty insight should fail
    let body = serde_json::json!({
        "session": "session-submit",
        "task": "test task",
        "outcome": "success",
        "keywords": [],
        "insight": "",
        "files_touched": []
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-submit/learnings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_session_scoped_submit_learning_rejects_path_traversal() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-path-traversal");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-traversal",
        temp_dir.to_str().unwrap(),
    ));

    // Submit with path traversal in files_touched should fail
    let body = serde_json::json!({
        "session": "session-traversal",
        "task": "test task",
        "outcome": "success",
        "keywords": ["test"],
        "insight": "A valid insight",
        "files_touched": ["../../etc/passwd"]
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-traversal/learnings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_session_scoped_submit_learning_success() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-submit-success");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller
        .read()
        .insert_test_session(make_test_session("session-ok", temp_dir.to_str().unwrap()));

    let body = serde_json::json!({
        "session": "session-ok",
        "task": "implement feature X",
        "outcome": "success",
        "keywords": ["feature", "api"],
        "insight": "Using session-scoped endpoints prevents multi-project conflicts",
        "files_touched": ["src/handlers/learnings.rs"]
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-ok/learnings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_pending_jsonl_learning_round_trips_through_session_submit_endpoint() {
    let storage_dir = TempDir::new().unwrap();
    let project_dir = TempDir::new().unwrap();
    let session_id = "session-pending-jsonl";
    let (app, controller, storage) =
        setup_test_app_with_controller_at(storage_dir.path().to_path_buf()).await;

    controller.read().insert_test_session(make_test_session(
        session_id,
        project_dir.path().to_str().unwrap(),
    ));

    let pending_jsonl_line = serde_json::json!({
        "date": chrono::Utc::now().format("%Y-%m-%d").to_string(),
        "session": session_id,
        "task": "coherence learning fallback",
        "outcome": "success",
        "keywords": ["learnings", "jsonl"],
        "insight": "Worker fallback JSONL records use the same shape as SubmitLearningRequest plus date.",
        "files_touched": ["src-tauri/src/session/controller.rs"]
    })
    .to_string();

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/learnings", session_id))
                .header("content-type", "application/json")
                .body(Body::from(pending_jsonl_line))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);

    let learnings = storage
        .read_learnings_session(session_id)
        .expect("read session learnings");
    assert_eq!(learnings.len(), 1);
    assert_eq!(learnings[0].session, session_id);
    assert_eq!(learnings[0].task, "coherence learning fallback");
    assert_eq!(learnings[0].outcome, "success");
    assert_eq!(
        learnings[0].insight,
        "Worker fallback JSONL records use the same shape as SubmitLearningRequest plus date."
    );
    assert_eq!(
        learnings[0].files_touched,
        vec!["src-tauri/src/session/controller.rs"]
    );
}

#[tokio::test]
async fn test_session_scoped_submit_learning_validates_empty_session() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-empty-session");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-empty-session",
        temp_dir.to_str().unwrap(),
    ));

    let body = serde_json::json!({
        "session": "",
        "task": "test task",
        "outcome": "success",
        "keywords": [],
        "insight": "A valid insight",
        "files_touched": []
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-empty-session/learnings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_session_scoped_submit_learning_validates_empty_task() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-empty-task");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-empty-task",
        temp_dir.to_str().unwrap(),
    ));

    let body = serde_json::json!({
        "session": "session-empty-task",
        "task": "",
        "outcome": "success",
        "keywords": [],
        "insight": "A valid insight",
        "files_touched": []
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-empty-task/learnings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_session_scoped_submit_learning_validates_invalid_outcome() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-invalid-outcome");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-invalid-outcome",
        temp_dir.to_str().unwrap(),
    ));

    let body = serde_json::json!({
        "session": "session-invalid-outcome",
        "task": "test task",
        "outcome": "invalid",
        "keywords": [],
        "insight": "A valid insight",
        "files_touched": []
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-invalid-outcome/learnings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_session_scoped_submit_learning_validates_all_outcomes() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-all-outcomes");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-outcomes",
        temp_dir.to_str().unwrap(),
    ));

    for outcome in ["success", "partial", "failed"] {
        let body = serde_json::json!({
            "session": "session-outcomes",
            "task": format!("test task {}", outcome),
            "outcome": outcome,
            "keywords": [],
            "insight": "A valid insight",
            "files_touched": []
        });

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/sessions/session-outcomes/learnings")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CREATED);
    }

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_session_scoped_submit_learning_rejects_absolute_paths() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-absolute-path");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-absolute",
        temp_dir.to_str().unwrap(),
    ));

    // Test absolute Unix path
    let body = serde_json::json!({
        "session": "session-absolute",
        "task": "test task",
        "outcome": "success",
        "keywords": [],
        "insight": "A valid insight",
        "files_touched": ["/etc/passwd"]
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-absolute/learnings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // Test Windows absolute path
    let body = serde_json::json!({
        "session": "session-absolute",
        "task": "test task",
        "outcome": "success",
        "keywords": [],
        "insight": "A valid insight",
        "files_touched": ["C:\\Windows\\System32"]
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-absolute/learnings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_session_scoped_submit_learning_returns_learning_id() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-learning-id");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-learning-id",
        temp_dir.to_str().unwrap(),
    ));

    let body = serde_json::json!({
        "session": "session-learning-id",
        "task": "test task",
        "outcome": "success",
        "keywords": ["test"],
        "insight": "A valid insight",
        "files_touched": ["src/file.rs"]
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-learning-id/learnings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();

    assert!(response_json.get("learning_id").is_some());
    assert_eq!(
        response_json.get("message").unwrap().as_str().unwrap(),
        "Learning submitted successfully"
    );
    assert!(!response_json
        .get("learning_id")
        .unwrap()
        .as_str()
        .unwrap()
        .is_empty());

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_session_scoped_list_learnings_with_filtering_by_category() {
    let (_storage_dir, app, controller, _storage) = setup_isolated_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-filter-category");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-filter",
        temp_dir.to_str().unwrap(),
    ));

    // Submit multiple learnings with different outcomes
    for (i, outcome) in ["success", "partial", "failed", "success"]
        .iter()
        .enumerate()
    {
        let body = serde_json::json!({
            "session": "session-filter",
            "task": format!("task {}", i),
            "outcome": outcome,
            "keywords": [],
            "insight": format!("insight {}", i),
            "files_touched": []
        });

        let _ = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/sessions/session-filter/learnings")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
    }

    // Filter by success
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-filter/learnings?category=success")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();

    let learnings = response_json.get("learnings").unwrap().as_array().unwrap();
    assert_eq!(learnings.len(), 2);
    assert!(learnings
        .iter()
        .all(|l| l.get("outcome").unwrap().as_str().unwrap() == "success"));

    // Filter by failed
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-filter/learnings?category=failed")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();

    let learnings = response_json.get("learnings").unwrap().as_array().unwrap();
    assert_eq!(learnings.len(), 1);
    assert_eq!(
        learnings[0].get("outcome").unwrap().as_str().unwrap(),
        "failed"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_session_scoped_list_learnings_with_filtering_by_keywords() {
    let (_storage_dir, app, controller, _storage) = setup_isolated_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-filter-keywords");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-filter-kw",
        temp_dir.to_str().unwrap(),
    ));

    // Submit learnings with different keywords
    let test_cases = vec![
        (vec!["rust", "api"], "task 1"),
        (vec!["api", "test"], "task 2"),
        (vec!["rust"], "task 3"),
        (vec!["frontend"], "task 4"),
    ];

    for (keywords, task) in test_cases {
        let body = serde_json::json!({
            "session": "session-filter-kw",
            "task": task,
            "outcome": "success",
            "keywords": keywords,
            "insight": "insight",
            "files_touched": []
        });

        let _ = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/sessions/session-filter-kw/learnings")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
    }

    // Filter by "rust" - should match 2 learnings
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-filter-kw/learnings?keywords=rust")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();

    let learnings = response_json.get("learnings").unwrap().as_array().unwrap();
    assert_eq!(learnings.len(), 2);
    assert!(learnings
        .iter()
        .any(|l| l.get("task").unwrap().as_str().unwrap() == "task 1"));
    assert!(learnings
        .iter()
        .any(|l| l.get("task").unwrap().as_str().unwrap() == "task 3"));

    // Filter by multiple keywords (comma-separated)
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-filter-kw/learnings?keywords=api,test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();

    let learnings = response_json.get("learnings").unwrap().as_array().unwrap();
    // Should match learnings that have either "api" or "test"
    assert!(learnings.len() >= 2);

    // Filter by non-existent keyword
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-filter-kw/learnings?keywords=nonexistent")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();

    let learnings = response_json.get("learnings").unwrap().as_array().unwrap();
    assert_eq!(learnings.len(), 0);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_session_scoped_list_learnings_with_combined_filters() {
    let (_storage_dir, app, controller, _storage) = setup_isolated_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-combined-filters");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-combined",
        temp_dir.to_str().unwrap(),
    ));

    // Submit learnings with different combinations
    let test_cases = vec![
        ("success", vec!["rust"], "task 1"),
        ("success", vec!["api"], "task 2"),
        ("failed", vec!["rust"], "task 3"),
        ("partial", vec!["api"], "task 4"),
    ];

    for (outcome, keywords, task) in test_cases {
        let body = serde_json::json!({
            "session": "session-combined",
            "task": task,
            "outcome": outcome,
            "keywords": keywords,
            "insight": "insight",
            "files_touched": []
        });

        let _ = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/sessions/session-combined/learnings")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
    }

    // Filter by category=success AND keywords=rust
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-combined/learnings?category=success&keywords=rust")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();

    let learnings = response_json.get("learnings").unwrap().as_array().unwrap();
    assert_eq!(learnings.len(), 1);
    assert_eq!(
        learnings[0].get("task").unwrap().as_str().unwrap(),
        "task 1"
    );
    assert_eq!(
        learnings[0].get("outcome").unwrap().as_str().unwrap(),
        "success"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_session_scoped_list_learnings_returns_correct_structure() {
    let (_storage_dir, app, controller, _storage) = setup_isolated_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-structure");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-structure",
        temp_dir.to_str().unwrap(),
    ));

    // Submit a learning
    let body = serde_json::json!({
        "session": "session-structure",
        "task": "test task",
        "outcome": "success",
        "keywords": ["test", "api"],
        "insight": "test insight",
        "files_touched": ["src/file.rs", "tests/file.rs"]
    });

    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-structure/learnings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    // List learnings and verify structure
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-structure/learnings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();

    assert!(response_json.get("learnings").is_some());
    assert!(response_json.get("count").is_some());

    let learnings = response_json.get("learnings").unwrap().as_array().unwrap();
    assert_eq!(learnings.len(), 1);
    assert_eq!(response_json.get("count").unwrap().as_u64().unwrap(), 1);

    let learning = &learnings[0];
    assert!(learning.get("id").is_some());
    assert!(learning.get("date").is_some());
    assert_eq!(
        learning.get("session").unwrap().as_str().unwrap(),
        "session-structure"
    );
    assert_eq!(learning.get("task").unwrap().as_str().unwrap(), "test task");
    assert_eq!(
        learning.get("outcome").unwrap().as_str().unwrap(),
        "success"
    );
    assert_eq!(
        learning.get("insight").unwrap().as_str().unwrap(),
        "test insight"
    );

    let keywords = learning.get("keywords").unwrap().as_array().unwrap();
    assert_eq!(keywords.len(), 2);
    assert!(keywords.iter().any(|k| k.as_str().unwrap() == "test"));
    assert!(keywords.iter().any(|k| k.as_str().unwrap() == "api"));

    let files = learning.get("files_touched").unwrap().as_array().unwrap();
    assert_eq!(files.len(), 2);
    assert!(files.iter().any(|f| f.as_str().unwrap() == "src/file.rs"));
    assert!(files.iter().any(|f| f.as_str().unwrap() == "tests/file.rs"));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_session_scoped_delete_learning_success() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-delete-success");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-delete",
        temp_dir.to_str().unwrap(),
    ));

    // Submit a learning
    let body = serde_json::json!({
        "session": "session-delete",
        "task": "test task",
        "outcome": "success",
        "keywords": [],
        "insight": "test insight",
        "files_touched": []
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-delete/learnings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let learning_id = response_json.get("learning_id").unwrap().as_str().unwrap();

    // Delete the learning
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!(
                    "/api/sessions/session-delete/learnings/{}",
                    learning_id
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    // Verify it's deleted by listing learnings
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-delete/learnings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let learnings = response_json.get("learnings").unwrap().as_array().unwrap();
    assert_eq!(learnings.len(), 0);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_session_scoped_delete_learning_not_found() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-delete-notfound");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-delete-nf",
        temp_dir.to_str().unwrap(),
    ));

    // Try to delete a non-existent learning
    let response = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/sessions/session-delete-nf/learnings/nonexistent-id")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_session_scoped_delete_learning_returns_404_for_nonexistent_session() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/sessions/nonexistent-session/learnings/some-id")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_session_scoped_delete_learning_preserves_other_learnings() {
    let (_storage_dir, app, controller, _storage) = setup_isolated_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-delete-preserve");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-delete-preserve",
        temp_dir.to_str().unwrap(),
    ));

    // Submit two learnings
    let mut learning_ids = Vec::new();
    for i in 0..2 {
        let body = serde_json::json!({
            "session": "session-delete-preserve",
            "task": format!("task {}", i),
            "outcome": "success",
            "keywords": [],
            "insight": format!("insight {}", i),
            "files_touched": []
        });

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/sessions/session-delete-preserve/learnings")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CREATED);

        let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        let learning_id = response_json
            .get("learning_id")
            .unwrap()
            .as_str()
            .unwrap()
            .to_string();
        learning_ids.push(learning_id);
    }

    // Delete the first learning
    let delete_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!(
                    "/api/sessions/session-delete-preserve/learnings/{}",
                    learning_ids[0]
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(delete_response.status(), StatusCode::NO_CONTENT);

    // Verify only one learning remains
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-delete-preserve/learnings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let learnings = response_json.get("learnings").unwrap().as_array().unwrap();
    assert_eq!(learnings.len(), 1);
    assert_eq!(
        learnings[0].get("task").unwrap().as_str().unwrap(),
        "task 1"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_legacy_submit_learning_validates_input() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-legacy-submit");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-legacy",
        temp_dir.to_str().unwrap(),
    ));

    // Test empty session
    let body = serde_json::json!({
        "session": "",
        "task": "test task",
        "outcome": "success",
        "keywords": [],
        "insight": "valid insight",
        "files_touched": []
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/learnings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // Test invalid outcome
    let body = serde_json::json!({
        "session": "session-legacy",
        "task": "test task",
        "outcome": "invalid",
        "keywords": [],
        "insight": "valid insight",
        "files_touched": []
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/learnings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_legacy_list_learnings_with_filtering() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-legacy-filter");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-legacy-filter",
        temp_dir.to_str().unwrap(),
    ));

    // Submit learnings via legacy endpoint
    for (i, outcome) in ["success", "failed"].iter().enumerate() {
        let body = serde_json::json!({
            "session": "session-legacy-filter",
            "task": format!("task {}", i),
            "outcome": outcome,
            "keywords": ["legacy"],
            "insight": format!("insight {}", i),
            "files_touched": []
        });

        let _ = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/learnings")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
    }

    // Filter by category
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/learnings?category=success")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let learnings = response_json.get("learnings").unwrap().as_array().unwrap();
    assert_eq!(learnings.len(), 1);
    assert_eq!(
        learnings[0].get("outcome").unwrap().as_str().unwrap(),
        "success"
    );

    // Filter by keywords
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/learnings?keywords=legacy")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let learnings = response_json.get("learnings").unwrap().as_array().unwrap();
    assert_eq!(learnings.len(), 2);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

// --- E2E: Session Isolation ---

#[tokio::test]
async fn test_e2e_session_isolation() {
    let (_storage_dir, app, controller, _storage) = setup_isolated_test_app_with_controller().await;

    let temp_dir_a = std::env::temp_dir().join("hive-test-isolation-a");
    let temp_dir_b = std::env::temp_dir().join("hive-test-isolation-b");
    let _ = std::fs::create_dir_all(&temp_dir_a);
    let _ = std::fs::create_dir_all(&temp_dir_b);

    controller.read().insert_test_session(make_test_session(
        "iso-session-a",
        temp_dir_a.to_str().unwrap(),
    ));
    controller.read().insert_test_session(make_test_session(
        "iso-session-b",
        temp_dir_b.to_str().unwrap(),
    ));

    // POST a learning to session A only
    let body = serde_json::json!({
        "session": "iso-session-a",
        "task": "implement isolation feature",
        "outcome": "success",
        "keywords": ["isolation", "test"],
        "insight": "Session-scoped storage prevents cross-contamination",
        "files_touched": ["src/storage/mod.rs"]
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/iso-session-a/learnings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);

    // Verify session A has the learning
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/sessions/iso-session-a/learnings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let learnings_a = response_json.get("learnings").unwrap().as_array().unwrap();
    assert_eq!(learnings_a.len(), 1);
    assert_eq!(
        learnings_a[0].get("task").unwrap().as_str().unwrap(),
        "implement isolation feature"
    );

    // Verify session B has NO learnings (isolation)
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/sessions/iso-session-b/learnings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let learnings_b = response_json.get("learnings").unwrap().as_array().unwrap();
    assert_eq!(
        learnings_b.len(),
        0,
        "Session B should have no learnings - session isolation violated"
    );

    // Now POST to session B and verify both are independent
    let body_b = serde_json::json!({
        "session": "iso-session-b",
        "task": "separate task for B",
        "outcome": "partial",
        "keywords": ["different"],
        "insight": "B has its own learnings",
        "files_touched": []
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/iso-session-b/learnings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body_b).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);

    // Re-check session A still has only 1 learning
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/sessions/iso-session-a/learnings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let learnings_a = response_json.get("learnings").unwrap().as_array().unwrap();
    assert_eq!(
        learnings_a.len(),
        1,
        "Session A should still have exactly 1 learning after B got a new one"
    );

    // Check session B has exactly 1 learning
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/iso-session-b/learnings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let learnings_b = response_json.get("learnings").unwrap().as_array().unwrap();
    assert_eq!(learnings_b.len(), 1);
    assert_eq!(
        learnings_b[0].get("outcome").unwrap().as_str().unwrap(),
        "partial"
    );

    let _ = std::fs::remove_dir_all(&temp_dir_a);
    let _ = std::fs::remove_dir_all(&temp_dir_b);
}

#[tokio::test]
async fn test_e2e_delete_does_not_affect_other_sessions() {
    let (_storage_dir, app, controller, _storage) = setup_isolated_test_app_with_controller().await;

    let temp_dir_a = std::env::temp_dir().join("hive-test-delete-iso-a");
    let temp_dir_b = std::env::temp_dir().join("hive-test-delete-iso-b");
    let _ = std::fs::create_dir_all(&temp_dir_a);
    let _ = std::fs::create_dir_all(&temp_dir_b);

    controller
        .read()
        .insert_test_session(make_test_session("del-iso-a", temp_dir_a.to_str().unwrap()));
    controller
        .read()
        .insert_test_session(make_test_session("del-iso-b", temp_dir_b.to_str().unwrap()));

    // POST learnings to both sessions
    for (session_id, task) in [("del-iso-a", "task A"), ("del-iso-b", "task B")] {
        let body = serde_json::json!({
            "session": session_id,
            "task": task,
            "outcome": "success",
            "keywords": [],
            "insight": "test insight",
            "files_touched": []
        });

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{}/learnings", session_id))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CREATED);
    }

    // Get learning_id from session A
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/sessions/del-iso-a/learnings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let learnings = response_json.get("learnings").unwrap().as_array().unwrap();
    let learning_id = learnings[0].get("id").unwrap().as_str().unwrap();

    // DELETE from session A
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/sessions/del-iso-a/learnings/{}", learning_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    // Verify session A is now empty
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/sessions/del-iso-a/learnings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let learnings = response_json.get("learnings").unwrap().as_array().unwrap();
    assert_eq!(learnings.len(), 0);

    // Verify session B is UNAFFECTED - still has its learning
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/del-iso-b/learnings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let learnings = response_json.get("learnings").unwrap().as_array().unwrap();
    assert_eq!(
        learnings.len(),
        1,
        "Session B should still have its learning after deleting from session A"
    );
    assert_eq!(
        learnings[0].get("task").unwrap().as_str().unwrap(),
        "task B"
    );

    let _ = std::fs::remove_dir_all(&temp_dir_a);
    let _ = std::fs::remove_dir_all(&temp_dir_b);
}

#[tokio::test]
async fn test_legacy_list_learnings_returns_error_with_no_sessions() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/learnings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

// --- Worker/Planner CLI validation and session_id validation tests ---

#[tokio::test]
async fn test_add_worker_rejects_invalid_cli() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-invalid-cli");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-cli-test",
        temp_dir.to_str().unwrap(),
    ));

    let body = serde_json::json!({
        "role_type": "backend",
        "cli": "invalid-command"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-cli-test/workers")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let error_msg = response_json.get("error").unwrap().as_str().unwrap();
    assert!(
        error_msg.contains("Invalid CLI"),
        "Error should mention invalid CLI: {}",
        error_msg
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_add_worker_rejects_path_traversal_session_id() {
    let app = setup_test_app().await;

    let body = serde_json::json!({
        "role_type": "backend"
    });

    // Use "..evil" which contains ".." and triggers validate_session_id rejection
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/..evil/workers")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let error_msg = response_json.get("error").unwrap().as_str().unwrap();
    assert!(
        error_msg.contains("Invalid session ID"),
        "Error should mention invalid session ID: {}",
        error_msg
    );
}

#[tokio::test]
async fn test_add_worker_explicit_cli_overrides_session_default() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-cli-override");
    let _ = std::fs::create_dir_all(&temp_dir);

    // Create a session with default_cli = "codex" (not "claude")
    let mut session = make_test_session("session-override", temp_dir.to_str().unwrap());
    session.default_cli = "codex".to_string();
    controller.read().insert_test_session(session);

    // POST with explicit cli: "cursor" - should pass CLI validation (not 400)
    // The handler may fail downstream at PTY spawn (500), but should NOT reject
    // the CLI itself since "cursor" is in the allowlist.
    let body = serde_json::json!({
        "role_type": "backend",
        "cli": "cursor"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-override/workers")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    // Should NOT be 400 - "cursor" is a valid CLI that overrides session default "codex"
    assert_ne!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "Explicit CLI 'cursor' should override session default 'codex' and pass validation"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn solo_action_freezes_preferences_for_omitted_prince_fixer_fields() {
    let project = TempDir::new().unwrap();
    init_git_repo_for_launch_fixture(project.path());
    let root = TempDir::new().unwrap();
    let (app, controller, storage) =
        setup_test_app_with_controller_at(root.path().to_path_buf()).await;
    let live = root.path().join("preferences-fixture.json");
    let write_preferences = |model, effort| {
        std::fs::write(
            &live,
            serde_json::json!({
                "schema_version": 1,
                "roles": {"prince-fixer": {"prefer": [{
                    "cli": "codex", "model": model, "effort": effort,
                }]}}
            })
            .to_string(),
        )
        .unwrap();
    };
    write_preferences("gpt-6.2-sol", "high");
    controller.read().set_model_preferences_path_override(Some(live.clone()));

    let post = |uri: &str, body: serde_json::Value| {
        app.clone().oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
    };
    let launch_solo = |project_path: &Path| {
        let response = post(
            "/api/actions/session.launch_solo",
            serde_json::json!({
                "project_path": project_path,
                "queen_config": {"cli": "claude", "model": "opus", "flags": ["--verbose"]},
                "workers": [],
                "prompt": "Verify frozen Solo remediation defaults",
                "with_evaluator": false,
            }),
        );
        async move {
            let response = response.await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
            let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            result["data"]["id"].as_str().unwrap().to_owned()
        }
    };
    let id = launch_solo(project.path()).await;
    let frozen = storage.load_model_preferences_snapshot(&id).unwrap().unwrap();

    let session = controller.read().get_session(&id).unwrap();
    let first = &session.agents[0];
    assert!(matches!(first.role, AgentRole::Worker { index: 1, .. }));
    assert_eq!(first.config.cli, "claude");
    assert_eq!(first.config.model.as_deref(), Some("opus"));
    assert_eq!(first.config.flags, ["--verbose"]);

    let fallback_project = TempDir::new().unwrap();
    init_git_repo_for_launch_fixture(fallback_project.path());
    std::fs::write(&live, r#"{"schema_version":1,"roles":{}}"#).unwrap();
    let fallback_id = launch_solo(fallback_project.path()).await;
    let fallback_snapshot = storage.load_model_preferences_snapshot(&fallback_id).unwrap().unwrap();
    assert!(!fallback_snapshot.roles.contains_key("prince-fixer"));

    write_preferences("gpt-5.5", "low");
    let live_resolution = controller.read().resolve_live_model_preferences();
    assert_eq!(live_resolution.roles["prince-fixer"].resolved.as_ref().unwrap().model, "gpt-5.5");

    let generated_request = |id: &str| {
        let controller = controller.read();
        let mut session = controller.get_session(id).unwrap();
        session.state = SessionState::PrinceRemediation;
        session.execution_policy.tier_policy.enabled = false;
        session.default_principal_cli = Some("claude".into());
        session.default_principal_model = Some("opus".into());
        session.default_principal_flags = vec!["--verbose".into()];
        let prince = make_test_agent(&format!("{id}-prince"), AgentRole::Prince);
        let config = prince.config.clone();
        session.agents.push(prince);
        controller.insert_test_session(session);

        let prompt = controller.render_prince_prompt_for_test(id, &config);
        let json = prompt
            .lines()
            .find_map(|line| {
                let json = line.trim().strip_prefix("-d '")?.strip_suffix('\'')?;
                json.contains(r#""role_type":"prince-fixer""#).then_some(json)
            })
            .expect("Prince prompt must include a fixer POST body");
        serde_json::from_str::<serde_json::Value>(json).unwrap()
    };

    let baseline_flags = ["-c", "model_reasoning_effort=\"high\""];
    for (id, body, cli, model, flags) in [
        (&id, serde_json::json!({
            "role_type": "prince-fixer", "parent_id": format!("{id}-prince"),
            "cli": "claude", "model": "sonnet", "flags": [],
        }), "claude", "sonnet", &[][..]),
        (&fallback_id, generated_request(&fallback_id), "claude", "opus", &["--verbose"][..]),
        (&id, generated_request(&id), "codex", "gpt-6.2-sol", &baseline_flags[..]),
    ] {
        let response = post(&format!("/api/sessions/{id}/workers"), body).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(status, StatusCode::CREATED, "{}", String::from_utf8_lossy(&bytes));
        let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let worker_id = result["worker_id"].as_str().unwrap();
        let session = controller.read().get_session(id).unwrap();
        let worker = session.agents.iter().find(|agent| agent.id == worker_id).unwrap();
        let actual_flags: Vec<_> = worker.config.flags.iter().map(String::as_str).collect();
        assert_eq!(
            (worker.config.cli.as_str(), worker.config.model.as_deref(), actual_flags.as_slice()),
            (cli, Some(model), flags),
        );
    }
    let entry = frozen.roles["prince-fixer"].resolved.as_ref().unwrap();
    assert_eq!(entry.cli, "codex");
    assert_eq!(entry.model, "gpt-6.2-sol");
    assert_eq!(entry.flags, baseline_flags);
}

#[tokio::test]
async fn review_round_one_corrupt_frozen_preferences_prevent_worker_dispatch() {
    let project = TempDir::new().unwrap();
    init_git_repo_for_launch_fixture(project.path());
    let root = TempDir::new().unwrap();
    let (app, controller, storage) = setup_test_app_with_controller_at(root.path().to_path_buf()).await;
    let id = "corrupt-frozen-preferences";
    let mut session = make_test_session(id, project.path().to_str().unwrap());
    session.default_principal_cli = Some("codex".into());
    session.default_principal_model = Some("gpt-6-sol".into());
    controller.read().insert_test_session(session.clone());
    let live = root.path().join("live-preferences.json");
    std::fs::write(&live, r#"{"schema_version":1,"roles":{"principal_design":{"prefer":[{"cli":"antigravity","model":"gemini-4-neon-high"}]}}}"#).unwrap();
    controller.read().set_model_preferences_path_override(Some(live));
    storage.create_session_dir(id).unwrap();
    let sidecar = storage.session_dir(id).join("model-preferences.json");
    std::fs::write(&sidecar, b"{ invalid").unwrap();
    let request = || Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{id}/workers"))
        .header("content-type", "application/json")
        .body(Body::from(r#"{"role_type":"principal_design"}"#))
        .unwrap();
    let response = app.clone().oneshot(request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = String::from_utf8_lossy(&bytes);
    assert!(body.contains("frozen model preferences"), "{body}");
    assert!(!body.contains(".json"), "{body}");
    assert_eq!(controller.read().get_session(id).unwrap().agents.len(), session.agents.len());
    let db = Arc::new(crate::storage::ApplicationStateDb::open(storage.base_dir()).unwrap());
    assert!(crate::storage::QueueRepo::new(db).rows_for_session(id).unwrap().is_empty());

    std::fs::remove_file(sidecar).unwrap();
    let response = app.oneshot(request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["cli"], "codex");
    let session = controller.read().get_session(id).unwrap();
    let worker_id = body["worker_id"].as_str().unwrap();
    let worker = session.agents.iter().find(|agent| agent.id == worker_id).unwrap();
    assert_eq!(worker.config.model.as_deref(), Some("gpt-6-sol"));
}

#[tokio::test]
async fn test_add_worker_rejects_removed_clis() {
    // The legacy gemini CLI and the retired providers must fail VALID_CLIS
    // validation in handlers/mod.rs — the lockstep partner of adapters/mod.rs.
    // `agy` is the Antigravity binary name, not a CLI id, so it is rejected too.
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-removed-clis");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-removed-clis",
        temp_dir.to_str().unwrap(),
    ));

    for cli in ["gemini", "agy", "droid", "opencode", "qwen"] {
        let body = serde_json::json!({
            "role_type": "frontend",
            "cli": cli
        });

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/sessions/session-removed-clis/workers")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "POST with cli: \"{cli}\" must be rejected by VALID_CLIS validation"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains(cli), "rejection must name {cli}: {body}");
        assert!(body.contains("claude, codex, cursor"), "rejection must list supported CLIs: {body}");
    }

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_add_worker_rejects_removed_inherited_principal_cli() {
    let (app, controller) = setup_test_app_with_controller().await;
    let temp = TempDir::new().unwrap();
    for cli in ["droid", "opencode", "qwen", "agy", "gemini"] {
        let mut session = make_test_session("stale-principal", temp.path().to_str().unwrap());
        session.default_principal_cli = Some(cli.to_string());
        controller.read().insert_test_session(session);
        let response = app.clone().oneshot(Request::builder().method("POST")
            .uri("/api/sessions/stale-principal/workers").header("content-type", "application/json")
            .body(Body::from(r#"{"role_type":"backend"}"#)).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let message = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(message.contains(cli) && message.contains("claude, codex, cursor"), "{message}");
    }
}

#[tokio::test]
async fn test_launch_rejects_removed_clis_with_supported_names() {
    let app = setup_test_app().await;
    let temp = TempDir::new().unwrap();
    for removed in ["droid", "opencode", "qwen", "agy", "gemini"] {
        let body = serde_json::json!({
            "project_path": temp.path().to_str().unwrap(), "mode": "hive",
            "objective": "Check validation", "default_cli": removed,
        });
        let response = app.clone().oneshot(Request::builder().method("POST")
            .uri("/api/sessions").header("content-type", "application/json")
            .body(Body::from(body.to_string())).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "launch {removed}");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let message = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(message.contains(removed) && message.contains("claude, codex, cursor"), "{message}");
    }
}

#[tokio::test]
async fn test_add_worker_accepts_latest_worker_models() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-latest-worker-models");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-latest-models",
        temp_dir.to_str().unwrap(),
    ));

    for (cli, model) in [("codex", "gpt-5.5"), ("cursor", "composer-2.5")] {
        let body = serde_json::json!({
            "role_type": "backend",
            "cli": cli,
            "model": model
        });

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/sessions/session-latest-models/workers")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status();
        assert_ne!(
            status,
            StatusCode::BAD_REQUEST,
            "{cli}/{model} should be accepted as a worker model"
        );
        if status == StatusCode::CREATED {
            let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
            let worker_id = response_json
                .get("worker_id")
                .and_then(|value| value.as_str())
                .expect("created worker response includes worker_id");
            let session = controller
                .read()
                .get_session("session-latest-models")
                .expect("session should still exist");
            let worker = session
                .agents
                .iter()
                .find(|agent| agent.id == worker_id)
                .expect("created worker should be stored on session");
            assert_eq!(worker.config.cli, cli);
            assert_eq!(worker.config.model.as_deref(), Some(model));
        }
    }

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_add_worker_request_accepts_name_and_description_fields() {
    let request: crate::http::handlers::workers::AddWorkerRequest =
        serde_json::from_value(serde_json::json!({
            "role_type": "frontend",
            "cli": "codex",
            "name": "Worker 2 (Frontend)",
            "description": "SSE resync + chat/timeline event handling",
            "initial_task": "Handle SSE lagged events"
        }))
        .unwrap();

    assert_eq!(request.name.as_deref(), Some("Worker 2 (Frontend)"));
    assert_eq!(
        request.description.as_deref(),
        Some("SSE resync + chat/timeline event handling")
    );
}

#[test]
fn test_add_worker_request_blank_name_deserializes_to_none() {
    for raw_name in ["", "   "] {
        let request: crate::http::handlers::workers::AddWorkerRequest =
            serde_json::from_value(serde_json::json!({
                "role_type": "frontend",
                "cli": "codex",
                "name": raw_name,
                "description": "SSE resync + chat/timeline event handling",
                "initial_task": "Handle SSE lagged events"
            }))
            .unwrap();

        assert!(
            request.name.is_none(),
            "expected blank name {:?} to deserialize as None",
            raw_name
        );
    }
}

#[test]
fn test_add_worker_request_blank_description_deserializes_to_none() {
    for raw_description in ["", "   "] {
        let request: crate::http::handlers::workers::AddWorkerRequest =
            serde_json::from_value(serde_json::json!({
                "role_type": "frontend",
                "cli": "codex",
                "name": "Worker 2 (Frontend)",
                "description": raw_description,
                "initial_task": "Handle SSE lagged events"
            }))
            .unwrap();

        assert!(
            request.description.is_none(),
            "expected blank description {:?} to deserialize as None",
            raw_description
        );
    }
}

#[test]
fn test_persisted_agent_config_round_trips_name_and_description_fields() {
    let config = crate::storage::PersistedAgentConfig {
        cli: "codex".to_string(),
        model: Some("gpt-5.5".to_string()),
        flags: vec![],
        label: Some("Worker 2 (Frontend) — SSE resync + chat/timeline event handling".to_string()),
        name: Some("Worker 2 (Frontend)".to_string()),
        description: Some("SSE resync + chat/timeline event handling".to_string()),
        role_type: Some("frontend".to_string()),
        initial_prompt: Some("Handle SSE lagged events".to_string()),
    };

    let encoded = serde_json::to_string(&config).unwrap();
    let decoded: crate::storage::PersistedAgentConfig = serde_json::from_str(&encoded).unwrap();

    assert_eq!(decoded.name.as_deref(), Some("Worker 2 (Frontend)"));
    assert_eq!(
        decoded.description.as_deref(),
        Some("SSE resync + chat/timeline event handling")
    );
    assert_eq!(
        decoded.label.as_deref(),
        Some("Worker 2 (Frontend) — SSE resync + chat/timeline event handling")
    );
}

#[test]
fn test_persisted_agent_config_blank_name_round_trip_uses_indexed_default_behavior() {
    for raw_name in ["", "   "] {
        let config = crate::storage::PersistedAgentConfig {
            cli: "codex".to_string(),
            model: Some("gpt-5.5".to_string()),
            flags: vec![],
            label: Some(
                "Worker 2 (Frontend) — SSE resync + chat/timeline event handling".to_string(),
            ),
            name: Some(raw_name.to_string()),
            description: Some("SSE resync + chat/timeline event handling".to_string()),
            role_type: Some("frontend".to_string()),
            initial_prompt: Some("Handle SSE lagged events".to_string()),
        };

        let encoded = serde_json::to_string(&config).unwrap();
        let decoded: crate::storage::PersistedAgentConfig = serde_json::from_str(&encoded).unwrap();

        assert!(
            decoded.name.is_none(),
            "expected blank persisted name {:?} to deserialize as None",
            raw_name
        );
        assert_eq!(
            decoded.description.as_deref(),
            Some("SSE resync + chat/timeline event handling")
        );
    }
}

#[tokio::test]
async fn test_add_qa_worker_rejects_invalid_cli() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-invalid-qa-cli");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-qa-cli-test",
        temp_dir.to_str().unwrap(),
    ));

    let body = serde_json::json!({
        "specialization": "ui",
        "cli": "invalid-command"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-qa-cli-test/qa-workers")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let error_msg = response_json.get("error").unwrap().as_str().unwrap();
    assert!(
        error_msg.contains("Invalid CLI"),
        "Error should mention invalid CLI: {}",
        error_msg
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_add_qa_worker_rejects_invalid_specialization() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-invalid-qa-specialization");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-qa-specialization",
        temp_dir.to_str().unwrap(),
    ));

    let body = serde_json::json!({
        "specialization": "performance"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-qa-specialization/qa-workers")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let error_msg = response_json.get("error").unwrap().as_str().unwrap();
    assert!(
        error_msg.contains("Invalid QA specialization"),
        "Error should mention invalid specialization: {}",
        error_msg
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_add_qa_worker_rejects_path_traversal_session_id() {
    let app = setup_test_app().await;

    let body = serde_json::json!({
        "specialization": "ui"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/..evil/qa-workers")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let error_msg = response_json.get("error").unwrap().as_str().unwrap();
    assert!(
        error_msg.contains("Invalid session ID"),
        "Error should mention invalid session ID: {}",
        error_msg
    );
}

#[tokio::test]
async fn test_add_qa_worker_valid_request_reaches_controller() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-valid-qa-worker");
    let _ = std::fs::create_dir_all(&temp_dir);

    let mut session = make_test_session("session-qa-valid", temp_dir.to_str().unwrap());
    session.agents.push(AgentInfo {
        work_state: None,
        transcript_spawned_at: None,
        provider_session_id: None,
        transcript_session_id: None,
        id: "session-qa-valid-evaluator".to_string(),
        role: AgentRole::Evaluator,
        status: AgentStatus::Running,
        config: AgentConfig::default(),
        parent_id: None,
        role_definition_id: None,
        role_definition_version: None,
        commit_sha: None,
        base_commit_sha: None,
    });
    controller.read().insert_test_session(session);

    let body = serde_json::json!({
        "specialization": "a11y",
        "cli": "cursor"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-qa-valid/qa-workers")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_ne!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "Valid QA worker request should pass handler validation and reach controller logic"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

// --- PersistedSession serde tests ---

#[test]
fn test_persisted_session_serializes_default_cli() {
    let session = PersistedSession {
        id: "test-session".to_string(),
        name: Some("Test Session".to_string()),
        color: Some("#7aa2f7".to_string()),
        session_type: SessionTypeInfo::Hive { worker_count: 2 },
        project_path: "/tmp/test".to_string(),
        created_at: chrono::Utc::now(),
        last_activity_at: None,
        agents: vec![],
        state: "Running".to_string(),
        default_cli: "codex".to_string(),
        default_model: None, // Absent model is valid; launch falls back to the CLI default
        default_principal_cli: None,
        default_principal_model: None,
        default_principal_flags: Vec::new(),
        execution_policy: crate::domain::HiveExecutionPolicy::default(),
        qa_workers: Vec::new(),
        max_qa_iterations: test_default_max_qa_iterations(),
        qa_timeout_secs: 300,
        qa_inconclusive_at: None,
        auth_strategy: String::new(),
        worktree_path: None,
        worktree_branch: None,
        no_git: false,
    };

    let json = serde_json::to_string(&session).unwrap();
    let deserialized: PersistedSession = serde_json::from_str(&json).unwrap();

    assert_eq!(deserialized.default_cli, "codex");
    assert_eq!(deserialized.default_model, None);
    assert_eq!(deserialized.name, Some("Test Session".to_string()));
    assert_eq!(deserialized.color, Some("#7aa2f7".to_string()));
}

#[test]
fn test_persisted_session_legacy_json_defaults_to_claude() {
    // Legacy JSON without default_cli or default_model fields
    // should deserialize with serde(default) fallbacks
    let json = r#"{
        "id": "legacy-session",
        "session_type": {"Hive": {"worker_count": 3}},
        "project_path": "/tmp/legacy",
        "created_at": "2024-01-01T00:00:00Z",
        "agents": [],
        "state": "Completed"
    }"#;

    let session: PersistedSession = serde_json::from_str(json).unwrap();

    assert_eq!(
        session.default_cli, "claude",
        "Legacy sessions without default_cli should fallback to 'claude'"
    );
    assert_eq!(
        session.default_model, None,
        "Legacy sessions without default_model should fallback to None"
    );
    assert_eq!(session.name, None);
    assert_eq!(session.color, None);
    assert_eq!(session.max_qa_iterations, DEFAULT_MAX_QA_ITERATIONS);
    assert_eq!(session.qa_timeout_secs, 300);
}

// --- Fusion mode smoke tests ---

#[test]
fn planner_task_line_prompts_emit_safe_examples_and_priority_tokens() {
    let [fusion, debate, hive, swarm, hive_smoke, swarm_smoke] =
        SessionController::planner_task_line_prompts_for_test();
    let allowed_brackets =
        "Leading bracket tokens are optional and restricted to `[CRITICAL]`, `[HIGH]`, `[MEDIUM]`, `[MED]`, `[LOW]`, `[P1]`, `[P2]`, and `[P3]`; put free-form labels after `->`.";
    let correlated_t1 = format!("- [ ] [P{}] T{}:", 1, 1);
    let correlated_t2 = format!("- [ ] [P{}] T{}:", 2, 2);

    for (name, prompt) in [
        ("fusion", &fusion),
        ("debate", &debate),
        ("hive", &hive),
        ("swarm", &swarm),
    ] {
        let normalized_prompt = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            prompt.contains("- [ ] T1:"),
            "{name} prompt must emit a bracket-free T1 exemplar"
        );
        assert!(
            prompt.contains("- [ ] T2:"),
            "{name} prompt must emit a bracket-free T2 exemplar"
        );
        assert!(
            normalized_prompt.contains(allowed_brackets),
            "{name} prompt must state the leading-bracket allowlist"
        );
        assert!(
            !prompt.contains(&correlated_t1) && !prompt.contains(&correlated_t2),
            "{name} prompt must not correlate bracket and task indices"
        );
    }

    fn emitted_priorities(prompt: &str) -> Vec<&str> {
        prompt
            .lines()
            .filter_map(|line| {
                line.strip_prefix("- [ ] [")
                    .and_then(|rest| rest.split_once("] T"))
                    .map(|(priority, _)| priority)
            })
            .collect()
    }

    assert_eq!(
        emitted_priorities(&hive_smoke),
        ["HIGH", "MEDIUM", "LOW", "LOW"]
    );
    assert_eq!(
        emitted_priorities(&swarm_smoke),
        ["HIGH", "MEDIUM", "LOW", "LOW"]
    );
}

#[tokio::test]
async fn test_launch_fusion_success() {
    let app = setup_test_app().await;

    let body = serde_json::json!({
        "project_path": std::env::temp_dir().to_str().unwrap(),
        "task_description": "Implement feature X",
        "variants": [
            { "name": "variant-a" },
            { "name": "variant-b" }
        ]
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/fusion")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    let status = response.status();
    assert!(
        status == StatusCode::CREATED || status == StatusCode::INTERNAL_SERVER_ERROR,
        "launch should either create the session or fail at PTY/worktree setup, got {status}"
    );
}

#[tokio::test]
async fn test_launch_debate_success() {
    let app = setup_test_app().await;

    let body = serde_json::json!({
        "project_path": std::env::temp_dir().to_str().unwrap(),
        "topic": "Should we adopt approach X?",
        "rounds": 2,
        "debaters": [
            { "name": "affirmative", "stance": "Argue for approach X" },
            { "name": "negative", "stance": "Argue against approach X" }
        ]
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/debate")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    let status = response.status();
    assert!(
        status == StatusCode::CREATED || status == StatusCode::INTERNAL_SERVER_ERROR,
        "launch should either create the session or fail at PTY/worktree setup, got {status}"
    );
}

#[tokio::test]
async fn test_create_hive_accepts_per_worker_model_overrides() {
    let (app, controller) = setup_test_app_with_controller().await;
    let temp_dir = TempDir::new().unwrap();

    let body = serde_json::json!({
        "project_path": temp_dir.path().to_string_lossy(),
        "mode": "hive",
        "objective": "Implement feature X",
        "default_cli": "claude",
        "default_model": "opus",
        "workers": [
            {
                "cli": "codex",
                "model": "gpt-5.5",
                "flags": [],
                "label": "Codex worker"
            },
            {
                "cli": "claude",
                "model": "sonnet",
                "flags": [],
                "label": "Claude worker"
            }
        ],
        "smoke_test": true
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    let status = response.status();
    assert!(
        status == StatusCode::CREATED || status == StatusCode::INTERNAL_SERVER_ERROR,
        "launch should either create the session or fail at PTY/worktree setup, got {status}"
    );
    if status == StatusCode::CREATED {
        let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let launch_response: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        let session_id = launch_response
            .get("session_id")
            .and_then(|value| value.as_str())
            .expect("launch response includes session_id");
        let session = controller
            .read()
            .get_session(session_id)
            .expect("created hive session should be stored");
        assert_eq!(session.default_cli, "claude");
        assert_eq!(session.default_model.as_deref(), Some("opus"));
        let workers: Vec<_> = session
            .agents
            .iter()
            .filter(|agent| matches!(agent.role, AgentRole::Worker { .. }))
            .collect();
        assert_eq!(workers.len(), 2);
        let codex_worker = workers
            .iter()
            .find(|worker| worker.config.cli == "codex")
            .expect("codex worker should be present");
        assert_eq!(codex_worker.config.model.as_deref(), Some("gpt-5.5"));
        let claude_worker = workers
            .iter()
            .find(|worker| worker.config.cli == "claude")
            .expect("Claude worker should be present");
        assert_eq!(claude_worker.config.model.as_deref(), Some("sonnet"));
    }
}

#[tokio::test]
async fn test_create_hive_with_evaluator_config_propagates_to_evaluator() {
    let (app, controller) = setup_test_app_with_controller().await;
    let temp_dir = TempDir::new().unwrap();

    let body = serde_json::json!({
        "project_path": temp_dir.path().to_string_lossy(),
        "mode": "hive",
        "objective": "Verify evaluator config launch contract",
        "worker_count": 1,
        "default_cli": "claude",
        "default_model": "opus",
        "with_evaluator": true,
        "evaluator_config": {
            "cli": "codex",
            "model": "gpt-5.5",
            "flags": ["--search"],
            "label": "Config evaluator"
        },
        "smoke_test": true
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    let status = response.status();
    assert!(
        status == StatusCode::CREATED || status == StatusCode::INTERNAL_SERVER_ERROR,
        "launch should either create the session or fail at PTY/worktree setup, got {status}"
    );
    if status == StatusCode::CREATED {
        let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let launch_response: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        let session_id = launch_response
            .get("session_id")
            .and_then(|value| value.as_str())
            .expect("launch response includes session_id");

        let session = controller
            .read()
            .get_session(session_id)
            .expect("created hive session should be stored");
        let evaluator = session
            .agents
            .iter()
            .find(|agent| matches!(agent.role, AgentRole::Evaluator))
            .expect("hive session should launch evaluator from evaluator_config");
        assert_eq!(evaluator.config.cli, "codex");
        assert_eq!(evaluator.config.model.as_deref(), Some("gpt-5.5"));
        assert_eq!(evaluator.config.flags, vec!["--search".to_string()]);
        assert_eq!(evaluator.config.label.as_deref(), Some("Config evaluator"));
        assert_eq!(
            session.state,
            SessionState::QaInProgress { iteration: None }
        );

        controller.write().close_session(session_id).unwrap();
    }
}

#[tokio::test]
async fn http_hive_qa_defaults_on_and_explicit_false_opts_out() {
    for requested in [None, Some(false)] {
        let (app, controller) = setup_test_app_with_controller().await;
        let temp_dir = TempDir::new().unwrap();
        init_git_repo_for_launch_fixture(temp_dir.path());
        let mut body = serde_json::json!({
            "project_path": temp_dir.path().to_string_lossy(),
            "mode": "hive",
            "objective": "Check QA default",
            "worker_count": 1,
            "default_cli": "claude",
            "smoke_test": true,
        });
        if let Some(enabled) = requested {
            body["with_evaluator"] = serde_json::json!(enabled);
            body["evaluator_cli"] = serde_json::json!("codex");
        }

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/sessions")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(status, StatusCode::CREATED, "{}", String::from_utf8_lossy(&bytes));
        let launched: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let session_id = launched["session_id"].as_str().unwrap();
        let session = controller.read().get_session(session_id).unwrap();
        assert_eq!(
            session
                .agents
                .iter()
                .any(|agent| matches!(agent.role, AgentRole::Evaluator)),
            requested.unwrap_or(true),
        );
        controller.write().close_session(session_id).unwrap();
    }
}

#[tokio::test]
async fn test_launch_swarm_accepts_model_capable_configs() {
    let (app, controller) = setup_test_app_with_controller().await;
    let temp_dir = TempDir::new().unwrap();

    let body = serde_json::json!({
        "project_path": temp_dir.path().to_string_lossy(),
        "task_description": "Investigate the feature",
        "planner_count": 1,
        "default_cli": "codex",
        "default_model": "gpt-5.5",
        "queen_config": {
            "cli": "claude",
            "model": "opus",
            "flags": []
        },
        "planner_config": {
            "cli": "claude",
            "model": "sonnet",
            "flags": []
        },
        "workers_per_planner": [
            {
                "cli": "codex",
                "model": "gpt-5.5",
                "flags": []
            }
        ]
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/swarm")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    let status = response.status();
    assert!(
        status == StatusCode::CREATED || status == StatusCode::INTERNAL_SERVER_ERROR,
        "launch should either create the session or fail at PTY/worktree setup, got {status}"
    );
    if status == StatusCode::CREATED {
        let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let launch_response: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        let session_id = launch_response
            .get("session_id")
            .and_then(|value| value.as_str())
            .expect("launch response includes session_id");
        let session = controller
            .read()
            .get_session(session_id)
            .expect("created swarm session should be stored");
        assert_eq!(session.default_cli, "codex");
        assert_eq!(session.default_model.as_deref(), Some("gpt-5.5"));
        let queen = session
            .agents
            .iter()
            .find(|agent| matches!(agent.role, AgentRole::Queen))
            .expect("swarm session should include queen");
        assert_eq!(queen.config.cli, "claude");
        assert_eq!(queen.config.model.as_deref(), Some("opus"));
        let planners_path = temp_dir
            .path()
            .join(".hive-manager")
            .join(session_id)
            .join("swarm-planners.json");
        let planners_json = std::fs::read_to_string(planners_path).unwrap();
        let planners: Vec<serde_json::Value> = serde_json::from_str(&planners_json).unwrap();
        let planner_config = planners[0].get("config").unwrap();
        assert_eq!(
            planner_config.get("cli").and_then(|value| value.as_str()),
            Some("claude")
        );
        assert_eq!(
            planner_config.get("model").and_then(|value| value.as_str()),
            Some("sonnet")
        );
        let worker_config = planners[0]
            .get("workers")
            .and_then(|workers| workers.as_array())
            .and_then(|workers| workers.first())
            .unwrap();
        assert_eq!(
            worker_config.get("cli").and_then(|value| value.as_str()),
            Some("codex")
        );
        assert_eq!(
            worker_config.get("model").and_then(|value| value.as_str()),
            Some("gpt-5.5")
        );
    }
}

#[tokio::test]
async fn test_launch_swarm_rejects_explicit_empty_workers_per_planner() {
    let app = setup_test_app().await;
    let temp_dir = TempDir::new().unwrap();

    let body = serde_json::json!({
        "project_path": temp_dir.path().to_string_lossy(),
        "task_description": "Investigate the feature",
        "planner_count": 1,
        "workers_per_planner": []
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/swarm")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let error_msg = response_json.get("error").unwrap().as_str().unwrap();
    assert!(
        error_msg.contains("workers_per_planner cannot be empty"),
        "Error should mention empty workers_per_planner: {error_msg}"
    );
}

#[tokio::test]
async fn test_launch_solo_cursor_respects_tool_guard() {
    const GUARD_DISABLED_CHILD: &str = "HM_TEST_SOLO_CURSOR_GUARD_DISABLED_CHILD";
    let guard_disabled = std::env::var_os(GUARD_DISABLED_CHILD).is_some();
    if guard_disabled {
        assert_eq!(
            crate::guard::initialize_launch_mode(),
            crate::guard::GuardMode::Disabled
        );
    }

    let app = setup_test_app().await;
    let temp_dir = TempDir::new().unwrap();
    if guard_disabled {
        // Stop at worktree setup so the fixture never launches Cursor.
        std::fs::write(temp_dir.path().join(".hive-manager"), b"worktree fixture").unwrap();
    }

    let body = serde_json::json!({
        "project_path": temp_dir.path().to_string_lossy(),
        "task_description": "Investigate the issue",
        "cli": "cursor",
        "model": "composer-2.5"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/solo")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    if guard_disabled {
        let status = response.status();
        assert!(
            status == StatusCode::CREATED || status == StatusCode::INTERNAL_SERVER_ERROR,
            "with the guard off, Cursor should pass launch validation, got {status}"
        );
        return;
    }

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(
        response_json["error"].as_str(),
        Some("Cursor has no supported PreToolUse attachment while the tool guard is enabled")
    );

    // Launch mode is latched per process. Exercise the operator override in an
    // isolated test process without changing the parent test environment.
    let test = module_path!().split_once("::").unwrap().1;
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .arg("--exact")
        .arg(format!("{test}::test_launch_solo_cursor_respects_tool_guard"))
        .env(GUARD_DISABLED_CHILD, "1")
        .env("HIVE_TOOL_GUARD", "off")
        .env("GIT_CEILING_DIRECTORIES", std::env::temp_dir())
        .stdin(std::process::Stdio::null());
    crate::process::hide_std_console_window(&mut child);
    let output = child.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn test_launch_solo_with_evaluator_uses_solo_defaults() {
    let (app, controller) = setup_test_app_with_controller().await;
    let temp_dir = TempDir::new().unwrap();

    let body = serde_json::json!({
        "project_path": temp_dir.path().to_string_lossy(),
        "task_description": "Investigate evaluator wiring",
        "cli": "claude",
        "model": "opus",
        "evaluator_cli": "codex"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/solo")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    let status = response.status();
    assert!(
        status == StatusCode::CREATED || status == StatusCode::INTERNAL_SERVER_ERROR,
        "launch should either create the session or fail at PTY/worktree setup, got {status}"
    );
    if status == StatusCode::CREATED {
        let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let launch_response: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        let session_id = launch_response
            .get("session_id")
            .and_then(|value| value.as_str())
            .unwrap();

        let session = controller.read().get_session(session_id).unwrap();
        match &session.session_type {
            SessionType::Solo { cli, model } => {
                assert_eq!(cli, "claude");
                assert_eq!(model.as_deref(), Some("opus"));
            }
            other => panic!("expected solo session type, got {:?}", other),
        }
        assert_eq!(
            session.state,
            SessionState::QaInProgress { iteration: None }
        );
        assert_eq!(session.agents.len(), 2);

        let evaluator = session
            .agents
            .iter()
            .find(|agent| matches!(agent.role, AgentRole::Evaluator))
            .unwrap();
        assert_eq!(evaluator.config.cli, "codex");
        assert_eq!(evaluator.config.model.as_deref(), Some("gpt-5.5"));

        let prompt_path = temp_dir
            .path()
            .join(".hive-manager")
            .join(session_id)
            .join("prompts")
            .join("evaluator-prompt.md");
        let prompt = std::fs::read_to_string(prompt_path).expect("read evaluator prompt");
        assert!(prompt.contains("sleep 1200"));
        assert!(prompt.contains("sleep 480"));

        controller.write().close_session(session_id).unwrap();
    }
}

#[tokio::test]
async fn http_solo_qa_defaults_on_and_explicit_false_opts_out() {
    for requested in [None, Some(false)] {
        let (app, controller) = setup_test_app_with_controller().await;
        let temp_dir = TempDir::new().unwrap();
        init_git_repo_for_launch_fixture(temp_dir.path());
        let mut body = serde_json::json!({
            "project_path": temp_dir.path().to_string_lossy(),
            "task_description": "Check solo QA default",
            "cli": "claude",
        });
        if let Some(enabled) = requested {
            body["with_evaluator"] = serde_json::json!(enabled);
            body["evaluator_cli"] = serde_json::json!("codex");
        }

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/sessions/solo")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(status, StatusCode::CREATED, "{}", String::from_utf8_lossy(&bytes));
        let launched: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let session_id = launched["session_id"].as_str().unwrap();
        let session = controller.read().get_session(session_id).unwrap();
        assert_eq!(
            session
                .agents
                .iter()
                .any(|agent| matches!(agent.role, AgentRole::Evaluator)),
            requested.unwrap_or(true),
        );
        controller.write().close_session(session_id).unwrap();
    }
}

/// #175(a) T14 — the headline fix. An evaluator-backed session must finish
/// launching in `Running` with NO QA clock armed. Before this, launch went
/// straight to `QaInProgress` and started a 300s timer, so any session whose
/// first milestone took longer than the timeout was deterministically poisoned
/// to `QaInconclusive` with a BLOCKED verdict for work never submitted.
#[tokio::test]
async fn launch_with_evaluator_stays_running_and_does_not_arm_the_qa_clock() {
    let (app, controller) = setup_test_app_with_controller().await;
    let temp_dir = TempDir::new().unwrap();
    init_git_repo_for_launch_fixture(temp_dir.path());

    let body = serde_json::json!({
        "project_path": temp_dir.path().to_string_lossy(),
        "task_description": "Ship a milestone",
        "cli": "codex",
        "evaluator_cli": "codex"
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/solo")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    // Unconditional: the older evaluator-launch tests guarded their assertions
    // behind `if status == CREATED`, and without a git fixture the launch 500s,
    // so those assertions never actually ran.
    assert_eq!(response.status(), StatusCode::CREATED);

    let launch: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let session_id = launch["session_id"].as_str().unwrap();

    let session = controller.read().get_session(session_id).unwrap();
    assert!(
        session
            .agents
            .iter()
            .any(|a| matches!(a.role, AgentRole::Evaluator)),
        "precondition: the session must actually be evaluator-backed"
    );
    assert_eq!(
        session.state,
        SessionState::Running,
        "an evaluator-backed launch must not enter a QA state"
    );
    assert!(
        !controller.read().qa_timeout_armed(session_id),
        "the QA clock must not be armed before a milestone is submitted"
    );

    // NB: a verdict posted now WOULD be accepted, because `post_verdict`
    // self-heals a Running evaluator-backed session into a QA window. That is
    // deliberate — it rescues sessions whose peer watcher never started — so it
    // is not asserted against here. `milestone_ready_opens_the_qa_window_...`
    // covers the normal handoff path.

    controller.write().close_session(session_id).unwrap();
}

/// #175(a) T17. The milestone handoff is what opens the QA window and starts the
/// clock.
#[tokio::test]
async fn milestone_ready_opens_the_qa_window_and_arms_the_clock() {
    let (app, controller) = setup_test_app_with_controller().await;
    let temp_dir = TempDir::new().unwrap();
    init_git_repo_for_launch_fixture(temp_dir.path());

    let body = serde_json::json!({
        "project_path": temp_dir.path().to_string_lossy(),
        "task_description": "Ship a milestone",
        "cli": "codex",
        "evaluator_cli": "codex"
    });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/solo")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let launch: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let session_id = launch["session_id"].as_str().unwrap().to_string();

    assert!(!controller.read().qa_timeout_armed(&session_id));

    let handoff = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/milestone-ready", session_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(handoff.status(), StatusCode::OK);

    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::QaInProgress { iteration: None },
        "the handoff must open the QA window"
    );
    assert!(
        controller.read().qa_timeout_armed(&session_id),
        "the handoff must arm the QA clock"
    );

    // Proof the window is genuinely open: a verdict is now accepted.
    let verdict = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/qa/verdict", session_id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"verdict":"PASS"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(verdict.status(), StatusCode::OK);

    controller.write().close_session(&session_id).unwrap();
}

/// #175(a) T18 — THE TRAP, plus the latent iteration-loss bug.
///
/// When the rostered Evaluator has no live PTY, `on_milestone_ready` takes the
/// respawn branch and early-returns. That branch used to rely on
/// `launch_evaluator`'s tail to transition and arm the clock; now that spawning
/// an Evaluator no longer opens a QA window, the branch must do it itself.
/// Without this the spurious-timeout bug is merely traded for a
/// never-times-out bug.
///
/// The iteration assertion pins the second half: `launch_evaluator` writes
/// `SpawningEvaluator` before its tail read the state back, so a respawn from
/// `QaFailed { iteration: 2 }` used to reset the counter to `None` and defeat the
/// max-retries ceiling.
#[tokio::test]
async fn milestone_ready_respawn_branch_arms_qa_and_preserves_iteration() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, _state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("respawn-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();
    init_git_repo_for_launch_fixture(temp_dir.path());

    let mut session = make_test_session(&session_id, temp_dir.path().to_str().unwrap());
    session.state = SessionState::QaFailed { iteration: 2 };
    // Rostered Evaluator with NO registered PTY -> is_alive() is false -> the
    // dead-evaluator respawn branch.
    session.agents.push(AgentInfo {
        work_state: None,
        transcript_spawned_at: None,
        provider_session_id: None,
        transcript_session_id: None,
        id: format!("{}-evaluator", session_id),
        role: AgentRole::Evaluator,
        status: AgentStatus::Running,
        config: AgentConfig {
            cli: "claude".to_string(),
            ..AgentConfig::default()
        },
        parent_id: None,
        role_definition_id: None,
        role_definition_version: None,
        commit_sha: None,
        base_commit_sha: None,
    });
    controller.write().insert_test_session(session);

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/milestone-ready", session_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::QaInProgress { iteration: Some(2) },
        "the respawn branch must open a QA window AND carry the iteration forward"
    );
    assert!(
        controller.read().qa_timeout_armed(&session_id),
        "the respawn branch must arm the QA clock"
    );
}

/// #175(c). `QaInconclusive` locked out worker spawning entirely, which is what
/// made the field session permanently uncapped-at-3.
#[tokio::test]
async fn workers_can_be_added_while_qa_is_inconclusive() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, _state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("inconclusive-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();
    init_git_repo_for_launch_fixture(temp_dir.path());

    let mut session = make_test_session(&session_id, temp_dir.path().to_str().unwrap());
    session.state = SessionState::QaInconclusive;
    controller.write().insert_test_session(session);

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/workers", session_id))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"role_type":"backend","cli":"claude","initial_task":"fix it"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        res.status(),
        StatusCode::CREATED,
        "QaInconclusive must not lock out worker spawning"
    );
}

/// #175(a) + #176. With the launch state now `Running`, the operator override
/// must still be reachable for an evaluator-backed session — otherwise the fix
/// ships a session that can never complete (completion demands QaPassed).
#[tokio::test]
async fn force_pass_is_allowed_before_the_milestone_handoff() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, _state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("pre-handoff-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();

    let mut session = make_test_session(&session_id, temp_dir.path().to_str().unwrap());
    session.state = SessionState::Running;
    session.agents.push(AgentInfo {
        work_state: None,
        transcript_spawned_at: None,
        provider_session_id: None,
        transcript_session_id: None,
        id: format!("{}-evaluator", session_id),
        role: AgentRole::Evaluator,
        status: AgentStatus::Running,
        config: AgentConfig::default(),
        parent_id: None,
        role_definition_id: None,
        role_definition_version: None,
        commit_sha: None,
        base_commit_sha: None,
    });
    controller.write().insert_test_session(session);

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/qa/force-pass", session_id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"confirm":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::QaPassed
    );
}

/// The widening above must stay conditioned on the session actually being
/// evaluator-backed. A swarm forced into `QaPassed` permanently loses
/// `add_planner`.
#[tokio::test]
async fn force_pass_still_rejected_for_a_running_session_without_an_evaluator() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, _state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("no-eval-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();

    let mut session = make_test_session(&session_id, temp_dir.path().to_str().unwrap());
    session.state = SessionState::Running;
    controller.write().insert_test_session(session);

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/qa/force-pass", session_id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"confirm":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::Running
    );
}

fn make_inconclusive_qa_session(
    session_id: &str,
    project_path: &Path,
    prior_iteration: Option<u8>,
) -> Session {
    let mut session = make_test_session(session_id, project_path.to_str().unwrap());
    session.state = SessionState::QaInconclusive;
    session.qa_inconclusive_at = Some(QaInconclusiveCheckpoint {
        at: chrono::Utc::now() - chrono::Duration::minutes(1),
        prior_iteration,
    });
    session.agents.push(make_test_agent(
        &format!("{session_id}-evaluator"),
        AgentRole::Evaluator,
    ));
    session
}

async fn post_qa_reentry_milestone(app: &axum::Router, session_id: &str) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{session_id}/milestone-ready"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

/// #179: a live HTTP milestone after inconclusive must reopen QA and report the
/// new state to the Queen. The fixture deliberately has no checkpoint, covering
/// the legacy-session rule as well.
#[tokio::test]
async fn milestone_ready_on_an_inconclusive_session_is_logged_not_silent() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("qa-reentry-legacy-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();

    let mut session = make_inconclusive_qa_session(&session_id, temp_dir.path(), Some(1));
    session.qa_inconclusive_at = None;
    controller.write().insert_test_session(session);
    register_live_pty(&state, &format!("{session_id}-evaluator"), AgentRole::Evaluator);

    let res = post_qa_reentry_milestone(&app, &session_id).await;
    assert_eq!(res.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap(),
    )
    .unwrap();
    assert_eq!(body["action"], "milestone-ready");
    assert_eq!(body["new_state"], "QaInProgress { iteration: Some(1) }");
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::QaInProgress { iteration: Some(1) }
    );
    assert!(
        controller.read().qa_timeout_armed(&session_id),
        "legacy HTTP re-entry must arm the QA clock"
    );
}

#[tokio::test]
async fn inconclusive_http_milestone_advances_iteration_and_arms_clock() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("qa-reentry-{}", uuid::Uuid::new_v4());
    let project = TempDir::new().unwrap();
    let mut session = make_test_session(&session_id, project.path().to_str().unwrap());
    session.state = SessionState::QaInProgress { iteration: Some(2) };
    session.agents.push(make_test_agent(
        &format!("{session_id}-evaluator"),
        AgentRole::Evaluator,
    ));
    controller.write().insert_test_session(session);
    register_live_pty(&state, &format!("{session_id}-evaluator"), AgentRole::Evaluator);

    controller.read().on_qa_timeout(&session_id).unwrap();
    let timed_out = controller.read().get_session(&session_id).unwrap();
    assert_eq!(timed_out.state, SessionState::QaInconclusive);
    assert_eq!(
        timed_out.qa_inconclusive_at.unwrap().prior_iteration,
        Some(2)
    );
    assert!(!controller.read().qa_timeout_armed(&session_id));
    let response = post_qa_reentry_milestone(&app, &session_id).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::QaInProgress { iteration: Some(3) }
    );
    assert!(controller.read().qa_timeout_armed(&session_id));
}

/// G-stale-milestone: the real watcher entry must reject an unchanged file. A
/// checkpoint one second after its mtime makes the ordering deterministic on
/// filesystems with coarse timestamp precision.
#[tokio::test]
async fn inconclusive_watcher_refire_of_unchanged_file_stays_inconclusive() {
    let storage_dir = TempDir::new().unwrap();
    let (_app, controller, _storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("qa-stale-file-{}", uuid::Uuid::new_v4());
    let project = TempDir::new().unwrap();
    let signal = project
        .path()
        .join(".hive-manager")
        .join(&session_id)
        .join("peer")
        .join("milestone-ready.json");
    std::fs::create_dir_all(signal.parent().unwrap()).unwrap();
    std::fs::write(&signal, b"same milestone").unwrap();
    let file_mtime = chrono::DateTime::<chrono::Utc>::from(
        std::fs::metadata(&signal).unwrap().modified().unwrap(),
    );
    let mut session = make_inconclusive_qa_session(&session_id, project.path(), Some(1));
    session.qa_inconclusive_at = Some(QaInconclusiveCheckpoint {
        at: file_mtime + chrono::Duration::seconds(1),
        prior_iteration: Some(1),
    });
    controller.write().insert_test_session(session);
    register_live_pty(&state, &format!("{session_id}-evaluator"), AgentRole::Evaluator);

    for _ in 0..2 {
        controller
            .read()
            .on_milestone_ready_from_file(&session_id, &signal)
            .unwrap();
        assert_eq!(
            controller.read().get_session(&session_id).unwrap().state,
            SessionState::QaInconclusive
        );
        assert!(!controller.read().qa_timeout_armed(&session_id));
    }
}

#[tokio::test]
async fn inconclusive_watcher_without_legacy_checkpoint_stays_inconclusive() {
    let storage_dir = TempDir::new().unwrap();
    let (_app, controller, _storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("qa-legacy-file-{}", uuid::Uuid::new_v4());
    let project = TempDir::new().unwrap();
    let signal = project.path().join("milestone-ready.json");
    std::fs::write(&signal, b"legacy milestone").unwrap();
    let mut session = make_inconclusive_qa_session(&session_id, project.path(), Some(1));
    session.qa_inconclusive_at = None;
    controller.write().insert_test_session(session);
    register_live_pty(&state, &format!("{session_id}-evaluator"), AgentRole::Evaluator);

    controller
        .read()
        .on_milestone_ready_from_file(&session_id, &signal)
        .unwrap();
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::QaInconclusive
    );
    assert!(!controller.read().qa_timeout_armed(&session_id));
}

#[tokio::test]
async fn inconclusive_http_reentry_stops_at_qa_iteration_ceiling() {
    use crate::session::{SessionStateKind, TransitionTrigger};

    assert!(crate::session::transitions::has_rule(
        SessionStateKind::QaInconclusive,
        SessionStateKind::QaMaxRetriesExceeded,
        TransitionTrigger::MilestoneReady,
    ));
    assert_eq!(
        crate::session::transitions::trigger_for(
            SessionStateKind::QaInconclusive,
            SessionStateKind::QaMaxRetriesExceeded,
        ),
        Some(TransitionTrigger::MilestoneReady),
        "the controller derives the first rule's trigger for this state pair",
    );
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("qa-reentry-ceiling-{}", uuid::Uuid::new_v4());
    let project = TempDir::new().unwrap();
    controller.write().insert_test_session(make_inconclusive_qa_session(
        &session_id,
        project.path(),
        Some(DEFAULT_MAX_QA_ITERATIONS),
    ));
    register_live_pty(&state, &format!("{session_id}-evaluator"), AgentRole::Evaluator);

    let response = post_qa_reentry_milestone(&app, &session_id).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::QaMaxRetriesExceeded
    );
    assert!(!controller.read().qa_timeout_armed(&session_id));
}

#[tokio::test]
async fn milestone_ready_keeps_prince_and_terminal_qa_states_pinned() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, _state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let project = TempDir::new().unwrap();

    for (index, pinned_state) in [
        SessionState::PrinceRemediation,
        SessionState::QaPassed,
        SessionState::QaMaxRetriesExceeded,
    ]
    .into_iter()
    .enumerate()
    {
        let session_id = format!("qa-pinned-{index}-{}", uuid::Uuid::new_v4());
        let mut session = make_test_session(&session_id, project.path().to_str().unwrap());
        session.state = pinned_state.clone();
        controller.write().insert_test_session(session);

        let response = post_qa_reentry_milestone(&app, &session_id).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            controller.read().get_session(&session_id).unwrap().state,
            pinned_state
        );
        assert!(!controller.read().qa_timeout_armed(&session_id));
    }
}

#[tokio::test]
async fn inconclusive_reentry_rotates_old_qa_verdict_before_new_window() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("qa-reentry-rotation-{}", uuid::Uuid::new_v4());
    let project = TempDir::new().unwrap();
    let peer_dir = project.path().join(".hive-manager").join(&session_id).join("peer");
    std::fs::create_dir_all(&peer_dir).unwrap();
    let old_verdict = peer_dir.join("qa-verdict.json");
    std::fs::write(&old_verdict, b"old BLOCKED verdict").unwrap();
    controller.write().insert_test_session(make_inconclusive_qa_session(
        &session_id,
        project.path(),
        Some(1),
    ));
    register_live_pty(&state, &format!("{session_id}-evaluator"), AgentRole::Evaluator);

    assert_eq!(post_qa_reentry_milestone(&app, &session_id).await.status(), StatusCode::OK);
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::QaInProgress { iteration: Some(2) }
    );
    assert!(!old_verdict.exists(), "old verdict must leave the active path");
    let rotated: Vec<_> = std::fs::read_dir(&peer_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("qa-verdict.inconclusive-")
        })
        .collect();
    assert_eq!(rotated.len(), 1);
    assert_eq!(std::fs::read(&rotated[0]).unwrap(), b"old BLOCKED verdict");
}

#[tokio::test]
async fn first_qa_inconclusive_checkpoint_enforces_one_iteration_ceiling() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("qa-first-ceiling-{}", uuid::Uuid::new_v4());
    let project = TempDir::new().unwrap();
    let mut session = make_test_session(&session_id, project.path().to_str().unwrap());
    session.state = SessionState::QaInProgress { iteration: None };
    session.max_qa_iterations = 1;
    session.agents.push(make_test_agent(
        &format!("{session_id}-evaluator"),
        AgentRole::Evaluator,
    ));
    controller.write().insert_test_session(session);
    register_live_pty(&state, &format!("{session_id}-evaluator"), AgentRole::Evaluator);

    controller.read().on_qa_timeout(&session_id).unwrap();
    let inconclusive = controller.read().get_session(&session_id).unwrap();
    assert_eq!(inconclusive.state, SessionState::QaInconclusive);
    assert_eq!(
        inconclusive.qa_inconclusive_at.unwrap().prior_iteration,
        Some(1)
    );

    assert_eq!(post_qa_reentry_milestone(&app, &session_id).await.status(), StatusCode::OK);
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::QaMaxRetriesExceeded
    );
    assert!(!controller.read().qa_timeout_armed(&session_id));
}

#[tokio::test]
async fn first_qa_timer_checkpoint_reenters_at_iteration_two() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("qa-first-timer-{}", uuid::Uuid::new_v4());
    let project = TempDir::new().unwrap();
    let mut session = make_test_session(&session_id, project.path().to_str().unwrap());
    session.state = SessionState::QaInProgress { iteration: None };
    session.agents.push(make_test_agent(
        &format!("{session_id}-evaluator"),
        AgentRole::Evaluator,
    ));
    controller.write().insert_test_session(session);
    register_live_pty(&state, &format!("{session_id}-evaluator"), AgentRole::Evaluator);
    controller.read().start_qa_timeout(&session_id, 0);

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if controller.read().get_session(&session_id).unwrap().state
                == SessionState::QaInconclusive
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the armed QA timer must fire");
    assert_eq!(
        controller
            .read()
            .get_session(&session_id)
            .unwrap()
            .qa_inconclusive_at
            .unwrap()
            .prior_iteration,
        Some(1)
    );

    assert_eq!(post_qa_reentry_milestone(&app, &session_id).await.status(), StatusCode::OK);
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::QaInProgress { iteration: Some(2) }
    );
}

#[tokio::test]
async fn inconclusive_reentry_archives_blocked_prince_verdict() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("qa-prince-rotation-{}", uuid::Uuid::new_v4());
    let project = TempDir::new().unwrap();
    let peer_dir = project.path().join(".hive-manager").join(&session_id).join("peer");
    let mut session = make_test_session(&session_id, project.path().to_str().unwrap());
    session.state = SessionState::QaInProgress { iteration: Some(1) };
    session.agents.push(make_test_agent(
        &format!("{session_id}-evaluator"),
        AgentRole::Evaluator,
    ));
    session.agents.push(make_test_agent(&format!("{session_id}-prince"), AgentRole::Prince));
    controller.write().insert_test_session(session);
    register_live_pty(&state, &format!("{session_id}-evaluator"), AgentRole::Evaluator);

    let qa_fail = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{session_id}/qa/verdict"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"verdict":"FAIL","rationale":"needs remediation"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(qa_fail.status(), StatusCode::OK);
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::PrinceRemediation
    );
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{session_id}/prince/verdict"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"verdict":"BLOCKED","rationale":"needs remediation"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::QaInconclusive
    );
    let prince_verdict = peer_dir.join("prince-verdict.json");
    assert!(prince_verdict.exists(), "Prince must have written the old verdict");
    let old_prince_content = std::fs::read(&prince_verdict).unwrap();
    let qa_verdict = peer_dir.join("qa-verdict.json");
    assert!(qa_verdict.exists(), "Evaluator must have written the old verdict");

    assert_eq!(post_qa_reentry_milestone(&app, &session_id).await.status(), StatusCode::OK);
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::QaInProgress { iteration: Some(2) }
    );
    assert!(!qa_verdict.exists(), "old QA verdict must leave the live path");
    assert!(!prince_verdict.exists(), "old Prince verdict must leave the live path");
    let archived_prince: Vec<_> = std::fs::read_dir(&peer_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("prince-verdict.inconclusive-")
        })
        .collect();
    assert_eq!(archived_prince.len(), 1);
    assert_eq!(std::fs::read(&archived_prince[0]).unwrap(), old_prince_content);
}

#[tokio::test]
async fn inconclusive_respawn_rotates_verdicts_before_failed_launch() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, _state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("qa-dead-evaluator-{}", uuid::Uuid::new_v4());
    let project = TempDir::new().unwrap();
    let peer_dir = project.path().join(".hive-manager").join(&session_id).join("peer");
    std::fs::create_dir_all(&peer_dir).unwrap();
    let qa_verdict = peer_dir.join("qa-verdict.json");
    let prince_verdict = peer_dir.join("prince-verdict.json");
    std::fs::write(&qa_verdict, b"old QA verdict").unwrap();
    std::fs::write(&prince_verdict, b"old Prince verdict").unwrap();
    let prompt_file = project
        .path()
        .join(".hive-manager")
        .join(&session_id)
        .join("prompts")
        .join("evaluator-prompt.md");
    std::fs::create_dir_all(&prompt_file).unwrap();
    controller.write().insert_test_session(make_inconclusive_qa_session(
        &session_id,
        project.path(),
        Some(1),
    ));

    assert_eq!(
        post_qa_reentry_milestone(&app, &session_id).await.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "the prompt path occupied by a directory must fail the replacement launch"
    );
    assert!(!qa_verdict.exists(), "the old QA verdict must rotate before launch");
    assert!(!prince_verdict.exists(), "the old Prince verdict must rotate before launch");
    let archives: Vec<_> = std::fs::read_dir(&peer_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .filter(|name| name.contains(".inconclusive-"))
        .collect();
    assert_eq!(archives.len(), 2);
}

/// G-prince-reachable: use the HTTP handlers for BLOCKED, the next milestone,
/// FAIL, and the Prince verdict, with a rostered live Prince peer.
#[tokio::test]
async fn inconclusive_http_reentry_makes_prince_verdict_reachable() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("qa-prince-reentry-{}", uuid::Uuid::new_v4());
    let project = TempDir::new().unwrap();
    let mut session = make_test_session(&session_id, project.path().to_str().unwrap());
    session.state = SessionState::QaInProgress { iteration: Some(1) };
    session.agents.push(make_test_agent(
        &format!("{session_id}-evaluator"),
        AgentRole::Evaluator,
    ));
    session.agents.push(make_test_agent(&format!("{session_id}-prince"), AgentRole::Prince));
    controller.write().insert_test_session(session);
    register_live_pty(&state, &format!("{session_id}-evaluator"), AgentRole::Evaluator);
    register_live_pty(&state, &format!("{session_id}-prince"), AgentRole::Prince);

    let blocked = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{session_id}/qa/verdict"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"verdict":"BLOCKED","blocked_reason":"needs evidence"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::OK);
    let inconclusive = controller.read().get_session(&session_id).unwrap();
    assert_eq!(inconclusive.state, SessionState::QaInconclusive);
    assert_eq!(
        inconclusive.qa_inconclusive_at.unwrap().prior_iteration,
        Some(1)
    );

    assert_eq!(post_qa_reentry_milestone(&app, &session_id).await.status(), StatusCode::OK);
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::QaInProgress { iteration: Some(2) }
    );
    let fail = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{session_id}/qa/verdict"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"verdict":"FAIL","rationale":"still failing"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fail.status(), StatusCode::OK);
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::PrinceRemediation
    );
    let prince = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{session_id}/prince/verdict"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"verdict":"PASS","rationale":"resolved"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prince.status(), StatusCode::OK);
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::QaPassed
    );
}

#[tokio::test]
async fn test_launch_solo_with_same_cli_evaluator_preserves_custom_session_model() {
    let (app, controller) = setup_test_app_with_controller().await;
    let temp_dir = TempDir::new().unwrap();
    init_git_repo_for_launch_fixture(temp_dir.path());

    let body = serde_json::json!({
        "project_path": temp_dir.path().to_string_lossy(),
        "task_description": "Investigate evaluator wiring",
        "cli": "codex",
        "model": "custom-codex-model",
        "evaluator_cli": "codex"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/solo")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let launch_response: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let session_id = launch_response
        .get("session_id")
        .and_then(|value| value.as_str())
        .unwrap();

    let session = controller.read().get_session(session_id).unwrap();
    assert_eq!(session.default_cli, "codex");
    assert_eq!(session.default_model.as_deref(), Some("custom-codex-model"));

    let evaluator = session
        .agents
        .iter()
        .find(|agent| matches!(agent.role, AgentRole::Evaluator))
        .unwrap();
    assert_eq!(evaluator.config.cli, "codex");
    assert_eq!(
        evaluator.config.model.as_deref(),
        Some("custom-codex-model")
    );

    controller.write().close_session(session_id).unwrap();
}

#[tokio::test]
async fn test_launch_fusion_empty_variants() {
    let app = setup_test_app().await;

    let body = serde_json::json!({
        "project_path": "/tmp/test",
        "task_description": "Implement feature X",
        "variants": []
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/fusion")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_launch_fusion_empty_task() {
    let app = setup_test_app().await;

    let body = serde_json::json!({
        "project_path": "/tmp/test",
        "task_description": "   ",
        "variants": [{ "name": "v1" }]
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/fusion")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_launch_fusion_invalid_cli() {
    let app = setup_test_app().await;

    let body = serde_json::json!({
        "project_path": "/tmp/test",
        "task_description": "Implement feature",
        "variants": [{ "name": "v1" }],
        "default_cli": "evil-cli"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/fusion")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_launch_fusion_invalid_judge_cli() {
    let app = setup_test_app().await;

    let body = serde_json::json!({
        "project_path": "/tmp/test",
        "task_description": "Implement feature",
        "variants": [{ "name": "v1" }],
        "judge_cli": "malicious-judge"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/fusion")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_get_fusion_status_not_found() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/nonexistent/fusion/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_get_fusion_evaluation_not_found() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/nonexistent/fusion/evaluation")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_select_fusion_winner_not_found() {
    let app = setup_test_app().await;

    let body = serde_json::json!({ "variant": "variant-a" });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/nonexistent/fusion/select-winner")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    // Should be 404 or 500 (session not found), not 200
    assert_ne!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_select_fusion_winner_empty_variant() {
    let app = setup_test_app().await;

    let body = serde_json::json!({ "variant": "  " });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/nonexistent/fusion/select-winner")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_fusion_status_path_traversal() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/..evil/fusion/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_fusion_evaluation_path_traversal() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/..evil/fusion/evaluation")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_select_winner_path_traversal() {
    let app = setup_test_app().await;

    let body = serde_json::json!({ "variant": "v1" });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/..evil/fusion/select-winner")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

// --- Conversations API tests ---

#[tokio::test]
async fn test_short_and_full_conversation_keys_share_canonical_history_and_live_event() {
    let storage_dir = TempDir::new().unwrap();
    let project_dir = TempDir::new().unwrap();
    let (app, controller, storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("conv-append-{}", uuid::Uuid::new_v4());
    let full_agent_id = format!("{session_id}-worker-1");
    controller
        .read()
        .insert_test_session(make_test_session(&session_id, project_dir.path().to_str().unwrap()));
    let mut events = state.event_bus.subscribe_session(session_id.clone());

    macro_rules! next_conversation_event {
        () => {
            async {
                loop {
                    let event = events.recv().await.unwrap();
                    if event.event_type == crate::domain::event::EventType::ConversationMessage {
                        break event;
                    }
                }
            }
        };
    }

    let body = serde_json::json!({
        "from": "worker-1",
        "content": "Message sent through the short prompt-style key"
    });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/sessions/{}/conversations/worker-1/append",
                    session_id
                ))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    let event = tokio::time::timeout(std::time::Duration::from_secs(5), next_conversation_event!())
        .await
        .expect("timed out waiting for the short-key conversation event");
    assert_eq!(event.agent_id.as_deref(), Some(full_agent_id.as_str()));
    assert_eq!(event.payload["agent_id"], full_agent_id);
    assert!(event.payload.get("data").is_none(), "untagged prose must not wrap the whole message as widget data");

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/sessions/{}/conversations/{}",
                    session_id, full_agent_id
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response_json = read_json_body(response).await;
    assert_eq!(response_json["messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        response_json["messages"][0]["content"],
        "Message sent through the short prompt-style key"
    );

    let body = serde_json::json!({
        "from": "worker-1",
        "content": "Message sent through the full UI composer key"
    });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/sessions/{}/conversations/{}/append",
                    session_id, full_agent_id
                ))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let event = tokio::time::timeout(std::time::Duration::from_secs(5), next_conversation_event!())
        .await
        .expect("timed out waiting for the full-key conversation event");
    assert_eq!(event.payload["agent_id"], full_agent_id);
    assert!(event.payload.get("data").is_none(), "routing stays outside widget data");

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/sessions/{}/conversations/worker-1",
                    session_id
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response_json = read_json_body(response).await;
    assert_eq!(response_json["messages"].as_array().unwrap().len(), 2);

    let conversation_file = storage
        .session_dir(&session_id)
        .join("conversations")
        .join(format!("{full_agent_id}.md"));
    let file_content = std::fs::read_to_string(conversation_file).unwrap();
    assert!(file_content.contains("from @worker-1"));
    assert!(file_content.contains("Message sent through the short prompt-style key"));
    assert!(file_content.contains("Message sent through the full UI composer key"));
    assert!(!storage
        .session_dir(&session_id)
        .join("conversations")
        .join("worker-1.md")
        .exists());

    let shared_body = serde_json::json!({
        "from": "worker-1",
        "content": "Reserved broadcast"
    });
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/sessions/{}/conversations/shared/append",
                    session_id
                ))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&shared_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let event = tokio::time::timeout(std::time::Duration::from_secs(5), next_conversation_event!())
        .await
        .expect("timed out waiting for the shared conversation event");
    assert_eq!(event.agent_id.as_deref(), Some("shared"));
    assert_eq!(event.payload["agent_id"], "shared");
    assert!(event.payload.get("data").is_none(), "untagged shared messages keep routing outside widget data");
    assert!(storage
        .session_dir(&session_id)
        .join("conversations")
        .join("shared.md")
        .exists());
    assert!(!storage
        .session_dir(&session_id)
        .join("conversations")
        .join(format!("{session_id}-shared.md"))
        .exists());
}

#[tokio::test]
async fn test_read_conversation_since_filter() {
    let (app, controller) = setup_test_app_with_controller().await;
    let session_id = format!("conv-since-{}", uuid::Uuid::new_v4());

    let temp_dir = std::env::temp_dir().join(format!("hive-test-{}", session_id));
    let _ = std::fs::create_dir_all(&temp_dir);
    controller
        .read()
        .insert_test_session(make_test_session(&session_id, temp_dir.to_str().unwrap()));

    let body_1 = serde_json::json!({
        "from": "queen",
        "content": "Before marker"
    });
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/sessions/{}/conversations/shared/append",
                    session_id
                ))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body_1).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let marker = chrono::Utc::now().to_rfc3339();
    let encoded_marker = marker.replace('+', "%2B").replace(':', "%3A");
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    let body_2 = serde_json::json!({
        "from": "worker-1",
        "content": "After marker"
    });
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/sessions/{}/conversations/shared/append",
                    session_id
                ))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body_2).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/sessions/{}/conversations/shared?since={}",
                    session_id, encoded_marker
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let messages = response_json.get("messages").unwrap().as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0].get("from").unwrap().as_str().unwrap(),
        "worker-1"
    );
    assert_eq!(
        messages[0].get("content").unwrap().as_str().unwrap(),
        "After marker"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_read_conversation_preserves_legacy_bare_history_after_canonical_append() {
    let storage_dir = TempDir::new().unwrap();
    let project_dir = TempDir::new().unwrap();
    let (app, controller, storage) =
        setup_test_app_with_controller_at(storage_dir.path().to_path_buf()).await;
    let session_id = format!("conv-legacy-{}", uuid::Uuid::new_v4());
    let full_queen_id = format!("{session_id}-queen");
    controller
        .read()
        .insert_test_session(make_test_session(&session_id, project_dir.path().to_str().unwrap()));
    storage.create_conversation_dir(&session_id).unwrap();
    std::fs::write(
        storage
            .session_dir(&session_id)
            .join("conversations")
            .join("queen.md"),
        "---\n[2026-04-08T23:30:00Z] from @worker-1\nLegacy queen history\n\n",
    )
    .unwrap();

    let body = serde_json::json!({
        "from": "worker-2",
        "content": "Canonical queen history"
    });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/sessions/{}/conversations/{}/append",
                    session_id, full_queen_id
                ))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/sessions/{}/conversations/queen",
                    session_id
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response_json = read_json_body(response).await;
    let messages = response_json["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["content"], "Legacy queen history");
    assert_eq!(messages[1]["content"], "Canonical queen history");
}

#[tokio::test]
async fn test_conversation_rejects_path_traversal_and_invalid_agent_id() {
    let app = setup_test_app().await;
    let body = serde_json::json!({
        "from": "worker-1",
        "content": "test"
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/..evil/conversations/worker-1/append")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-safe/conversations/worker%201/append")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_conversation_concurrent_appends() {
    let (app, controller) = setup_test_app_with_controller().await;
    let session_id = format!("conv-concurrent-{}", uuid::Uuid::new_v4());

    let temp_dir = std::env::temp_dir().join(format!("hive-test-{}", session_id));
    let _ = std::fs::create_dir_all(&temp_dir);
    controller
        .read()
        .insert_test_session(make_test_session(&session_id, temp_dir.to_str().unwrap()));

    let mut handles = Vec::new();
    for i in 0..5 {
        let app_clone = app.clone();
        let session_id_clone = session_id.clone();
        handles.push(tokio::spawn(async move {
            let body = serde_json::json!({
                "from": format!("worker-{}", i + 1),
                "content": format!("message-{}", i + 1)
            });
            app_clone
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!(
                            "/api/sessions/{}/conversations/shared/append",
                            session_id_clone
                        ))
                        .header("content-type", "application/json")
                        .body(Body::from(serde_json::to_string(&body).unwrap()))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        }));
    }

    for handle in handles {
        let status = handle.await.unwrap();
        assert_eq!(status, StatusCode::CREATED);
    }

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{}/conversations/shared", session_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let messages = response_json.get("messages").unwrap().as_array().unwrap();
    assert_eq!(messages.len(), 5);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

struct TestPathCleanup {
    paths: Vec<PathBuf>,
}

impl TestPathCleanup {
    fn new(paths: Vec<PathBuf>) -> Self {
        Self { paths }
    }
}

impl Drop for TestPathCleanup {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// #176 T5. A bodyless POST to a destructive operator override must be refused.
/// This is exactly how force-pass was tripped in the field, while an agent was
/// enumerating the API surface.
#[tokio::test]
async fn force_pass_requires_explicit_confirmation() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage) =
        setup_test_app_with_controller_at(storage_dir.path().to_path_buf()).await;
    let session_id = format!("force-confirm-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();

    let mut session = make_test_session(&session_id, temp_dir.path().to_str().unwrap());
    session.state = SessionState::QaInProgress { iteration: Some(1) };
    controller.write().insert_test_session(session);

    let post = |body: Option<&'static str>| {
        let app = app.clone();
        let session_id = session_id.clone();
        async move {
            let mut builder = Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/qa/force-pass", session_id));
            let request = match body {
                Some(json) => builder
                    .header("content-type", "application/json")
                    .body(Body::from(json))
                    .unwrap(),
                None => {
                    builder = builder.header("x-probe", "bodyless");
                    builder.body(Body::empty()).unwrap()
                }
            };
            app.oneshot(request).await.unwrap()
        }
    };

    // (a) bodyless, no content-type — the shape a read-only API probe sends.
    let res = post(None).await;
    assert_eq!(
        res.status(),
        StatusCode::BAD_REQUEST,
        "a bodyless force-pass must be refused"
    );
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap(),
    )
    .unwrap();
    assert!(
        body["error"].as_str().unwrap().contains("confirm"),
        "the 400 must tell the caller what is missing, got {body}"
    );

    // (b) empty object and (c) explicit false are equally refused.
    assert_eq!(post(Some("{}")).await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        post(Some(r#"{"confirm":false}"#)).await.status(),
        StatusCode::BAD_REQUEST
    );

    // (d) none of the refusals may have changed state.
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::QaInProgress { iteration: Some(1) },
        "a refused override must not mutate session state"
    );

    // (e) the confirmed call still works.
    assert_eq!(
        post(Some(r#"{"confirm":true}"#)).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::QaPassed
    );
}

/// #176 T6. force_pass / force_fail are copy-paste twins; guarding only one is a
/// realistic half-done edit.
#[tokio::test]
async fn force_fail_requires_explicit_confirmation() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage) =
        setup_test_app_with_controller_at(storage_dir.path().to_path_buf()).await;
    let session_id = format!("force-fail-confirm-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();

    let mut session = make_test_session(&session_id, temp_dir.path().to_str().unwrap());
    session.state = SessionState::QaInProgress { iteration: Some(1) };
    controller.write().insert_test_session(session);

    let bodyless = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/qa/force-fail", session_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bodyless.status(), StatusCode::BAD_REQUEST);

    let refused = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/qa/force-fail", session_id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"confirm":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        controller.read().get_session(&session_id).unwrap().state,
        SessionState::QaInProgress { iteration: Some(1) }
    );

    let confirmed = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/qa/force-fail", session_id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"confirm":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(confirmed.status(), StatusCode::OK);
}

/// #176 T7. Pins a deliberate precedence change: the confirmation guard runs
/// before the session lookup, so a bodyless probe against a nonexistent session
/// now answers 400 rather than 404.
#[tokio::test]
async fn force_override_confirmation_precedes_session_lookup() {
    let storage_dir = TempDir::new().unwrap();
    let (app, _controller, _storage) =
        setup_test_app_with_controller_at(storage_dir.path().to_path_buf()).await;

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/no-such-session/qa/force-pass")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        res.status(),
        StatusCode::BAD_REQUEST,
        "confirm is checked before the session exists"
    );
}

/// #176 T8. The rationale must reach the durable operator audit log. Also pins
/// the `create_dir_all` in `append_coordination_log`: without it the append
/// silently no-ops because the caller discards the Result.
#[tokio::test]
async fn force_pass_rationale_is_recorded_in_the_operator_audit_log() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, storage) =
        setup_test_app_with_controller_at(storage_dir.path().to_path_buf()).await;
    let session_id = format!("force-rationale-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();

    let mut session = make_test_session(&session_id, temp_dir.path().to_str().unwrap());
    session.state = SessionState::QaInProgress { iteration: Some(1) };
    controller.write().insert_test_session(session);

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/qa/force-pass", session_id))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"confirm":true,"rationale":"UI host unavailable, verified manually"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // NB: `CoordinationMessage::system(to, content)` takes the recipient first,
    // so operator audit entries are recorded as `SYSTEM -> OPERATOR`.
    let log = storage.read_coordination_log(&session_id, None).unwrap();
    let operator_line = log
        .iter()
        .find(|m| m.to == "OPERATOR")
        .expect("an operator override must leave an audit entry");
    assert!(
        operator_line.content.contains("FORCE-PASS"),
        "audit entry should name the action, got {}",
        operator_line.content
    );
    assert!(
        operator_line
            .content
            .contains("UI host unavailable, verified manually"),
        "audit entry should carry the operator rationale, got {}",
        operator_line.content
    );
}

/// #176 T9. The field report's second symptom: after force-pass, `GET /workers`
/// reported ALL workers `Completed` while one was demonstrably still running.
///
/// The mechanism is in the READ path, not force-pass: reaching a state that
/// triggers `should_reload_session_info_from_storage` makes the next
/// `GET /api/sessions/{id}` reconstruct the roster from disk, and
/// `session_from_persisted` hardcodes `Completed` because the persisted snapshot
/// carries no runtime status.
#[tokio::test]
async fn force_pass_does_not_report_running_workers_as_completed() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("overlay-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();

    let w1 = format!("{}-worker-1", session_id);
    let w2 = format!("{}-worker-2", session_id);
    let mut session = make_test_session_with_agents(
        &session_id,
        temp_dir.path().to_str().unwrap(),
        &[&w1, &w2],
    );
    session.state = SessionState::QaInProgress { iteration: Some(1) };
    controller.write().insert_test_session(session.clone());
    // Persist, so the reload has a snapshot to read back.
    controller.read().persist_test_session(&session_id);

    // Both workers are genuinely alive.
    register_live_pty(&state, &w1, AgentRole::Worker { index: 1, parent: None });
    register_live_pty(&state, &w2, AgentRole::Worker { index: 2, parent: None });

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/qa/force-pass", session_id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"confirm":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // LOAD-BEARING: this GET is what triggers the disk reload. Omit it and the
    // test passes even on broken code.
    let info = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{}", session_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(info.status(), StatusCode::OK);

    let res = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{}/workers", session_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap())
            .unwrap();

    let workers = body["workers"].as_array().expect("workers array");
    assert_eq!(workers.len(), 2);
    for worker in workers {
        assert_eq!(
            worker["status"].as_str().unwrap(),
            "Running",
            "a live worker must not be reported Completed after a QA state change: {body}"
        );
    }
    let _ = storage;
}

/// #176 T11. The overlay must stay conditioned on PTY liveness. An unconditional
/// overlay would report a dead session's agents as `Running` forever, since
/// nothing in the crate writes a non-Completed status after spawn.
#[tokio::test]
async fn reload_reports_dead_workers_as_completed() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, _state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("overlay-dead-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();

    let w1 = format!("{}-worker-1", session_id);
    let mut session =
        make_test_session_with_agents(&session_id, temp_dir.path().to_str().unwrap(), &[&w1]);
    // A terminal state that also triggers the reload, with NO live PTY.
    session.state = SessionState::Completed;
    controller.write().insert_test_session(session.clone());
    controller.read().persist_test_session(&session_id);

    let info = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{}", session_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(info.status(), StatusCode::OK);

    let res = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{}/workers", session_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap())
            .unwrap();
    assert_eq!(
        body["workers"][0]["status"].as_str().unwrap(),
        "Completed",
        "a dead worker must read Completed, not be pinned Running by the overlay"
    );
}

#[tokio::test]
async fn test_force_pass_hot_reloads_clean_session_from_session_json() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, external_storage) =
        setup_test_app_with_controller_at(storage_dir.path().to_path_buf()).await;
    let session_id = format!("qa-verdict-reload-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();

    let mut session = make_test_session(&session_id, temp_dir.path().to_str().unwrap());
    session.state = SessionState::QaInProgress { iteration: Some(1) };
    controller.write().insert_test_session(session);

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/qa/force-pass", session_id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"confirm":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let persisted = external_storage.load_session(&session_id).unwrap();
    assert_eq!(persisted.state, "QaPassed");

    let mut disk_override = persisted.clone();
    disk_override.name = Some("Reloaded From Disk".to_string());
    external_storage.save_session(&disk_override).unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{}", session_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        response_json.get("name").and_then(|value| value.as_str()),
        Some("Reloaded From Disk")
    );

    let refreshed = controller.read().get_session(&session_id).unwrap();
    assert_eq!(refreshed.id, disk_override.id);
    assert_eq!(refreshed.name, disk_override.name);
    assert_eq!(refreshed.color, disk_override.color);
    assert_eq!(
        refreshed.project_path.to_string_lossy(),
        disk_override.project_path
    );
    assert_eq!(format!("{:?}", refreshed.state), disk_override.state);
    assert_eq!(refreshed.default_cli, disk_override.default_cli);
    assert_eq!(refreshed.default_model, disk_override.default_model);
    assert_eq!(refreshed.max_qa_iterations, disk_override.max_qa_iterations);
    assert_eq!(refreshed.qa_timeout_secs, disk_override.qa_timeout_secs);
    assert_eq!(refreshed.worktree_path, disk_override.worktree_path);
    assert_eq!(refreshed.worktree_branch, disk_override.worktree_branch);
}

#[tokio::test]
async fn test_post_verdict_persists_commit_sha_and_rationale() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, external_storage) =
        setup_test_app_with_controller_at(storage_dir.path().to_path_buf()).await;
    let session_id = format!("qa-verdict-http-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();

    let mut session = make_test_session(&session_id, temp_dir.path().to_str().unwrap());
    session.state = SessionState::QaInProgress { iteration: Some(2) };
    session.agents.push(AgentInfo {
        work_state: None,
        transcript_spawned_at: None,
        provider_session_id: None,
        transcript_session_id: None,
        id: format!("{session_id}-evaluator"),
        role: AgentRole::Evaluator,
        status: AgentStatus::Running,
        config: AgentConfig::default(),
        parent_id: None,
        role_definition_id: None,
        role_definition_version: None,
        commit_sha: None,
        base_commit_sha: None,
    });
    controller.write().insert_test_session(session);

    let request_body = serde_json::json!({
        "verdict": "PASS",
        "commit_sha": "abc123def",
        "rationale": "Looks good",
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/qa/verdict", session_id))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        response_json
            .get("verdict")
            .and_then(|value| value.as_str()),
        Some("PASS")
    );
    assert_eq!(
        response_json
            .get("new_state")
            .and_then(|value| value.as_str()),
        Some("QaPassed")
    );
    assert_eq!(
        response_json
            .get("commit_sha")
            .and_then(|value| value.as_str()),
        Some("abc123def")
    );

    let persisted = external_storage.load_session(&session_id).unwrap();
    assert_eq!(persisted.state, "QaPassed");
    let persisted_evaluator = persisted
        .agents
        .iter()
        .find(|agent| agent.id == format!("{session_id}-evaluator"))
        .unwrap();
    assert_eq!(persisted_evaluator.commit_sha.as_deref(), Some("abc123def"));

    let refreshed = controller.read().get_session(&session_id).unwrap();
    let evaluator = refreshed
        .agents
        .iter()
        .find(|agent| agent.id == format!("{session_id}-evaluator"))
        .unwrap();
    assert_eq!(evaluator.commit_sha.as_deref(), Some("abc123def"));

    let record: PeerMessageRecord = serde_json::from_str(
        &std::fs::read_to_string(
            temp_dir
                .path()
                .join(".hive-manager")
                .join(&session_id)
                .join("peer")
                .join("qa-verdict.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(record.commit_sha.as_deref(), Some("abc123def"));
    assert!(!record.content.contains('\n'));
    let audit_payload: serde_json::Value = serde_json::from_str(&record.content).unwrap();
    assert_eq!(
        audit_payload
            .get("verdict")
            .and_then(|value| value.as_str()),
        Some("PASS")
    );
    assert_eq!(
        audit_payload
            .get("rationale")
            .and_then(|value| value.as_str()),
        Some("Looks good")
    );
    assert_eq!(
        audit_payload
            .get("commit_sha")
            .and_then(|value| value.as_str()),
        Some("abc123def")
    );
}

#[tokio::test]
async fn test_post_verdict_fail_persists_commit_sha_and_failure_state() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, external_storage) =
        setup_test_app_with_controller_at(storage_dir.path().to_path_buf()).await;
    let session_id = format!("qa-verdict-http-fail-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();

    let mut session = make_test_session(&session_id, temp_dir.path().to_str().unwrap());
    session.state = SessionState::QaInProgress { iteration: Some(2) };
    session.agents.push(AgentInfo {
        work_state: None,
        transcript_spawned_at: None,
        provider_session_id: None,
        transcript_session_id: None,
        id: format!("{session_id}-evaluator"),
        role: AgentRole::Evaluator,
        status: AgentStatus::Running,
        config: AgentConfig::default(),
        parent_id: None,
        role_definition_id: None,
        role_definition_version: None,
        commit_sha: None,
        base_commit_sha: None,
    });
    controller.write().insert_test_session(session);

    let request_body = serde_json::json!({
        "verdict": "FAIL",
        "commit_sha": "deadbeef",
        "rationale": "Needs follow-up",
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/qa/verdict", session_id))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        response_json
            .get("verdict")
            .and_then(|value| value.as_str()),
        Some("FAIL")
    );
    assert_eq!(
        response_json
            .get("commit_sha")
            .and_then(|value| value.as_str()),
        Some("deadbeef")
    );

    let persisted = external_storage.load_session(&session_id).unwrap();
    assert_eq!(persisted.state, "QaFailed:3");
    let persisted_evaluator = persisted
        .agents
        .iter()
        .find(|agent| agent.id == format!("{session_id}-evaluator"))
        .unwrap();
    assert_eq!(persisted_evaluator.commit_sha.as_deref(), Some("deadbeef"));

    let refreshed = controller.read().get_session(&session_id).unwrap();
    assert!(matches!(
        refreshed.state,
        SessionState::QaFailed { iteration: 3 }
    ));
    let evaluator = refreshed
        .agents
        .iter()
        .find(|agent| agent.id == format!("{session_id}-evaluator"))
        .unwrap();
    assert_eq!(evaluator.commit_sha.as_deref(), Some("deadbeef"));

    let record: PeerMessageRecord = serde_json::from_str(
        &std::fs::read_to_string(
            temp_dir
                .path()
                .join(".hive-manager")
                .join(&session_id)
                .join("peer")
                .join("qa-verdict.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(record.commit_sha.as_deref(), Some("deadbeef"));
    assert!(!record.content.contains('\n'));
    let audit_payload: serde_json::Value = serde_json::from_str(&record.content).unwrap();
    assert_eq!(
        audit_payload
            .get("verdict")
            .and_then(|value| value.as_str()),
        Some("FAIL")
    );
    assert_eq!(
        audit_payload
            .get("rationale")
            .and_then(|value| value.as_str()),
        Some("Needs follow-up")
    );
}

#[test]
fn test_peer_message_record_commit_sha_round_trips_through_peer_json() {
    let temp_dir = TempDir::new().unwrap();
    let manager = StateManager::new(temp_dir.path().to_path_buf());

    manager
        .write_qa_verdict(
            "session-evaluator",
            "session-queen",
            "QA_VERDICT: PASS",
            Some("abc123def"),
        )
        .unwrap();

    let record: PeerMessageRecord = serde_json::from_str(
        &std::fs::read_to_string(temp_dir.path().join("peer").join("qa-verdict.json")).unwrap(),
    )
    .unwrap();

    assert_eq!(record.kind, "qa-verdict");
    assert_eq!(record.commit_sha.as_deref(), Some("abc123def"));
}

#[tokio::test]
async fn test_list_cells_returns_primary_cell_for_hive_session() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-cells-primary");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller
        .read()
        .insert_test_session(make_test_session_with_agents(
            "session-cells",
            temp_dir.to_str().unwrap(),
            &["session-cells-queen", "session-cells-worker-1"],
        ));

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-cells/cells")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let cells = response_json.as_array().unwrap();
    assert_eq!(cells.len(), 1);
    assert_eq!(cells[0].get("id").unwrap().as_str().unwrap(), "primary");
    assert_eq!(
        cells[0].get("session_id").unwrap().as_str().unwrap(),
        "session-cells"
    );
    assert_eq!(cells[0].get("status").unwrap().as_str().unwrap(), "running");

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_list_cells_marks_no_git_workspace_branch_unavailable() {
    let (app, controller) = setup_test_app_with_controller().await;
    let temp_dir = tempfile::tempdir().expect("temp project");
    let mut session = make_test_session_with_agents(
        "session-cells-research",
        temp_dir.path().to_str().unwrap(),
        &["session-cells-research-queen"],
    );
    session.no_git = true;
    session.execution_policy.workspace_strategy = WorkspaceStrategy::None;
    controller.read().insert_test_session(session);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-cells-research/cells")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let cells: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let workspace = &cells[0]["workspace"];
    assert_eq!(workspace["strategy"], "none");
    assert_eq!(workspace["branch_name"], "unavailable");
    assert!(workspace["worktree_path"].is_null());
}

#[tokio::test]
async fn test_get_cell_rejects_invalid_cell_id() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-safe/cells/../bad")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Path traversal is rejected before handler validation by route matching.
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_stop_cell_returns_bad_request() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-stop-cell");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-stop-cell",
        temp_dir.to_str().unwrap(),
    ));

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/sessions/session-stop-cell/cells/primary")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let session = controller.read().get_session("session-stop-cell").unwrap();
    assert!(matches!(session.state, SessionState::Running));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_list_agents_in_cell_returns_session_agents() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-cell-agents");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller
        .read()
        .insert_test_session(make_test_session_with_agents(
            "session-cell-agents",
            temp_dir.to_str().unwrap(),
            &["worker-1", "worker-2"],
        ));

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-cell-agents/cells/primary/agents")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let agents = response_json.as_array().unwrap();
    assert_eq!(agents.len(), 2);
    assert_eq!(
        agents[0].get("cell_id").unwrap().as_str().unwrap(),
        "primary"
    );
    assert_eq!(
        agents[0].get("status").unwrap().as_str().unwrap(),
        "running"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_list_agents_in_cell_rejects_invalid_cell_id() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-safe/cells/../bad/agents")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Path traversal is rejected before handler validation by route matching.
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_list_artifacts_returns_empty_for_synthetic_cell() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-cell-artifacts");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller.read().insert_test_session(make_test_session(
        "session-cell-artifacts",
        temp_dir.to_str().unwrap(),
    ));

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-cell-artifacts/cells/primary/artifacts")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(response_json.as_array().unwrap().len(), 0);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_list_artifacts_uses_persisted_session_fallback() {
    let (app, _controller, storage) =
        setup_test_app_with_controller_at(isolated_storage_base()).await;
    let session_id = format!("persisted-artifacts-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();
    let _cleanup = TestPathCleanup::new(vec![storage.session_dir(&session_id)]);

    storage
        .save_session(&PersistedSession {
            id: session_id.clone(),
            name: Some("Persisted Session".to_string()),
            color: None,
            session_type: SessionTypeInfo::Hive { worker_count: 1 },
            project_path: temp_dir.path().to_string_lossy().to_string(),
            created_at: chrono::Utc::now(),
            last_activity_at: None,
            agents: vec![],
            state: "Completed".to_string(),
            default_cli: "claude".to_string(),
            default_model: Some("opus".to_string()),
            default_principal_cli: None,
            default_principal_model: None,
            default_principal_flags: Vec::new(),
            execution_policy: crate::domain::HiveExecutionPolicy::default(),
            qa_workers: Vec::new(),
            max_qa_iterations: test_default_max_qa_iterations(),
            qa_timeout_secs: 300,
            qa_inconclusive_at: None,
            auth_strategy: String::new(),
            worktree_path: None,
            worktree_branch: None,
            no_git: false,
        })
        .unwrap();
    storage
        .save_artifact(
            &session_id,
            "primary",
            &crate::domain::ArtifactBundle {
                summary: Some("Persisted artifact".to_string()),
                changed_files: vec!["src/main.rs".to_string()],
                commits: vec!["abc123 persisted".to_string()],
                branch: "feature/persisted".to_string(),
                test_results: None,
                diff_summary: None,
                unresolved_issues: vec![],
                confidence: None,
                recommended_next_step: None,
            },
        )
        .unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/sessions/{}/cells/primary/artifacts",
                    session_id
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let artifacts = response_json.as_array().unwrap();
    assert_eq!(artifacts.len(), 1);
    assert_eq!(
        artifacts[0].get("branch").unwrap().as_str().unwrap(),
        "feature/persisted"
    );
}

#[tokio::test]
async fn test_list_artifacts_rejects_invalid_cell_id() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-safe/cells/../bad/artifacts")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Path traversal is rejected before handler validation by route matching.
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_post_artifact_round_trip_and_cell_projection() {
    let (app, controller, storage) =
        setup_test_app_with_controller_at(isolated_storage_base()).await;
    let session_id = format!("artifact-roundtrip-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();
    let _cleanup = TestPathCleanup::new(vec![storage.session_dir(&session_id)]);

    controller.read().insert_test_session(make_test_session(
        &session_id,
        temp_dir.path().to_str().unwrap(),
    ));

    let artifact = serde_json::json!({
        "artifact": {
            "summary": "Primary cell summary",
            "changed_files": ["src/main.rs"],
            "commits": ["abc123 add resolver endpoint"],
            "branch": "feature/artifacts",
            "test_results": { "passed": 3, "failed": 0 },
            "diff_summary": "1 file changed",
            "unresolved_issues": [],
            "confidence": 0.82,
            "recommended_next_step": "Open comparison view"
        }
    });

    let post_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/sessions/{}/cells/primary/artifacts",
                    session_id
                ))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&artifact).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(post_response.status(), StatusCode::CREATED);

    let get_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/sessions/{}/cells/primary/artifacts",
                    session_id
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(get_response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(get_response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let artifacts = response_json.as_array().unwrap();
    assert_eq!(artifacts.len(), 1);
    assert_eq!(
        artifacts[0].get("branch").unwrap().as_str().unwrap(),
        "feature/artifacts"
    );

    let cell_response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{}/cells/primary", session_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(cell_response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(cell_response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        response_json
            .get("artifacts")
            .unwrap()
            .get("summary")
            .unwrap()
            .as_str()
            .unwrap(),
        "Primary cell summary"
    );
}

#[tokio::test]
async fn test_get_resolver_output_endpoint_returns_persisted_output() {
    let (app, controller, storage) =
        setup_test_app_with_controller_at(isolated_storage_base()).await;
    let session_id = format!("resolver-output-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();
    let _cleanup = TestPathCleanup::new(vec![storage.session_dir(&session_id)]);

    controller.read().insert_test_session(make_test_session(
        &session_id,
        temp_dir.path().to_str().unwrap(),
    ));

    storage
        .save_resolver_output(
            &session_id,
            &crate::domain::ResolverOutput {
                selected_candidate: "variant-b".to_string(),
                rationale: "Better test coverage".to_string(),
                tradeoffs: vec!["More files changed".to_string()],
                hybrid_integration_plan: None,
                final_recommendation: Some("Merge variant-b".to_string()),
            },
        )
        .unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{}/resolver", session_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        response_json
            .get("selected_candidate")
            .unwrap()
            .as_str()
            .unwrap(),
        "variant-b"
    );
}

#[tokio::test]
async fn test_get_resolver_output_returns_internal_error_for_invalid_persisted_session() {
    let (app, _controller, storage) =
        setup_test_app_with_controller_at(isolated_storage_base()).await;
    let session_id = format!("resolver-invalid-session-{}", uuid::Uuid::new_v4());
    let _cleanup = TestPathCleanup::new(vec![storage.session_dir(&session_id)]);

    std::fs::create_dir_all(storage.session_dir(&session_id)).unwrap();
    std::fs::write(
        storage.session_dir(&session_id).join("session.json"),
        "{ invalid json",
    )
    .unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{}/resolver", session_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn test_template_crud_endpoints() {
    let app = setup_test_app().await;
    let template_id = format!("user-template-{}", uuid::Uuid::new_v4().simple());

    let template = serde_json::json!({
        "id": template_id,
        "name": "Custom Fusion",
        "description": "User-defined template",
        "mode": "fusion",
        "cells": [
            {
                "role": "candidate-a",
                "cli": "codex",
                "model": "gpt-5.5",
                "prompt_template": "fusion-worker"
            }
        ],
        "workspace_strategy": "isolated_cell",
        "is_builtin": false
    });

    let create_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/templates")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&template).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_response.status(), StatusCode::CREATED);

    let get_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/templates/{}", template_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_response.status(), StatusCode::OK);

    let list_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/templates")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(list_response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(response_json
        .get("templates")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item.get("id").unwrap().as_str().unwrap() == template_id));
    assert!(
        response_json
            .get("role_packs")
            .unwrap()
            .as_array()
            .unwrap()
            .len()
            >= 4
    );

    let delete_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/templates/{}", template_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(delete_response.status(), StatusCode::NO_CONTENT);

    let get_deleted_response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/templates/{}", template_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_deleted_response.status(), StatusCode::NOT_FOUND);

}

#[tokio::test]
async fn test_send_agent_input_rejects_empty_input() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-agent-input");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller
        .read()
        .insert_test_session(make_test_session_with_agents(
            "session-agent-input",
            temp_dir.to_str().unwrap(),
            &["worker-1"],
        ));

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-agent-input/agents/worker-1/input")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"input":"   "}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_send_agent_input_rejects_invalid_agent_id() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-safe/agents/../bad/input")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"input":"hello"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    // Path traversal is rejected before handler validation by route matching.
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_create_session_rejects_invalid_mode() {
    let app = setup_test_app().await;
    let temp_dir = std::env::temp_dir().join("hive-test-create-session-invalid-mode");
    let _ = std::fs::create_dir_all(&temp_dir);

    let body = serde_json::json!({
        "project_path": temp_dir.to_str().unwrap(),
        "mode": "solo",
        "objective": "test objective"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_launch_session_returns_not_implemented() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-launch/launch")
                .header("content-type", "application/json")
                .body(Body::from(r#"{}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

// --- Heartbeat endpoint tests ---

#[tokio::test]
async fn test_post_heartbeat_updates_timestamp() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-heartbeat");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller
        .read()
        .insert_test_session(make_test_session_with_agents(
            "session-hb",
            temp_dir.to_str().unwrap(),
            &["worker-1"],
        ));

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-hb/heartbeat")
                .header("X-Hive-Agent-Token", heartbeat_fixture_token(&controller, "session-hb", "worker-1"))
                .header("Content-Type", "application/json")
                .body(Body::from(
                    r#"{"agent_id":"worker-1","status":"working","summary":"3/5 files done"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_post_heartbeat_rejects_invalid_status() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-heartbeat-invalid");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller
        .read()
        .insert_test_session(make_test_session_with_agents(
            "session-hb-inv",
            temp_dir.to_str().unwrap(),
            &["worker-1"],
        ));

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-hb-inv/heartbeat")
                .header("X-Hive-Agent-Token", heartbeat_fixture_token(&controller, "session-hb-inv", "worker-1"))
                .header("Content-Type", "application/json")
                .body(Body::from(
                    r#"{"agent_id":"worker-1","status":"invalid","summary":"x"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_completed_heartbeat_is_excluded_from_stall_sweep() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join(format!(
        "hive-test-heartbeat-completed-{}",
        uuid::Uuid::new_v4()
    ));
    let _ = std::fs::create_dir_all(&temp_dir);

    controller
        .read()
        .insert_test_session(make_test_session_with_agents(
            "session-hb-completed",
            temp_dir.to_str().unwrap(),
            &["worker-done", "worker-active"],
        ));

    for (agent_id, status) in [
        ("worker-done", "completed"),
        ("worker-active", "working"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/sessions/session-hb-completed/heartbeat")
                    .header("X-Hive-Agent-Token", heartbeat_fixture_token(&controller, "session-hb-completed", agent_id))
                    .header("Content-Type", "application/json")
                    .body(Body::from(
                        serde_json::json!({ "agent_id": agent_id, "status": status })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    // Heartbeat timestamps have second precision in the stall sweep. Let both
    // entries age past a zero-second threshold so status is the deciding factor.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    let stalled = controller
        .read()
        .get_stalled_agents("session-hb-completed", std::time::Duration::ZERO);
    let stalled_ids: Vec<_> = stalled.into_iter().map(|(id, _)| id).collect();

    assert_eq!(stalled_ids, vec!["worker-active"]);
    assert!(!stalled_ids.iter().any(|id| id == "worker-done"));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_reconcile_sessions_respects_an_existing_api_listener() {
    let legacy_listener = super::reserve_api_listener(0).await.unwrap();
    let port = legacy_listener.local_addr().unwrap().port();
    assert!(super::reserve_api_listener(port).await.is_err());
    drop(legacy_listener);
    assert!(super::reserve_api_listener(port).await.is_ok());
}

#[tokio::test]
async fn test_reconcile_sessions_refuses_to_write_when_ownership_is_uncertain() {
    let temp = tempfile::tempdir().unwrap();
    let (_, controller, storage) =
        setup_test_app_with_controller_at(temp.path().join("storage")).await;
    let session = make_test_session_with_agents("uncertain-owner", temp.path().to_str().unwrap(), &[]);
    storage.save_session(&SessionController::persisted_snapshot_for_test(&session)).unwrap();

    let mut unverified = SessionStorage::new_with_base(storage.base_dir().to_path_buf()).unwrap();
    unverified.reconciliation_allowed = false;
    assert!(matches!(
        unverified.reconcile_sessions(&controller, false),
        Err(crate::storage::StorageError::SessionReconciliationUnavailable)
    ));
    assert_eq!(storage.load_session(&session.id).unwrap().state, "Running");
}

#[tokio::test]
async fn test_reconcile_sessions_preserves_live_terminal_and_worktree_data() {
    use crate::operator_auth::{install, HEADER, TEST_TOKEN};
    use serde_json::{json, Value};

    let temp = tempfile::tempdir().unwrap();
    let (app, controller, storage) =
        setup_test_app_with_controller_at(temp.path().join("storage")).await;
    let owner = storage.lock_session_owner().unwrap();
    let other_store = SessionStorage::new_with_base(storage.base_dir().to_path_buf()).unwrap();
    assert!(other_store.lock_session_owner().is_err());
    drop(owner);
    let _owner = other_store.lock_session_owner().unwrap();
    let worktree = temp.path().join("worktree");
    std::fs::create_dir(&worktree).unwrap();
    std::fs::write(worktree.join("uncommitted.txt"), "local changes").unwrap();

    for (id, state) in [
        ("stale", SessionState::Running),
        ("live", SessionState::Running),
        ("completed", SessionState::Completed),
        ("closed", SessionState::Closed),
        ("qa-max-retries", SessionState::QaMaxRetriesExceeded),
        ("stale-qa", SessionState::QaFailed { iteration: 2 }),
    ] {
        let mut session = make_test_session_with_agents(id, worktree.to_str().unwrap(), &[]);
        session.state = state;
        session.worktree_path = Some(worktree.to_string_lossy().into_owned());
        session.worktree_branch = Some("unmerged-work".into());
        storage
            .save_session(&SessionController::persisted_snapshot_for_test(&session))
            .unwrap();
        if id == "live" {
            controller.read().insert_test_session(session);
        }
    }
    let document_path = |id| storage.session_dir(id).join("session.json");
    let read_document = |id| -> Value {
        serde_json::from_slice(&std::fs::read(document_path(id)).unwrap()).unwrap()
    };
    storage.create_session_dir("damaged").unwrap();
    std::fs::write(document_path("damaged"), b"{").unwrap();
    storage.create_session_dir("empty").unwrap();
    let mut original = read_document("stale");
    original["future_metadata"] = json!({"preserve": true});
    std::fs::write(document_path("stale"), serde_json::to_vec(&original).unwrap()).unwrap();
    let protected = ["live", "completed", "closed", "qa-max-retries"]
        .map(|id| (id, read_document(id)));

    let response = app.clone().oneshot(Request::post("/api/sessions/reconcile?dry_run=false")
        .body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    install(TEST_TOKEN);
    let reconcile = |uri: &'static str| {
        let app = app.clone();
        async move {
            let response = app.oneshot(Request::post(uri).header(HEADER, TEST_TOKEN)
                .body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice::<Value>(&body).unwrap()
        }
    };
    let preview = reconcile("/api/sessions/reconcile").await;
    assert_eq!(preview["dry_run"], true);
    assert!(preview["errors"]["damaged"].is_string());
    assert!(preview["errors"]["empty"].is_null());
    assert_eq!(preview["changes"].as_array().unwrap().len(), 2);
    for (id, state) in [("stale", "Running"), ("stale-qa", "QaFailed:2")] {
        assert!(preview["changes"].as_array().unwrap().contains(
            &json!({"id": id, "previous_state": state, "state": "Interrupted"})
        ));
    }
    assert_eq!(read_document("stale"), original);

    let list = || {
        let app = app.clone();
        async move {
            let response = app.oneshot(Request::get("/api/sessions").body(Body::empty()).unwrap())
                .await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice::<Value>(&body).unwrap()
        }
    };
    assert!(list().await["sessions"].as_array().unwrap().iter()
        .any(|session| session["id"] == "stale" && session["status"] == "Interrupted"));

    let applied = reconcile("/api/sessions/reconcile?dry_run=false").await;
    assert_eq!(applied["dry_run"], false);
    assert_eq!(applied["changes"], preview["changes"]);
    // Simulate another stale record left on disk by the next interrupted run.
    std::fs::write(document_path("stale"), serde_json::to_vec(&original).unwrap()).unwrap();

    // Run the startup path, then query the normal list endpoint.
    let startup = storage.reconcile_sessions(&controller, false).unwrap();
    assert_eq!(startup.changes.len(), 1);
    assert_eq!(startup.errors.keys().map(String::as_str).collect::<Vec<_>>(), ["damaged"]);
    let list = list().await;
    for (id, status) in [("stale", "Interrupted"), ("live", "Running"),
        ("completed", "Completed"), ("closed", "Closed")] {
        assert!(list["sessions"].as_array().unwrap().iter()
            .any(|session| session["id"] == id && session["status"] == status));
    }
    original["state"] = json!("Interrupted");
    original["interrupted_from"] = json!("Running");
    assert_eq!(read_document("stale"), original);
    for (id, document) in protected {
        assert_eq!(read_document(id), document);
    }
    assert_eq!(std::fs::read_to_string(worktree.join("uncommitted.txt")).unwrap(), "local changes");
    assert_eq!(reconcile("/api/sessions/reconcile?dry_run=false").await["changes"], json!([]));
}

#[tokio::test]
async fn test_get_active_sessions_returns_only_running() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-active");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller
        .read()
        .insert_test_session(make_test_session_with_agents(
            "session-running",
            temp_dir.to_str().unwrap(),
            &["worker-1"],
        ));

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/active")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let sessions = response_json.get("sessions").unwrap().as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        sessions[0].get("id").unwrap().as_str().unwrap(),
        "session-running"
    );
    let agents = sessions[0].get("agents").unwrap().as_array().unwrap();
    assert_eq!(agents.len(), 1);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_get_active_sessions_includes_heartbeat_after_post() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-active-hb");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller
        .read()
        .insert_test_session(make_test_session_with_agents(
            "session-active-hb",
            temp_dir.to_str().unwrap(),
            &["worker-1"],
        ));

    // POST heartbeat first
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-active-hb/heartbeat")
                .header("X-Hive-Agent-Token", heartbeat_fixture_token(&controller, "session-active-hb", "worker-1"))
                .header("Content-Type", "application/json")
                .body(Body::from(
                    r#"{"agent_id":"worker-1","status":"working","summary":"2/3 done"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    // GET active sessions
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/active")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let sessions = response_json.get("sessions").unwrap().as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    let agents = sessions[0].get("agents").unwrap().as_array().unwrap();
    assert_eq!(agents.len(), 1);
    assert!(agents[0].get("last_activity").unwrap().as_str().is_some());
    assert_eq!(
        agents[0].get("status").unwrap().as_str().unwrap(),
        "working"
    );
    assert_eq!(
        agents[0].get("summary").unwrap().as_str().unwrap(),
        "2/3 done"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_list_sessions_reflects_fresh_heartbeat_activity_and_persists_it() {
    let (app, controller, storage) =
        setup_test_app_with_controller_at(isolated_storage_base()).await;
    let session_id = format!("session-list-hb-{}", uuid::Uuid::new_v4());
    let temp_dir = std::env::temp_dir().join(&session_id);
    let _ = std::fs::create_dir_all(&temp_dir);
    let _ = std::fs::remove_dir_all(storage.session_dir(&session_id));

    let before = chrono::Utc::now() - chrono::Duration::minutes(20);
    controller
        .read()
        .insert_test_session(make_test_session_with_agents(
            &session_id,
            temp_dir.to_str().unwrap(),
            &["worker-1"],
        ));
    {
        let sessions = controller.write();
        let session = sessions.get_session(&session_id).expect("session inserted");
        let mut updated = session.clone();
        updated.last_activity_at = before;
        updated.created_at = before - chrono::Duration::minutes(1);
        sessions.insert_test_session(updated);
    }

    let heartbeat_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/heartbeat", session_id))
                .header("X-Hive-Agent-Token", heartbeat_fixture_token(&controller, &session_id, "worker-1"))
                .header("Content-Type", "application/json")
                .body(Body::from(
                    r#"{"agent_id":"worker-1","status":"working","summary":"fresh activity"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(heartbeat_response.status(), StatusCode::OK);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let listed = response_json
        .get("sessions")
        .and_then(|sessions| sessions.as_array())
        .and_then(|sessions| {
            sessions.iter().find(|session| {
                session.get("id").and_then(|id| id.as_str()) == Some(session_id.as_str())
            })
        })
        .expect("session should be listed");

    let listed_last_activity = listed
        .get("last_activity_at")
        .and_then(|value| value.as_str())
        .expect("last_activity_at");
    let listed_last_activity = chrono::DateTime::parse_from_rfc3339(listed_last_activity)
        .unwrap()
        .with_timezone(&chrono::Utc);
    assert!(listed_last_activity > before);

    let persisted = storage.load_session(&session_id).unwrap();
    assert_eq!(persisted.last_activity_at, Some(listed_last_activity));

    let _ = std::fs::remove_dir_all(&temp_dir);
    let _ = std::fs::remove_dir_all(storage.session_dir(&session_id));
}

#[tokio::test]
async fn test_complete_session_returns_conflict_when_not_quiescent() {
    let (app, controller) = setup_test_app_with_controller().await;
    let temp_dir = std::env::temp_dir().join("hive-test-complete-blocked");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller
        .read()
        .insert_test_session(make_test_session_for_completion(
            "session-complete-blocked",
            temp_dir.to_str().unwrap(),
            SessionState::Running,
            chrono::Utc::now() - chrono::Duration::minutes(11),
            true,
        ));

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-complete-blocked/complete")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CONFLICT);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let error = response_json
        .get("error")
        .and_then(|value| value.as_str())
        .unwrap();
    assert!(error.contains("QaPassed"));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_completed_heartbeat_does_not_extend_quiescence() {
    let (app, controller) = setup_test_app_with_controller().await;
    let session_id = format!("completed-quiet-{}", uuid::Uuid::new_v4());
    let temp_dir = std::env::temp_dir().join(&session_id);
    let _ = std::fs::create_dir_all(&temp_dir);
    let worker_1 = format!("{session_id}-worker-1");
    let worker_2 = format!("{session_id}-worker-2");

    controller
        .read()
        .insert_test_session(make_quiet_test_session(
            &session_id,
            temp_dir.to_str().unwrap(),
            vec![
                make_test_agent(
                    &worker_1,
                    AgentRole::Worker {
                        index: 1,
                        parent: None,
                    },
                ),
                make_test_agent(
                    &worker_2,
                    AgentRole::Worker {
                        index: 2,
                        parent: None,
                    },
                ),
            ],
        ));
    let quiet_since = controller
        .read()
        .get_session(&session_id)
        .expect("session inserted")
        .last_activity_at;

    for _ in 0..3 {
        for worker_id in [&worker_1, &worker_2] {
            let heartbeat =
                post_test_heartbeat(&app, &controller, &session_id, worker_id, "completed").await;
            assert_eq!(heartbeat.status(), StatusCode::OK);
        }
        assert!(
            controller.read().can_complete_session(&session_id).is_ok(),
            "repeated completed heartbeats must not restore remaining quiescence time"
        );
        assert_eq!(
            controller
                .read()
                .get_session(&session_id)
                .expect("session remains loaded")
                .last_activity_at,
            quiet_since
        );
    }

    let response = post_test_completion(&app, &session_id).await;
    assert_hive_completion_accepted(response, &controller, &session_id).await;

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_working_heartbeat_still_extends_quiescence() {
    let (app, controller) = setup_test_app_with_controller().await;
    let session_id = format!("working-active-{}", uuid::Uuid::new_v4());
    let temp_dir = std::env::temp_dir().join(&session_id);
    let _ = std::fs::create_dir_all(&temp_dir);
    let worker_id = format!("{session_id}-worker-1");

    controller
        .read()
        .insert_test_session(make_quiet_test_session(
            &session_id,
            temp_dir.to_str().unwrap(),
            vec![make_test_agent(
                &worker_id,
                AgentRole::Worker {
                    index: 1,
                    parent: None,
                },
            )],
        ));

    let heartbeat = post_test_heartbeat(&app, &controller, &session_id, &worker_id, "working").await;
    assert_eq!(heartbeat.status(), StatusCode::OK);

    let response = post_test_completion(&app, &session_id).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(response_json["current_state"], "quiescence_required");
    assert!(
        response_json["remaining_quiescence_seconds"]
            .as_i64()
            .is_some_and(|remaining| (590..=600).contains(&remaining)),
        "working heartbeat should restore a fresh quiescence wait: {response_json}"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_completed_heartbeat_still_refreshes_agent_liveness() {
    let (app, controller) = setup_test_app_with_controller().await;
    let session_id = format!("completed-live-{}", uuid::Uuid::new_v4());
    let temp_dir = std::env::temp_dir().join(&session_id);
    let _ = std::fs::create_dir_all(&temp_dir);
    let worker_id = format!("{session_id}-worker-1");

    controller
        .read()
        .insert_test_session(make_quiet_test_session(
            &session_id,
            temp_dir.to_str().unwrap(),
            vec![make_test_agent(
                &worker_id,
                AgentRole::Worker {
                    index: 1,
                    parent: None,
                },
            )],
        ));
    assert!(controller
        .read()
        .get_heartbeat_info(&session_id)
        .is_empty());

    let heartbeat_started = chrono::Utc::now();
    let heartbeat = post_test_heartbeat(&app, &controller, &session_id, &worker_id, "completed").await;
    assert_eq!(heartbeat.status(), StatusCode::OK);

    let heartbeat_info = controller.read().get_heartbeat_info(&session_id);
    let worker_info = heartbeat_info
        .get(&worker_id)
        .expect("completed heartbeat should remain visible as agent liveness");
    assert_eq!(worker_info.status, "completed");
    assert!(worker_info.last_activity >= heartbeat_started);
    assert!(controller
        .read()
        .get_stalled_agents(&session_id, std::time::Duration::ZERO)
        .is_empty());

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/sessions/active")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let listed_agent = response_json["sessions"]
        .as_array()
        .and_then(|sessions| {
            sessions
                .iter()
                .find(|session| session["id"].as_str() == Some(session_id.as_str()))
        })
        .and_then(|session| session["agents"].as_array())
        .and_then(|agents| {
            agents
                .iter()
                .find(|agent| agent["id"].as_str() == Some(worker_id.as_str()))
        })
        .expect("active sessions should expose the completed agent heartbeat");
    assert_eq!(listed_agent["status"], "completed");
    assert!(listed_agent["last_activity"].as_str().is_some());

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_list_sessions_ignores_completed_heartbeats_for_activity() {
    let (app, controller) = setup_test_app_with_controller().await;
    let session_id = format!("list-completed-{}", uuid::Uuid::new_v4());
    let temp_dir = std::env::temp_dir().join(&session_id);
    let _ = std::fs::create_dir_all(&temp_dir);
    let worker_id = format!("{session_id}-worker-1");
    let session = make_quiet_test_session(
        &session_id,
        temp_dir.to_str().unwrap(),
        vec![make_test_agent(
            &worker_id,
            AgentRole::Worker {
                index: 1,
                parent: None,
            },
        )],
    );
    let quiet_since = session.last_activity_at;
    controller.read().insert_test_session(session);

    let heartbeat = post_test_heartbeat(&app, &controller, &session_id, &worker_id, "completed").await;
    assert_eq!(heartbeat.status(), StatusCode::OK);

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/sessions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let listed = response_json["sessions"]
        .as_array()
        .and_then(|sessions| {
            sessions
                .iter()
                .find(|session| session["id"].as_str() == Some(session_id.as_str()))
        })
        .expect("session should be listed");
    let listed_last_activity = chrono::DateTime::parse_from_rfc3339(
        listed["last_activity_at"]
            .as_str()
            .expect("listed last_activity_at"),
    )
    .unwrap()
    .with_timezone(&chrono::Utc);
    assert_eq!(listed_last_activity, quiet_since);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_queen_working_heartbeat_holds_session_open_while_workers_completed() {
    let (app, controller) = setup_test_app_with_controller().await;
    let session_id = format!("queen-working-{}", uuid::Uuid::new_v4());
    let temp_dir = std::env::temp_dir().join(&session_id);
    let _ = std::fs::create_dir_all(&temp_dir);
    let queen_id = format!("{session_id}-queen");
    let worker_1 = format!("{session_id}-worker-1");
    let worker_2 = format!("{session_id}-worker-2");

    controller
        .read()
        .insert_test_session(make_quiet_test_session(
            &session_id,
            temp_dir.to_str().unwrap(),
            vec![
                make_test_agent(&queen_id, AgentRole::Queen),
                make_test_agent(
                    &worker_1,
                    AgentRole::Worker {
                        index: 1,
                        parent: None,
                    },
                ),
                make_test_agent(
                    &worker_2,
                    AgentRole::Worker {
                        index: 2,
                        parent: None,
                    },
                ),
            ],
        ));

    for worker_id in [&worker_1, &worker_2] {
        let heartbeat = post_test_heartbeat(&app, &controller, &session_id, worker_id, "completed").await;
        assert_eq!(heartbeat.status(), StatusCode::OK);
    }
    let queen_heartbeat = post_test_heartbeat(&app, &controller, &session_id, &queen_id, "working").await;
    assert_eq!(queen_heartbeat.status(), StatusCode::OK);

    let response = post_test_completion(&app, &session_id).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(response_json["current_state"], "quiescence_required");
    assert!(response_json["remaining_quiescence_seconds"]
        .as_i64()
        .is_some_and(|remaining| (590..=600).contains(&remaining)));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_queen_completed_heartbeat_releases_session() {
    let (app, controller) = setup_test_app_with_controller().await;
    let session_id = format!("queen-completed-{}", uuid::Uuid::new_v4());
    let temp_dir = std::env::temp_dir().join(&session_id);
    let _ = std::fs::create_dir_all(&temp_dir);
    let queen_id = format!("{session_id}-queen");
    let worker_1 = format!("{session_id}-worker-1");
    let worker_2 = format!("{session_id}-worker-2");

    controller
        .read()
        .insert_test_session(make_quiet_test_session(
            &session_id,
            temp_dir.to_str().unwrap(),
            vec![
                make_test_agent(&queen_id, AgentRole::Queen),
                make_test_agent(
                    &worker_1,
                    AgentRole::Worker {
                        index: 1,
                        parent: None,
                    },
                ),
                make_test_agent(
                    &worker_2,
                    AgentRole::Worker {
                        index: 2,
                        parent: None,
                    },
                ),
            ],
        ));

    for agent_id in [&worker_1, &worker_2, &queen_id] {
        let heartbeat = post_test_heartbeat(&app, &controller, &session_id, agent_id, "completed").await;
        assert_eq!(heartbeat.status(), StatusCode::OK);
    }

    let response = post_test_completion(&app, &session_id).await;
    assert_hive_completion_accepted(response, &controller, &session_id).await;

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_prince_idle_heartbeat_still_extends_quiescence() {
    let (app, controller) = setup_test_app_with_controller().await;
    let session_id = format!("session-prince-idle-{}", uuid::Uuid::new_v4());
    let temp_dir = std::env::temp_dir().join(&session_id);
    let _ = std::fs::create_dir_all(&temp_dir);
    let prince_id = format!("{session_id}-prince");

    controller
        .read()
        .insert_test_session(make_quiet_test_session(
            &session_id,
            temp_dir.to_str().unwrap(),
            vec![make_test_agent(&prince_id, AgentRole::Prince)],
        ));

    let heartbeat = post_test_heartbeat(&app, &controller, &session_id, &prince_id, "idle").await;
    assert_eq!(heartbeat.status(), StatusCode::OK);

    let response = post_test_completion(&app, &session_id).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(response_json["current_state"], "quiescence_required");
    assert!(response_json["remaining_quiescence_seconds"]
        .as_i64()
        .is_some_and(|remaining| (590..=600).contains(&remaining)));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_complete_session_returns_conflict_for_recent_qa_passed_session() {
    let (app, controller) = setup_test_app_with_controller().await;
    let temp_dir = std::env::temp_dir().join("hive-test-complete-recent-pass");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller
        .read()
        .insert_test_session(make_test_session_for_completion(
            "session-complete-recent-pass",
            temp_dir.to_str().unwrap(),
            SessionState::QaPassed,
            chrono::Utc::now() - chrono::Duration::minutes(5),
            true,
        ));

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-complete-recent-pass/complete")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CONFLICT);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let error = response_json
        .get("error")
        .and_then(|value| value.as_str())
        .unwrap();
    assert!(error.contains("10 minutes"));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_complete_session_allows_quiet_evaluator_backed_session() {
    let (app, controller) = setup_test_app_with_controller().await;
    let temp_dir = std::env::temp_dir().join("hive-test-complete-ok");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller
        .read()
        .insert_test_session(make_test_session_for_completion(
            "session-complete-ok",
            temp_dir.to_str().unwrap(),
            SessionState::QaPassed,
            chrono::Utc::now() - chrono::Duration::minutes(11),
            true,
        ));

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-complete-ok/complete")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_hive_completion_accepted(response, &controller, "session-complete-ok").await;

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_complete_reconciled_session_from_disk_without_resuming() {
    let temp = tempfile::tempdir().unwrap();
    let (app, controller, storage) =
        setup_test_app_with_controller_at(temp.path().join("storage")).await;
    for (id, previous_state, idle_minutes, expected_status) in [
        ("quiet-qa-passed", SessionState::QaPassed, 11, StatusCode::OK),
        ("quiet-needs-qa", SessionState::Running, 11, StatusCode::CONFLICT),
        ("recent-qa-passed", SessionState::QaPassed, 2, StatusCode::CONFLICT),
    ] {
        let session = make_test_session_for_completion(
            id,
            temp.path().to_str().unwrap(),
            previous_state,
            chrono::Utc::now() - chrono::Duration::minutes(idle_minutes),
            true,
        );
        storage
            .save_session(&SessionController::persisted_snapshot_for_test(&session))
            .unwrap();
        storage.reconcile_sessions(&controller, false).unwrap();
        assert_eq!(storage.load_session(id).unwrap().state, "Interrupted");
        let response = app.clone()
            .oneshot(Request::post(format!("/api/sessions/{id}/complete"))
                .body(Body::empty()).unwrap())
            .await.unwrap();
        assert_eq!(response.status(), expected_status);
        assert_eq!(
            storage.load_session(id).unwrap().state,
            if expected_status == StatusCode::OK { "Completed" } else { "Interrupted" }
        );
        assert!(!controller.read().has_loaded_session(id));
    }
}

#[tokio::test]
async fn test_complete_session_allows_quiet_fusion_session_without_evaluator() {
    let (app, controller) = setup_test_app_with_controller().await;
    let temp_dir = std::env::temp_dir().join("hive-test-complete-fusion");
    let _ = std::fs::create_dir_all(&temp_dir);

    controller
        .read()
        .insert_test_session(make_test_session_for_completion(
            "session-complete-fusion",
            temp_dir.to_str().unwrap(),
            SessionState::Running,
            chrono::Utc::now() - chrono::Duration::minutes(11),
            false,
        ));

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-complete-fusion/complete")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let session = controller
        .read()
        .get_session("session-complete-fusion")
        .expect("session should remain loaded");
    assert!(matches!(session.state, SessionState::Completed));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

// --- SSE Event Endpoint Tests ---

#[tokio::test]
async fn test_get_events_returns_empty_for_new_session() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/new-session/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should return OK with empty array for non-existent session
    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let events = response_json.as_array().unwrap();
    assert_eq!(events.len(), 0);
}

#[tokio::test]
async fn test_get_events_rejects_path_traversal_session_id() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/../../../etc/passwd/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Path traversal is rejected before handler validation by route matching.
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_stream_events_endpoint_exists() {
    let app = setup_test_app().await;

    // Just verify the endpoint exists and returns SSE content type
    // Note: Testing actual SSE streaming in unit tests is complex
    // This test verifies the endpoint is accessible
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/test-session/stream")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // SSE endpoint should return OK (it will keep connection open)
    // The response should have content-type: text/event-stream
    assert_eq!(response.status(), StatusCode::OK);

    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(content_type.contains("text/event-stream") || content_type.contains("event-stream"));
}

#[tokio::test]
async fn test_stream_events_rejects_path_traversal_session_id() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/../../etc/stream")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Path traversal is rejected before handler validation by route matching.
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

// ── Resolver launch endpoint tests ──────────────────────────────────────

fn make_fusion_session(id: &str, project_path: &str) -> Session {
    let now = chrono::Utc::now();
    Session {
        id: id.to_string(),
        name: None,
        color: None,
        session_type: SessionType::Fusion {
            variants: vec!["variant-a".to_string(), "variant-b".to_string()],
        },
        project_path: PathBuf::from(project_path),
        state: SessionState::Running,
        created_at: now,
        last_activity_at: now,
        agents: vec![],
        default_cli: "claude".to_string(),
        default_model: Some("opus".to_string()),
        default_principal_cli: None,
        default_principal_model: None,
        default_principal_flags: Vec::new(),
        execution_policy: crate::domain::HiveExecutionPolicy::default(),
        qa_workers: Vec::new(),
        max_qa_iterations: test_default_max_qa_iterations(),
        qa_timeout_secs: 300,
        qa_inconclusive_at: None,
        auth_strategy: AuthStrategy::default(),
        worktree_path: None,
        worktree_branch: None,
        no_git: false,
        agent_resume_report: Vec::new(),
        resume_report: None,
    }
}

#[tokio::test]
async fn test_resolver_launch_success_with_artifacts() {
    let (app, controller, storage) =
        setup_test_app_with_controller_at(isolated_storage_base()).await;
    let session_id = format!("resolver-launch-{}", uuid::Uuid::new_v4());

    // Create session dir and artifacts
    storage.create_session_dir(&session_id).unwrap();
    storage
        .save_artifact(
            &session_id,
            "variant-a",
            &crate::domain::ArtifactBundle {
                summary: Some("Variant A impl".to_string()),
                changed_files: vec!["src/a.rs".to_string()],
                commits: vec!["a1".to_string()],
                branch: "fusion/a".to_string(),
                test_results: None,
                diff_summary: None,
                unresolved_issues: vec![],
                confidence: Some(0.9),
                recommended_next_step: None,
            },
        )
        .unwrap();
    storage
        .save_artifact(
            &session_id,
            "variant-b",
            &crate::domain::ArtifactBundle {
                summary: Some("Variant B impl".to_string()),
                changed_files: vec!["src/b.rs".to_string()],
                commits: vec!["b1".to_string()],
                branch: "fusion/b".to_string(),
                test_results: None,
                diff_summary: None,
                unresolved_issues: vec!["todo".to_string()],
                confidence: Some(0.5),
                recommended_next_step: None,
            },
        )
        .unwrap();

    // Register Fusion session in controller
    let session = make_fusion_session(&session_id, &std::env::temp_dir().to_string_lossy());
    let mut session = session;
    session.last_activity_at = chrono::Utc::now() - chrono::Duration::minutes(11);
    controller.write().insert_test_session(session);

    let body = serde_json::json!({
        "candidate_ids": ["variant-a", "variant-b"]
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/resolver/launch", session_id))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let output: crate::domain::ResolverOutput = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(output.selected_candidate, "variant-a");
    assert!(!output.rationale.is_empty());

    let session = controller.read().get_session(&session_id).unwrap();
    assert_eq!(session.state, SessionState::Completed);

    // Verify output was persisted
    let persisted_output = storage.load_resolver_output(&session_id).unwrap();
    assert!(persisted_output.is_some());

    let _ = std::fs::remove_dir_all(storage.session_dir(&session_id));
}

#[tokio::test]
async fn test_resolver_launch_missing_session_returns_404() {
    let app = setup_test_app().await;

    let body = serde_json::json!({
        "candidate_ids": ["variant-a"]
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/nonexistent-session-id/resolver/launch")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_resolver_launch_empty_candidates_returns_400() {
    let (app, controller) = setup_test_app_with_controller().await;
    let session_id = format!("resolver-empty-{}", uuid::Uuid::new_v4());

    let session = make_fusion_session(&session_id, &std::env::temp_dir().to_string_lossy());
    controller.write().insert_test_session(session);

    let body = serde_json::json!({
        "candidate_ids": []
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/resolver/launch", session_id))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_resolver_launch_rejects_duplicate_candidate_ids() {
    let (app, controller) = setup_test_app_with_controller().await;
    let session_id = format!("resolver-duplicate-{}", uuid::Uuid::new_v4());

    let session = make_fusion_session(&session_id, &std::env::temp_dir().to_string_lossy());
    controller.write().insert_test_session(session);

    let body = serde_json::json!({
        "candidate_ids": ["variant-a", "variant-a"]
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/resolver/launch", session_id))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_resolver_launch_rejects_unknown_candidate_ids() {
    let (app, controller) = setup_test_app_with_controller().await;
    let session_id = format!("resolver-unknown-{}", uuid::Uuid::new_v4());

    let session = make_fusion_session(&session_id, &std::env::temp_dir().to_string_lossy());
    controller.write().insert_test_session(session);

    let body = serde_json::json!({
        "candidate_ids": ["variant-a", "variant-c"]
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/resolver/launch", session_id))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

// ---------------------------------------------------------------------------
// Application-state (SQLite) HTTP endpoint tests (issue #124)
// ---------------------------------------------------------------------------

async fn read_json_body(response: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn test_post_application_state_returns_row() {
    let (app, _controller) = setup_test_app_with_controller().await;

    let body = serde_json::json!({
        "key": "route",
        "value": { "route": "dashboard" }
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/app-state-post/application-state")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = read_json_body(response).await;
    assert_eq!(json["session_id"], "app-state-post");
    assert_eq!(json["key"], "route");
    assert_eq!(json["value"], serde_json::json!({ "route": "dashboard" }));
    // Server stamps a positive millisecond timestamp.
    assert!(json["updated_at"].as_i64().unwrap() > 0);
}

#[tokio::test]
async fn test_get_snapshot_returns_all() {
    let (app, _controller) = setup_test_app_with_controller().await;
    let session_id = "app-state-snapshot";

    for (key, value) in [("a", serde_json::json!(1)), ("b", serde_json::json!("two"))] {
        let body = serde_json::json!({ "key": key, "value": value });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{session_id}/application-state"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{session_id}/application-state"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = read_json_body(response).await;
    let rows = json.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    // Ordered by key: a, then b. Values are parsed JSON, not strings.
    assert_eq!(rows[0]["key"], "a");
    assert_eq!(rows[0]["value"], serde_json::json!(1));
    assert_eq!(rows[1]["key"], "b");
    assert_eq!(rows[1]["value"], serde_json::json!("two"));
}

#[tokio::test]
async fn test_get_poll_returns_changed_only() {
    let (app, _controller) = setup_test_app_with_controller().await;
    let session_id = "app-state-poll";

    // Write two keys; capture the highest updated_at as the watermark.
    let mut watermark = 0i64;
    for key in ["a", "b"] {
        let body = serde_json::json!({ "key": key, "value": key });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{session_id}/application-state"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let row = read_json_body(resp).await;
        watermark = watermark.max(row["updated_at"].as_i64().unwrap());
    }

    // Ensure the next write has a strictly greater millisecond timestamp.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;

    // Write a third key AFTER the watermark.
    let body = serde_json::json!({ "key": "c", "value": "c" });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{session_id}/application-state"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Poll with the watermark: only the third key should return.
    let response = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/sessions/{session_id}/application-state/poll?since={watermark}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = read_json_body(response).await;
    let rows = json.as_array().unwrap();
    assert_eq!(rows.len(), 1, "watermark poll returns only newer rows");
    assert_eq!(rows[0]["key"], "c");
}

#[tokio::test]
async fn test_application_state_invalid_session_id_rejected() {
    let (app, _controller) = setup_test_app_with_controller().await;

    // Path-traversal-style session id must be rejected with 400 by validate_session_id.
    // Use a backslash (encoded) which the handler checks for after axum decodes the path.
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/bad..id/application-state")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_resolver_launch_non_fusion_session_returns_400() {
    let (app, controller) = setup_test_app_with_controller().await;
    let session_id = format!("resolver-hive-{}", uuid::Uuid::new_v4());

    let session = make_test_session(&session_id, &std::env::temp_dir().to_string_lossy());
    controller.write().insert_test_session(session);

    let body = serde_json::json!({
        "candidate_ids": ["variant-a"]
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/resolver/launch", session_id))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

// ---------------------------------------------------------------------------
// #123 — unified Action contract: HTTP surface over the registry
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_action_endpoint_lists_schemas() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/actions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    let actions = json.get("actions").unwrap().as_array().unwrap();

    let names: Vec<&str> = actions
        .iter()
        .map(|a| a.get("name").unwrap().as_str().unwrap())
        .collect();
    assert!(names.contains(&"session.launch_hive_v2"));
    assert!(names.contains(&"session.list"));
    assert!(names.contains(&"git.pull"));

    // Every descriptor carries a non-empty input_schema object.
    for a in actions {
        assert!(
            a.get("input_schema").unwrap().is_object(),
            "input_schema should be an object for {}",
            a.get("name").unwrap()
        );
    }
}

#[tokio::test]
async fn test_http_dispatch_session_list_via_registry() {
    let (app, controller) = setup_test_app_with_controller().await;

    let temp_dir = std::env::temp_dir().join("hive-test-action-session-list");
    let _ = std::fs::create_dir_all(&temp_dir);
    controller.read().insert_test_session(make_test_session(
        "session-actionlist",
        temp_dir.to_str().unwrap(),
    ));

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/actions/session.list")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(json.get("renderer").and_then(|v| v.as_str()), Some("table"));
    let sessions = json
        .get("data")
        .and_then(|v| v.as_array())
        .expect("session.list data returns an array");
    assert!(sessions
        .iter()
        .any(|s| s.get("id").and_then(|v| v.as_str()) == Some("session-actionlist")));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_same_handler_both_callers() {
    use crate::actions::{build_registry, ActionContext, Caller};
    use crate::coordination::InjectionManager;
    use crate::events::EventBus;
    use crate::pty::PtyManager;

    // Build a hermetic state + controller and insert one session.
    let base_dir = isolated_storage_base();
    let storage = Arc::new(SessionStorage::new_with_base(base_dir.clone()).unwrap());
    let config = Arc::new(tokio::sync::RwLock::new(storage.load_config().unwrap()));
    let pty_manager = Arc::new(RwLock::new(PtyManager::new()));
    let session_controller = Arc::new(RwLock::new(SessionController::new(pty_manager.clone())));
    session_controller.write().set_storage(storage.clone());
    let injection_manager = Arc::new(RwLock::new(InjectionManager::new(
        pty_manager.clone(),
        SessionStorage::new_with_base(base_dir).unwrap(),
    )));
    let event_bus = EventBus::new(storage.base_dir().clone());
    let app_state_db = Arc::new(crate::storage::ApplicationStateDb::open_in_memory().unwrap());
    let queue_repo = Arc::new(crate::storage::QueueRepo::new(app_state_db.clone()));
    queue_repo.ensure_schema().unwrap();
    let queue_manager = Arc::new(crate::coordination::QueueManager::new(
        queue_repo,
        event_bus.clone(),
    ));
    let state = Arc::new(AppState::new(
        config,
        pty_manager,
        session_controller.clone(),
        injection_manager,
        storage,
        event_bus,
        app_state_db,
        queue_manager,
        None,
    ));
    state.set_registry(Arc::new(build_registry()));

    let temp_dir = std::env::temp_dir().join("hive-test-action-both-callers");
    let _ = std::fs::create_dir_all(&temp_dir);
    session_controller
        .read()
        .insert_test_session(make_test_session(
            "session-both",
            temp_dir.to_str().unwrap(),
        ));

    let registry = state.registry().clone();

    // Dispatch the SAME action with two different callers.
    let frontend_ctx = ActionContext::new(Caller::Frontend, state.clone());
    let http_ctx = ActionContext::new(Caller::Http, state.clone());

    let frontend_out = registry
        .dispatch("session.list", &frontend_ctx, serde_json::json!({}))
        .await
        .unwrap();
    let http_out = registry
        .dispatch("session.list", &http_ctx, serde_json::json!({}))
        .await
        .unwrap();

    // Same handler, same payload regardless of caller (AC2).
    assert_eq!(frontend_out, http_out);
    assert!(frontend_out
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s.get("id").and_then(|v| v.as_str()) == Some("session-both")));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_http_action_validation_rejects_bad_color() {
    let app = setup_test_app().await;

    // Invalid color must be rejected with 400 before the controller runs (AC3).
    let body = serde_json::json!({ "id": "sess-x", "color": "purple" });
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/actions/session.update_metadata")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_http_action_unknown_returns_404() {
    let app = setup_test_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/actions/does.not.exist")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_conversation_emit_includes_render_envelope() {
    let state = setup_test_state().await;
    let mut events = state
        .event_bus
        .subscribe_session("session-render".to_string());

    let table_message = ConversationMessage {
        timestamp: chrono::Utc::now(),
        from: "worker-3".to_string(),
        content: "| file | status |\n| --- | --- |\n| src/lib.rs | changed |".to_string(),
        renderer: Some("table".into()),
        data: Some(serde_json::json!({"columns":["file","status"],"rows":[{"file":"src/lib.rs","status":"changed"}]})),
    };
    state
        .emit_conversation_message("session-render", "worker-3", &table_message)
        .await
        .unwrap();

    let table_event = events.recv().await.unwrap();
    assert_eq!(table_event.payload["renderer"], "table");
    assert_eq!(
        table_event.payload["data"]["rows"][0]["file"],
        "src/lib.rs"
    );
    assert_eq!(table_event.payload["agent_id"], "worker-3");
    assert!(table_event.payload["data"].get("agent_id").is_none());

    let diff_message = ConversationMessage {
        timestamp: chrono::Utc::now(),
        from: "worker-3".to_string(),
        content: "diff --git a/src/lib.rs b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new".to_string(),
        renderer: Some("diff".into()),
        data: Some(serde_json::json!({"unified":"diff --git a/src/lib.rs b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new"})),
    };
    state
        .emit_conversation_message("session-render", "worker-3", &diff_message)
        .await
        .unwrap();

    let diff_event = events.recv().await.unwrap();
    assert_eq!(diff_event.payload["renderer"], "diff");
    assert_eq!(diff_event.payload["data"]["unified"], diff_message.content);
}

#[tokio::test]
async fn g57_real_worker_diff_survives_live_event_and_conversation_get() {
    use serde_json::json;
    let state = setup_test_state().await;
    state.storage.create_session_dir("render-session").unwrap();
    state
        .session_controller
        .read()
        .insert_test_session(make_test_session_with_agents(
            "render-session",
            ".",
            &["render-session-worker-1"],
        ));
    let mut events = state.event_bus.subscribe_session("render-session".into());
    let app = create_router(state);
    let diff = "diff --git a/demo b/demo\n@@ -1 +1 @@\n-old\n+new";
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/render-session/conversations/worker-1/append")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"from":"worker-1", "content":diff}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let event = loop {
        let event = events.recv().await.unwrap();
        if event.event_type == crate::domain::event::EventType::ConversationMessage {
            break event;
        }
    };
    assert_eq!(event.payload["renderer"], "diff");
    assert_eq!(event.payload["data"], json!({"unified":diff}));
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/render-session/conversations/worker-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json_body(response).await;
    assert_eq!(body["messages"][0]["renderer"], event.payload["renderer"]);
    assert_eq!(body["messages"][0]["data"], event.payload["data"]);
    assert_eq!(body["messages"][0]["content"], diff);
}

// ---- #125 run-journal endpoint ----

#[tokio::test]
async fn test_get_run_journal_empty_returns_ok() {
    // A session with no journaled steps returns 200 with empty arrays (routing +
    // serialization smoke).
    let (app, _controller) = setup_test_app_with_controller().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/run-journal-empty/run-journal")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = read_json_body(response).await;
    assert_eq!(json["journal"].as_array().unwrap().len(), 0);
    assert_eq!(json["ledger"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn test_get_run_journal_returns_seeded_entries() {
    use crate::domain::run_journal::{Confidence, StepKind, StepStatus};

    // Use an on-disk DB so the seeding store and the HTTP app share the same file.
    let temp = TempDir::new().unwrap();
    let (app, _controller, storage) =
        setup_test_app_with_controller_at(temp.path().to_path_buf()).await;

    let db = Arc::new(crate::storage::ApplicationStateDb::open(storage.base_dir()).unwrap());
    let store = crate::storage::RunJournalStore::new(db);
    store.ensure_schema().unwrap();

    let run_id = "run-journal-seeded";
    let step_id = store
        .record_step_started(run_id, StepKind::GitCommit, 1, Some("worker-1"))
        .unwrap();
    store
        .record_ledger(
            run_id,
            &step_id,
            "git_commit",
            Some("abc123"),
            Confidence::High,
        )
        .unwrap();
    store
        .confirm_ledger(run_id, &step_id, None, Confidence::High)
        .unwrap();
    store
        .record_step_finished(run_id, &step_id, StepStatus::Completed)
        .unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{run_id}/run-journal"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = read_json_body(response).await;
    let journal = json["journal"].as_array().unwrap();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0]["kind"], "git_commit");
    assert_eq!(journal[0]["status"], "completed");
    let ledger = json["ledger"].as_array().unwrap();
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0]["effect_ref"], "abc123");
    assert_eq!(ledger[0]["confirmed"], true);
    assert_eq!(ledger[0]["confidence"], "high");
}

#[tokio::test]
async fn test_get_run_journal_rejects_bad_session_id() {
    let (app, _controller) = setup_test_app_with_controller().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/..%2Fevil/run-journal")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Axum decodes %2F; the traversal token is rejected by validate_session_id.
    assert_ne!(response.status(), StatusCode::OK);
}

// ----------------------------------------------------------------------------
// #126 — durable sub-agent run queue HTTP integration tests
// ----------------------------------------------------------------------------

/// Helper: GET /queue and parse the JSON snapshot.
async fn fetch_queue_snapshot(app: &axum::Router, session_id: &str) -> serde_json::Value {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{session_id}/queue"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn test_queue_endpoint_empty_snapshot() {
    let (app, controller) = setup_test_app_with_controller().await;
    let temp_dir = std::env::temp_dir().join("hive-test-queue-empty");
    let _ = std::fs::create_dir_all(&temp_dir);
    controller.read().insert_test_session(make_test_session(
        "session-queue-empty",
        temp_dir.to_str().unwrap(),
    ));

    let snap = fetch_queue_snapshot(&app, "session-queue-empty").await;
    assert_eq!(snap["queued"], 0);
    assert_eq!(snap["running"], 0);
    assert_eq!(snap["rows"].as_array().unwrap().len(), 0);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

/// #175(d). A spawn that fails after winning the claim must RELEASE it.
///
/// This test replaces `test_add_worker_enqueues_and_claims`, whose assertions
/// were the bug's specification: it asserted the row stayed `running` after a
/// failed spawn and that the retry 409'd — i.e. exactly the permanent lockout
/// reported from the field.
#[tokio::test]
async fn add_worker_failure_releases_the_claimed_queue_row() {
    let (app, controller) = setup_test_app_with_controller().await;
    // A NON-git temp dir, so the worktree step fails and the spawn errors out.
    let temp_dir = std::env::temp_dir().join("hive-test-queue-claim-release");
    let _ = std::fs::create_dir_all(&temp_dir);
    controller.read().insert_test_session(make_test_session(
        "session-queue-claim",
        temp_dir.to_str().unwrap(),
    ));

    let body = serde_json::json!({ "role_type": "backend", "cli": "claude" });
    let post = || {
        let app = app.clone();
        let body = body.clone();
        async move {
            app.oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/sessions/session-queue-claim/workers")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    };

    let first = post().await;
    assert_ne!(first.status(), StatusCode::CONFLICT);

    // The claim was released, so the row is claimable again rather than stranded.
    let snap = fetch_queue_snapshot(&app, "session-queue-claim").await;
    assert_eq!(
        snap["running"], 0,
        "a failed spawn must not leave the row claimed"
    );
    assert_eq!(snap["queued"], 1, "the row must be returned to queued");
    assert_eq!(snap["rows"][0]["worker_id"], "session-queue-claim-worker-1");

    // And the retry is NOT turned away with a 409 — the whole point of the fix.
    let second = post().await;
    assert_ne!(
        second.status(),
        StatusCode::CONFLICT,
        "a retry after a released claim must not 409"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

/// #175(d). Releasing without a cap would turn a 90s-bounded oscillation into an
/// unbounded retry loop, each iteration re-running worktree creation and branch
/// deletion against the operator's real repository.
#[tokio::test]
async fn add_worker_spawn_attempts_are_capped() {
    let (app, controller) = setup_test_app_with_controller().await;
    let temp_dir = std::env::temp_dir().join("hive-test-queue-claim-cap");
    let _ = std::fs::create_dir_all(&temp_dir);
    controller.read().insert_test_session(make_test_session(
        "session-queue-cap",
        temp_dir.to_str().unwrap(),
    ));

    let body = serde_json::json!({ "role_type": "backend", "cli": "claude" });
    let post = || {
        let app = app.clone();
        let body = body.clone();
        async move {
            app.oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/sessions/session-queue-cap/workers")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    };

    post().await;
    post().await;
    let third = post().await;

    assert_eq!(
        third.status(),
        StatusCode::CONFLICT,
        "the third failed spawn must retire the row instead of looping forever"
    );
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(third.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["reason"], "spawn_failed");
    assert_eq!(body["attempts"], 3);

    let snap = fetch_queue_snapshot(&app, "session-queue-cap").await;
    assert_eq!(snap["failed"], 1, "the retired row must be terminal");

    let _ = std::fs::remove_dir_all(&temp_dir);
}

/// #175(d). A session that cannot accept a worker must be refused BEFORE
/// anything is written to the durable queue, with a 409 the caller can act on
/// rather than an opaque 500.
#[tokio::test]
async fn add_worker_rejected_state_returns_409_and_creates_no_queue_row() {
    let (app, controller) = setup_test_app_with_controller().await;
    let temp_dir = std::env::temp_dir().join("hive-test-queue-reject");
    let _ = std::fs::create_dir_all(&temp_dir);
    let mut session = make_test_session("session-queue-reject", temp_dir.to_str().unwrap());
    session.state = SessionState::Completed;
    controller.read().insert_test_session(session);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-queue-reject/workers")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"role_type":"backend","cli":"claude"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::CONFLICT);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["reason"], "session_state");
    assert!(body["current_state"].as_str().unwrap().contains("Completed"));

    let snap = fetch_queue_snapshot(&app, "session-queue-reject").await;
    assert_eq!(
        snap["rows"].as_array().unwrap().len(),
        0,
        "a pre-validated rejection must not create a queue row at all"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

/// #175(e). The recovery route turns a leaked claim back into a claimable row.
#[tokio::test]
async fn release_recovers_a_leaked_claim() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("leak-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();
    controller
        .read()
        .insert_test_session(make_test_session(&session_id, temp_dir.path().to_str().unwrap()));

    // Seed the leak directly, so this test does not depend on #175(d) being broken.
    let leaked = format!("{}-worker-2", session_id);
    state
        .queue_manager
        .enqueue_worker(&leaked, &session_id, &leaked, "backend", "claude", serde_json::json!({}), None)
        .await
        .unwrap();
    assert!(state
        .queue_manager
        .claim_and_spawn(&leaked, &session_id, &leaked)
        .await
        .unwrap()
        .is_some());
    assert_eq!(state.queue_manager.queue_snapshot(&session_id).unwrap().running, 1);

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/sessions/{}/workers/{}/release",
                    session_id, leaked
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["released"], true);
    assert_eq!(body["previous_status"], "running");

    let snap = state.queue_manager.queue_snapshot(&session_id).unwrap();
    assert_eq!(snap.running, 0);
    assert_eq!(snap.queued, 1, "the row must be claimable again");
    assert_eq!(
        state.queue_manager.spawn_failure_count(&leaked).unwrap(),
        0,
        "the independent spawn-failure budget must be reset"
    );
    assert_eq!(
        snap.rows[0].attempts, 1,
        "the fencing epoch is monotone; resetting it would let epoch 1 be reacquired after epoch 2"
    );
}

/// The release route must refuse a worker that is on the roster AND has a live
/// process — releasing it would strand the row behind a running agent.
///
/// #207 narrowed this guard: roster membership alone no longer refuses, because a
/// rostered entry with no live process is exactly the dead slot the route must be
/// able to recover (see `release_frees_a_dead_rostered_slot_for_in_place_respawn`).
#[tokio::test]
async fn release_refuses_a_rostered_worker() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("rostered-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();
    let worker = format!("{}-worker-1", session_id);
    controller.read().insert_test_session(make_test_session_with_agents(
        &session_id,
        temp_dir.path().to_str().unwrap(),
        &[&worker],
    ));
    register_live_pty(
        &state,
        &worker,
        AgentRole::Worker {
            index: 1,
            parent: None,
        },
    );

    state
        .queue_manager
        .enqueue_worker(&worker, &session_id, &worker, "backend", "claude", serde_json::json!({}), None)
        .await
        .unwrap();
    state
        .queue_manager
        .claim_and_spawn(&worker, &session_id, &worker)
        .await
        .unwrap();

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/sessions/{}/workers/{}/release",
                    session_id, worker
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);

    // And it must not have half-acted.
    assert_eq!(
        state.queue_manager.queue_snapshot(&session_id).unwrap().running,
        1,
        "a refused release must leave the row untouched"
    );
}

// ----------------------------------------------------------------------------
// #207 — startup death detection + in-place slot recovery
// ----------------------------------------------------------------------------

/// #207 fix 2. A worker whose CLI dies during startup must be reported
/// `failed_to_start` with the CLI's own output — not `Running`.
///
/// This pins the exact field failure: codex died in moments with "database is
/// locked" while the roster said Running for ~50 minutes. The stub PTY treats the
/// `--stub-die-on-start` flag as an immediate startup death, exercising the full
/// HTTP path through the startup-grace poll.
#[tokio::test]
async fn add_worker_that_dies_during_startup_is_failed_to_start_not_running() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("doa-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();
    let mut session = make_test_session(&session_id, temp_dir.path().to_str().unwrap());
    // A research (no-git) session spawns straight from the project dir, so the spawn
    // itself succeeds and only the startup verification can catch the death.
    session.no_git = true;
    controller.read().insert_test_session(session);

    let post = |body: serde_json::Value| {
        let app = app.clone();
        let session_id = session_id.clone();
        async move {
            app.oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{}/workers", session_id))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    };

    let res = post(serde_json::json!({
        "role_type": "researcher",
        "cli": "claude",
        "flags": ["--stub-die-on-start"],
    }))
    .await;
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["reason"], "failed_to_start");
    assert_eq!(
        body["slot_freed"], true,
        "the response must confirm the slot was actually recovered"
    );
    assert!(
        body["cli_output"]
            .as_str()
            .unwrap_or_default()
            .contains("database is locked"),
        "the CLI's dying words must be surfaced, got: {}",
        body["cli_output"]
    );

    // The dead slot must be fully recovered: roster empty, claim released.
    {
        let controller = controller.read();
        let session = controller.get_session(&session_id).unwrap();
        assert!(
            session.agents.is_empty(),
            "a worker that never ran must not stay on the roster"
        );
    }
    let snap = state.queue_manager.queue_snapshot(&session_id).unwrap();
    assert_eq!(snap.running, 0, "the claim must be released");
    assert_eq!(snap.queued, 1, "the row must be claimable again");
    assert_eq!(snap.rows[0].attempts, 1, "the failed start must burn one attempt");

    // And a retry must reuse worker-1 in place, not advance to worker-2.
    let res = post(serde_json::json!({ "role_type": "researcher", "cli": "claude" })).await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        body["worker_id"],
        format!("{}-worker-1", session_id),
        "recovery must respawn the original slot"
    );
}

/// #244 T4. A task-backed startup death can release the durable queue row after
/// guarded roster cleanup fails. The queue is authoritative for durable scheduling,
/// so GET /workers must not keep projecting that dead agent as Running.
#[tokio::test]
async fn task_backed_startup_death_with_failed_discard_reconciles_worker_and_queue_views() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, storage, _state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("task-doa-{}", uuid::Uuid::new_v4());
    let worker_id = format!("{}-worker-1", session_id);
    let temp_dir = TempDir::new().unwrap();
    storage.create_session_dir(&session_id).unwrap();
    let mut session = make_test_session(&session_id, temp_dir.path().to_str().unwrap());
    session.no_git = true;
    controller.read().insert_test_session(session);
    StateManager::new(storage.session_dir(&session_id))
        .write_work_graph(&TaskGraph::new(
            vec![WorkNode::new(
                "T4",
                NodeKind::Task,
                "T4",
                NodeContract::default(),
                BindingRef::Role("worker".to_string()),
                NodeStatus::Ready,
            )],
            Vec::new(),
        ))
        .unwrap();

    let mut cleanup_hook =
        crate::http::handlers::workers::register_startup_death_cleanup_test_hook(&worker_id);

    let pending_request = {
        let app = app.clone();
        let session_id = session_id.clone();
        tokio::spawn(async move {
            app.oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{}/workers", session_id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "role_type": "researcher",
                            "cli": "claude",
                            "flags": ["--stub-die-on-start"],
                            "task_id": "T4"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap()
        })
    };

    // Stop the handler immediately before guarded roster cleanup. This makes the fixture's
    // completion marker an ordered prerequisite of discard_worker_slot rather than a race
    // against the handler's PTY-output drain delay.
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        cleanup_hook.wait_until_reached(),
    )
    .await
    .expect("timed out waiting for startup-death cleanup barrier")
    .expect("startup-death cleanup barrier closed before it was reached");
    controller.read().sync_agent_commit_sha(
        &session_id,
        &worker_id,
        Some("synthetic-completion-guard".to_string()),
    );
    cleanup_hook.release();

    let response = pending_request.await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["reason"], "failed_to_start");
    assert_eq!(body["slot_freed"], false);
    assert_eq!(
        controller
            .read()
            .get_session(&session_id)
            .unwrap()
            .agents
            .len(),
        1,
        "the fixture must prove guarded roster cleanup actually failed"
    );

    let queue_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/sessions/{}/queue", session_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(queue_response.status(), StatusCode::OK);
    let queue: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(queue_response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(queue["running"], 0);
    assert_eq!(queue["queued"], 1);
    assert_eq!(queue["rows"][0]["task_id"], "T4");
    assert!(queue["rows"][0]["worker_id"]
        .as_str()
        .is_some_and(|worker_id| worker_id.starts_with("pending:task:")));

    let workers_response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/sessions/{}/workers", session_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(workers_response.status(), StatusCode::OK);
    let workers: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(workers_response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(workers["count"], 0);
    assert_eq!(workers["workers"], serde_json::json!([]));
}

/// #207 fix 4. A rostered worker with no live process is a dead slot; release must
/// recover it — discard the roster entry, release the claim — so the index can be
/// respawned in place instead of advancing to N+1.
#[tokio::test]
async fn release_frees_a_dead_rostered_slot_for_in_place_respawn() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("deadslot-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();
    let worker_1 = format!("{}-worker-1", session_id);
    let worker_2 = format!("{}-worker-2", session_id);
    let mut session = make_test_session_with_agents(
        &session_id,
        temp_dir.path().to_str().unwrap(),
        &[&worker_1, &worker_2],
    );
    session.no_git = true;
    controller.read().insert_test_session(session);
    // worker-1 is genuinely alive; worker-2 has no PTY at all — the phantom.
    register_live_pty(
        &state,
        &worker_1,
        AgentRole::Worker {
            index: 1,
            parent: None,
        },
    );

    state
        .queue_manager
        .enqueue_worker(&worker_2, &session_id, &worker_2, "backend", "claude", serde_json::json!({}), None)
        .await
        .unwrap();
    state
        .queue_manager
        .claim_and_spawn(&worker_2, &session_id, &worker_2)
        .await
        .unwrap();

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/sessions/{}/workers/{}/release",
                    session_id, worker_2
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["released"], true);
    assert_eq!(body["discarded_rostered_slot"], true);

    // The roster keeps the live worker and drops the phantom.
    {
        let controller = controller.read();
        let session = controller.get_session(&session_id).unwrap();
        let ids: Vec<&str> = session.agents.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, vec![worker_1.as_str()]);
    }
    let snap = state.queue_manager.queue_snapshot(&session_id).unwrap();
    assert_eq!(snap.running, 0);
    assert_eq!(snap.queued, 1, "the row must be claimable again");

    // The freed index is handed out again: the next spawn is worker-2, not worker-3.
    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/workers", session_id))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "role_type": "researcher", "cli": "claude" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["worker_id"], worker_2);
}

/// #207. Dead-slot recovery must never destroy work: a rostered worker with a
/// recorded completion commit is refused even though its process is gone, because
/// discarding would force-delete its branch.
#[tokio::test]
async fn release_refuses_a_dead_worker_that_produced_work() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("haswork-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();
    let worker = format!("{}-worker-1", session_id);
    let mut session = make_test_session(&session_id, temp_dir.path().to_str().unwrap());
    let mut finished = make_test_agent(
        &worker,
        AgentRole::Worker {
            index: 1,
            parent: None,
        },
    );
    finished.commit_sha = Some("abc123def".to_string());
    session.agents = vec![finished];
    controller.read().insert_test_session(session);

    state
        .queue_manager
        .enqueue_worker(&worker, &session_id, &worker, "backend", "claude", serde_json::json!({}), None)
        .await
        .unwrap();
    state
        .queue_manager
        .claim_and_spawn(&worker, &session_id, &worker)
        .await
        .unwrap();

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/sessions/{}/workers/{}/release",
                    session_id, worker
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["reason"], "slot_has_work");

    // Nothing was half-done: roster intact, queue row untouched.
    {
        let controller = controller.read();
        let session = controller.get_session(&session_id).unwrap();
        assert_eq!(session.agents.len(), 1, "the finished worker must stay rostered");
    }
    assert_eq!(
        state.queue_manager.queue_snapshot(&session_id).unwrap().running,
        1,
        "a refused release must leave the row untouched"
    );
}

/// #207. The index allocator hands out the lowest unused worker index, keyed on the
/// roster's role indices — with workers 1 and 3 present, the next spawn is 2.
///
/// The old count-based allocator would return 3 here and collide with the live
/// worker-3 (mutation check: `count + 1` fails this test).
#[tokio::test]
async fn add_worker_fills_the_lowest_free_worker_slot() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, _state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("gapfill-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();
    let mut session = make_test_session(&session_id, temp_dir.path().to_str().unwrap());
    session.no_git = true;
    session.agents = vec![
        make_test_agent(
            &format!("{}-worker-1", session_id),
            AgentRole::Worker {
                index: 1,
                parent: None,
            },
        ),
        make_test_agent(
            &format!("{}-worker-3", session_id),
            AgentRole::Worker {
                index: 3,
                parent: None,
            },
        ),
    ];
    controller.read().insert_test_session(session);

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/workers", session_id))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "role_type": "researcher", "cli": "claude" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["worker_id"], format!("{}-worker-2", session_id));
}

/// #175(f). A heartbeat from an id with no roster entry, no PTY and no queue row
/// must be refused BEFORE it can finalize anything.
#[tokio::test]
async fn heartbeat_rejects_a_fully_unknown_agent() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, _state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("ghost-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();
    let real = format!("{}-worker-1", session_id);
    controller.read().insert_test_session(make_test_session_with_agents(
        &session_id,
        temp_dir.path().to_str().unwrap(),
        &[&real],
    ));

    let ghost = format!("{}-worker-4", session_id);
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/heartbeat", session_id))
                .header("X-Hive-Agent-Token", heartbeat_fixture_token(&controller, &session_id, &ghost))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({"agent_id": ghost, "status": "completed"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::NOT_FOUND,
        "a heartbeat for a nonexistent agent must not be silently accepted"
    );

    // A rostered agent still works.
    let ok = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/heartbeat", session_id))
                .header("X-Hive-Agent-Token", heartbeat_fixture_token(&controller, &session_id, &real))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({"agent_id": real, "status": "working"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
}

/// #175(f). The Queen's own wait loops post a BARE `queen` alias, not
/// `{session}-queen`, and they use `curl -fsS` — so a 404 here is a hard
/// non-zero exit that aborts the Queen's shell block while it waits for the
/// Evaluator verdict or Prince remediation. The roster gate must canonicalize
/// the alias before comparing.
///
/// The second half also pins a latent UI bug: heartbeats were stored under the
/// raw `"queen"` key while `/api/sessions/active` looks the Queen up by
/// `{session}-queen`, leaving its activity permanently null.
#[tokio::test]
async fn heartbeat_accepts_the_bare_queen_alias_and_canonicalizes_it() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, _state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = "queen-alias".to_string();
    let temp_dir = TempDir::new().unwrap();

    let queen_id = format!("{}-queen", session_id);
    let mut session = make_test_session(&session_id, temp_dir.path().to_str().unwrap());
    session.agents.push(AgentInfo {
        work_state: None,
        transcript_spawned_at: None,
        provider_session_id: None,
        transcript_session_id: None,
        id: queen_id.clone(),
        role: AgentRole::Queen,
        status: AgentStatus::Running,
        config: AgentConfig::default(),
        parent_id: None,
        role_definition_id: None,
        role_definition_version: None,
        commit_sha: None,
        base_commit_sha: None,
    });
    controller.read().insert_test_session(session);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/heartbeat", session_id))
                .header("X-Hive-Agent-Token", heartbeat_fixture_token(&controller, &session_id, "queen"))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "agent_id": "queen",
                        "status": "working",
                        "summary": "Waiting for Evaluator verdict"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::OK,
        "the Queen's bare `queen` alias must be accepted"
    );

    // ...and it must be stored under the roster id, so the UI can find it.
    let active = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/active")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(active.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let queen = body["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == session_id.as_str())
        .expect("session present")["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == queen_id.as_str())
        .expect("queen present")
        .clone();
    assert_eq!(queen["status"], "working");
    assert_eq!(queen["summary"], "Waiting for Evaluator verdict");
    assert!(
        !queen["last_activity"].is_null(),
        "the heartbeat must be recorded against the roster id, not the bare alias"
    );
}

/// #175(f) regression net. Breaking heartbeating is worse than the bug it fixes,
/// so every legitimate managed-agent id shape must still be accepted. Guards
/// against a later "tidy-up" narrowing the gate to a role allowlist.
#[tokio::test]
async fn heartbeat_accepts_every_managed_agent_id_shape() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, _state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    // Short id so `{sid}-master-planner` stays under the 64-char agent-id cap.
    let session_id = "hb-shapes".to_string();
    let temp_dir = TempDir::new().unwrap();

    let suffixes = [
        "queen",
        "worker-1",
        "evaluator",
        "prince",
        "qa-worker-1",
        "fusion-1",
        "judge",
        "debate-1-r1",
        "master-planner",
        "planner-1",
    ];
    let ids: Vec<String> = suffixes
        .iter()
        .map(|s| format!("{}-{}", session_id, s))
        .collect();
    let refs: Vec<&str> = ids.iter().map(|s| s.as_str()).collect();
    controller.read().insert_test_session(make_test_session_with_agents(
        &session_id,
        temp_dir.path().to_str().unwrap(),
        &refs,
    ));

    for id in &ids {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{}/heartbeat", session_id))
                    .header("X-Hive-Agent-Token", heartbeat_fixture_token(&controller, &session_id, id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({"agent_id": id, "status": "working"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::OK,
            "heartbeat must be accepted for rostered agent {id}"
        );
    }
}

/// Fail-open: every spawn path starts the PTY before pushing the roster entry,
/// and the agents' heartbeat snippet uses `curl -fsS`, so a strict roster check
/// would abort a healthy agent's shell block during that window.
#[tokio::test]
async fn heartbeat_accepts_an_agent_whose_roster_push_has_not_landed() {
    let storage_dir = TempDir::new().unwrap();
    let (app, controller, _storage, state) =
        setup_test_app_full(storage_dir.path().to_path_buf()).await;
    let session_id = format!("prepush-{}", uuid::Uuid::new_v4());
    let temp_dir = TempDir::new().unwrap();
    // Roster deliberately does NOT contain the evaluator yet.
    controller
        .read()
        .insert_test_session(make_test_session(&session_id, temp_dir.path().to_str().unwrap()));

    let evaluator = format!("{}-evaluator", session_id);
    register_live_pty(&state, &evaluator, AgentRole::Evaluator);

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{}/heartbeat", session_id))
                .header("X-Hive-Agent-Token", heartbeat_fixture_token(&controller, &session_id, &evaluator))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({"agent_id": evaluator, "status": "working"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::OK,
        "a live PTY must be enough to accept a heartbeat during the roster-push window"
    );
}

#[tokio::test]
async fn test_heartbeat_advances_queue_counters() {
    // After a worker is claimed (running), heartbeats advance the queue continuation /
    // no-progress counters via record_heartbeat.
    let (app, controller) = setup_test_app_with_controller().await;
    let temp_dir = std::env::temp_dir().join("hive-test-queue-heartbeat");
    let _ = std::fs::create_dir_all(&temp_dir);
    controller
        .read()
        .insert_test_session(make_test_session_with_agents(
            "session-queue-hb",
            temp_dir.to_str().unwrap(),
            &["session-queue-hb-worker-1"],
        ));

    // Claim the worker row directly via the queue path used by add_worker (enqueue+claim).
    let worker_body = serde_json::json!({ "role_type": "backend", "cli": "claude" });
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-queue-hb/workers")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&worker_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    // Two identical-status heartbeats: the first is a continuation, the second no-progress.
    for _ in 0..2 {
        let hb = serde_json::json!({
            "agent_id": "session-queue-hb-worker-2",
            "status": "working"
        });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/sessions/session-queue-hb/heartbeat")
                    .header("X-Hive-Agent-Token", heartbeat_fixture_token(&controller, "session-queue-hb", "session-queue-hb-worker-2"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&hb).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    let snap = fetch_queue_snapshot(&app, "session-queue-hb").await;
    // The enqueued worker is worker index 2 (one agent already present), so its row's
    // heartbeat_at is set after the heartbeats.
    let row = snap["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["worker_id"] == "session-queue-hb-worker-2")
        .expect("queue row for worker-2");
    assert!(
        row["heartbeat_at"].as_i64().is_some(),
        "heartbeat recorded onto the queue row"
    );
    assert_eq!(
        row["no_progress_count"], 1,
        "second identical heartbeat is no-progress"
    );

    let completed = serde_json::json!({
        "agent_id": "session-queue-hb-worker-2",
        "status": "completed",
        "summary": "verified complete"
    });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sessions/session-queue-hb/heartbeat")
                .header("X-Hive-Agent-Token", heartbeat_fixture_token(&controller, "session-queue-hb", "session-queue-hb-worker-2"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&completed).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let completed_snap = fetch_queue_snapshot(&app, "session-queue-hb").await;
    assert_eq!(completed_snap["running"], 0);
    assert_eq!(completed_snap["finalized"], 1);
    let completed_row = completed_snap["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["worker_id"] == "session-queue-hb-worker-2")
        .expect("completed queue row for worker-2");
    assert_eq!(completed_row["status"], "finalized");
    assert_eq!(completed_row["last_status"], "completed");

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_queue_endpoint_rejects_bad_session_id() {
    let (app, _controller) = setup_test_app_with_controller().await;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/..%2Fevil/queue")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn review_diff_route_reaches_its_handler() {
    let app = setup_test_app().await;

    // A router miss is 404; only the review handler's validation answers 400 here.
    let invalid_cell = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/sessions/review-route-session/cells/a..b/review-diff?agent_id=worker-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(invalid_cell.status(), StatusCode::BAD_REQUEST);

    let missing_session = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/review-route-session/cells/primary/review-diff?agent_id=worker-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_session.status(), StatusCode::NOT_FOUND);
}

// G57 uses an admitted stub runtime and a recording transport; no external CLI.
struct G57RecordingTransport {
    messages: parking_lot::Mutex<Vec<String>>,
    events: tokio::sync::broadcast::Sender<crate::transport::AgentEvent>,
    fail: std::sync::atomic::AtomicBool,
}
#[async_trait::async_trait]
impl crate::transport::AgentTransport for G57RecordingTransport {
    async fn start(&self) -> Result<(), String> {
        Ok(())
    }
    async fn send(&self, text: &str) -> Result<crate::delivery::Delivery, String> {
        self.send_input(text, true)
    }
    async fn interrupt(&self) -> Result<(), String> {
        Ok(())
    }
    async fn stop(&self) -> Result<(), String> {
        Ok(())
    }
    fn stop_sync(&self) -> Result<(), String> {
        Ok(())
    }
    fn send_input(&self, text: &str, submit: bool) -> Result<crate::delivery::Delivery, String> {
        assert!(submit, "approval decisions must submit a turn");
        self.messages.lock().push(text.into());
        if self.fail.load(std::sync::atomic::Ordering::Acquire) {
            return Err("ambiguous send failure".into());
        }
        Ok(crate::delivery::Delivery::protocol_turn_started(
            "approval-turn".into(),
        ))
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<crate::transport::AgentEvent> {
        self.events.subscribe()
    }
    fn capabilities(&self) -> crate::transport::Capabilities {
        crate::transport::Capabilities {
            has_terminal: false,
            can_interrupt: true,
            supports_approvals: true,
            event_source: crate::transport::EventSource::Protocol,
        }
    }
}
async fn g57_approval_fixture() -> (
    Arc<AppState>,
    crate::actions::ActionRegistry,
    Arc<G57RecordingTransport>,
) {
    let state = setup_test_state().await;
    let agent_id = "approval-session-queen";
    let mut session = make_test_session_with_agents("approval-session", ".", &[agent_id, "approval-session-worker-1", "approval-session-worker-2"]);
    session.agents[0].role = AgentRole::Queen;
    state.session_controller.read().insert_test_session(session);
    state
        .storage
        .create_session_dir("approval-session")
        .unwrap();
    state
        .pty_manager
        .read()
        .create_session(
            agent_id.into(),
            AgentRole::Queen,
            "fixture-shell",
            &[],
            None,
            80,
            24,
        )
        .unwrap();
    let transport = Arc::new(G57RecordingTransport {
        messages: parking_lot::Mutex::new(Vec::new()),
        events: tokio::sync::broadcast::channel(8).0,
        fail: std::sync::atomic::AtomicBool::new(false),
    });
    state
        .transports()
        .register("approval-session", agent_id, None, transport.clone())
        .unwrap();
    (state, crate::actions::build_registry(), transport)
}
fn g57_request_input() -> serde_json::Value {
    serde_json::json!({"session_id":"approval-session", "target_agent_id":"approval-session-queen", "title":"Review patch", "description":"Synthetic change"})
}
async fn g57_http_request(state: &Arc<AppState>, input: serde_json::Value, tokens: &[axum::http::HeaderValue]) -> axum::response::Response {
    let mut request = Request::builder().method("POST").uri("/api/actions/approval.request")
        .header("Content-Type", "application/json");
    for token in tokens {
        request = request.header("X-Hive-Agent-Token", token);
    }
    create_router(state.clone()).oneshot(request.body(Body::from(input.to_string())).unwrap()).await.unwrap()
}

#[tokio::test]
async fn g57_approval_request_requires_a_valid_same_session_agent_credential() {
    let (state, registry, _) = g57_approval_fixture().await;
    let token = state.pty_manager.read().mint_heartbeat_token_for_test("approval-session-worker-1", "approval-session", false);
    let foreign = state.pty_manager.read().mint_heartbeat_token_for_test("other-worker", "other-session", false);
    let orphan = state.pty_manager.read().mint_heartbeat_token_for_test("removed-worker", "approval-session", false);
    for tokens in [vec![], vec!["invalid".parse().unwrap()], vec!["".parse().unwrap()],
        vec![axum::http::HeaderValue::from_bytes(&[0xff]).unwrap()], vec![foreign.parse().unwrap()],
        vec![token.parse().unwrap(), token.parse().unwrap()]] {
        assert_eq!(g57_http_request(&state, g57_request_input(), &tokens).await.status(), StatusCode::UNAUTHORIZED,
            "approval requests require one valid same-session credential");
    }
    assert!(!g57_http_request(&state, g57_request_input(), &[orphan.parse().unwrap()]).await.status().is_success(),
        "a credential whose owner left the session has no approval authority");
    let mut forged = g57_request_input();
    forged["requester_agent_id"] = serde_json::json!("approval-session-worker-2");
    assert_eq!(g57_http_request(&state, forged, &[token.parse().unwrap()]).await.status(), StatusCode::BAD_REQUEST);
    assert!(registry.dispatch("approval.request", &crate::actions::ActionContext::new(crate::actions::Caller::Http, state.clone()), g57_request_input()).await.is_err(),
        "direct dispatch cannot bypass requester authentication");
    assert!(state.pending_approvals.lock().is_empty());
    assert!(state.storage.read_conversation("approval-session", "approval-session-queen", None).await.unwrap().is_empty());
    // Approval-specific authentication leaves the other action endpoints unchanged.
    let response = create_router(state).oneshot(Request::builder().method("POST").uri("/api/actions/no-such-action")
        .header("Content-Type", "application/json").body(Body::from("{}" )).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn g57_approval_request_persists_and_delivers_authenticated_provenance() {
    use crate::actions::{ActionContext, Caller};
    let (state, registry, transport) = g57_approval_fixture().await;
    let requester = "approval-session-worker-1";
    let token = state.pty_manager.read().mint_heartbeat_token_for_test(requester, "approval-session", false);
    let mut events = state.event_bus.subscribe_session("approval-session".into());
    let response = g57_http_request(&state, g57_request_input(), &[token.parse().unwrap()]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let output: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(output["data"]["requesterAgentId"], requester, "the credential owner is the requester");
    let id = output["data"]["approvalId"].as_str().unwrap();
    let messages = state.storage.read_conversation("approval-session", "approval-session-queen", None).await.unwrap();
    assert_eq!(messages[0].data.as_ref().unwrap()["requesterAgentId"], requester);
    let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv()).await.unwrap().unwrap();
    assert_eq!(event.payload["data"]["requesterAgentId"], requester);
    registry.dispatch("approval.resolve", &ActionContext::new(Caller::Frontend, state.clone()), g57_decision(id)).await.unwrap();
    let delivered: serde_json::Value = serde_json::from_str(&transport.messages.lock()[0]).unwrap();
    assert_eq!(delivered["requester_agent_id"], requester);
}

#[tokio::test]
async fn g57_approval_cap_is_per_requester_with_a_global_ceiling() {
    let (state, registry, _) = g57_approval_fixture().await;
    let id = g57_request(&state, &registry).await;
    let pending = state.pending_approvals.lock()[&id].clone();
    {
        let mut approvals = state.pending_approvals.lock();
        for index in 1..1024 { approvals.insert(format!("cap-{index}"), pending.clone()); }
    }
    let queen_token = state.pty_manager.read().mint_heartbeat_token_for_test("approval-session-queen", "approval-session", true);
    assert_eq!(g57_http_request(&state, g57_request_input(), &[queen_token.parse().unwrap()]).await.status(), StatusCode::CONFLICT);
    let worker_token = state.pty_manager.read().mint_heartbeat_token_for_test("approval-session-worker-1", "approval-session", false);
    assert_eq!(g57_http_request(&state, g57_request_input(), &[worker_token.parse().unwrap()]).await.status(), StatusCode::OK,
        "another requester retains capacity when one reaches its cap");
    {
        let mut approvals = state.pending_approvals.lock();
        for index in 1025..8192 { approvals.insert(format!("cap-{index}"), pending.clone()); }
    }
    let worker_token = state.pty_manager.read().mint_heartbeat_token_for_test("approval-session-worker-2", "approval-session", false);
    assert_eq!(g57_http_request(&state, g57_request_input(), &[worker_token.parse().unwrap()]).await.status(), StatusCode::CONFLICT,
        "a separate global ceiling still bounds memory");
}
async fn g57_request(state: &Arc<AppState>, registry: &crate::actions::ActionRegistry) -> String {
    let mut context = crate::actions::ActionContext::new(crate::actions::Caller::Http, state.clone());
    context.requester_agent_id = Some("approval-session-queen".into());
    let output = registry.dispatch("approval.request", &context, serde_json::json!({
        "session_id":"approval-session", "target_agent_id":"approval-session-queen", "title":"Apply the reviewed patch?", "description":"Synthetic demo change"
    })).await.unwrap();
    output["data"]["approvalId"].as_str().unwrap().into()
}
fn g57_decision(id: &str) -> serde_json::Value {
    serde_json::json!({"session_id":"approval-session", "approval_id":id, "decision":"approved"})
}
#[tokio::test]
async fn g57_approval_drives_queen_once_and_rejects_replay() {
    use crate::actions::{ActionContext, Caller};
    let (state, registry, transport) = g57_approval_fixture().await;
    let id = g57_request(&state, &registry).await;
    let context = ActionContext::new(Caller::Frontend, state.clone());
    let messages = state
        .storage
        .read_conversation("approval-session", "approval-session-queen", None)
        .await
        .unwrap();
    assert_eq!(messages[0].renderer.as_deref(), Some("approval"));
    assert_eq!(messages[0].data.as_ref().unwrap()["approvalId"], id);
    let output = registry
        .dispatch("approval.resolve", &context, g57_decision(&id))
        .await
        .unwrap();
    assert_eq!(output["delivered"], true);
    let delivered: serde_json::Value = serde_json::from_str(&transport.messages.lock()[0]).unwrap();
    assert_eq!(delivered["approval_id"], id);
    assert_eq!(delivered["decision"], "approved");
    assert_eq!(delivered["title"], "Apply the reviewed patch?");
    assert!(
        registry
            .dispatch("approval.resolve", &context, g57_decision(&id))
            .await
            .is_err(),
        "single-use approval must reject replay"
    );
    assert_eq!(
        transport.messages.lock().len(),
        1,
        "replay must never drive the target again"
    );
}
#[tokio::test]
async fn g57_approval_rejects_nonfrontend_forged_cross_session_and_expired() {
    use crate::actions::{ActionContext, Caller};
    let (state, registry, transport) = g57_approval_fixture().await;
    let id = g57_request(&state, &registry).await;
    for caller in [Caller::Http, Caller::Agent, Caller::Cli] {
        let error = registry
            .dispatch(
                "approval.resolve",
                &ActionContext::new(caller, state.clone()),
                g57_decision(&id),
            )
            .await
            .unwrap_err();
        assert!(error.message.contains("Tauri commands"));
    }
    let context = ActionContext::new(Caller::Frontend, state.clone());
    let mut wrong_session = g57_decision(&id);
    wrong_session["session_id"] = serde_json::json!("another-session");
    assert!(registry
        .dispatch("approval.resolve", &context, wrong_session)
        .await
        .is_err());
    assert!(registry
        .dispatch("approval.resolve", &context, g57_decision("forged-id"))
        .await
        .is_err());
    let mut forged_target = g57_decision(&id);
    forged_target["target_agent_id"] = serde_json::json!("another-agent");
    assert!(registry
        .dispatch("approval.resolve", &context, forged_target)
        .await
        .is_err());
    state
        .pending_approvals
        .lock()
        .get_mut(&id)
        .unwrap()
        .expires_at = chrono::Utc::now() - chrono::Duration::seconds(1);
    let error = registry
        .dispatch("approval.resolve", &context, g57_decision(&id))
        .await
        .unwrap_err();
    assert!(error.message.starts_with("[approval_consumed] "), "expired approvals must keep the UI card consumed");
    assert!(transport.messages.lock().is_empty());
}
#[tokio::test]
async fn g57_concurrent_and_ambiguous_approval_decisions_are_single_use() {
    use crate::actions::{ActionContext, Caller};
    let (state, registry, transport) = g57_approval_fixture().await;
    let id = g57_request(&state, &registry).await;
    let context = ActionContext::new(Caller::Frontend, state.clone());
    let (first, second) = tokio::join!(
        registry.dispatch("approval.resolve", &context, g57_decision(&id)),
        registry.dispatch("approval.resolve", &context, g57_decision(&id))
    );
    assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
    assert_eq!(transport.messages.lock().len(), 1);
    let id = g57_request(&state, &registry).await;
    transport
        .fail
        .store(true, std::sync::atomic::Ordering::Release);
    let error = registry
        .dispatch("approval.resolve", &context, g57_decision(&id))
        .await
        .unwrap_err();
    assert!(error.message.starts_with("[approval_consumed] "), "ambiguous delivery failures must keep the UI card consumed");
    assert!(registry
        .dispatch("approval.resolve", &context, g57_decision(&id))
        .await
        .is_err());
    assert_eq!(
        transport.messages.lock().len(),
        2,
        "ambiguous failure cannot retry a consumed request"
    );
}
#[tokio::test]
async fn g57_approval_rejects_a_replaced_runtime() {
    use crate::actions::{ActionContext, Caller};
    let (state, registry, transport) = g57_approval_fixture().await;
    let id = g57_request(&state, &registry).await;
    let manager = state.pty_manager.read();
    manager.kill("approval-session-queen").unwrap();
    manager
        .create_session(
            "approval-session-queen".into(),
            AgentRole::Queen,
            "fixture-shell",
            &[],
            None,
            80,
            24,
        )
        .unwrap();
    drop(manager);
    assert!(registry
        .dispatch(
            "approval.resolve",
            &ActionContext::new(Caller::Frontend, state),
            g57_decision(&id)
        )
        .await
        .is_err());
    assert!(transport.messages.lock().is_empty());
}

#[tokio::test]
async fn g57_approval_request_rejects_credentials_before_any_persistence() {
    use crate::actions::{ActionContext, Caller};
    let (state, registry, transport) = g57_approval_fixture().await;
    let token = state.pty_manager.read().mint_heartbeat_token_for_test(
        "approval-session-queen",
        "approval-session",
        true,
    );
    let split = format!("{}\t{}", &token[..32], &token[32..]);
    let mut context = ActionContext::new(Caller::Http, state.clone());
    context.requester_agent_id = Some("approval-session-queen".into());
    let mut events = state.event_bus.subscribe_session("approval-session".into());
    for field in ["title", "description"] {
        for credential in [&token, &split] {
            let mut input = serde_json::json!({"session_id":"approval-session", "target_agent_id":"approval-session-queen", "title":"Review patch", "description":"Synthetic change"});
            input[field] = serde_json::Value::String(credential.clone());
            let result = registry.dispatch("approval.request", &context, input).await;
            assert!(
                result.is_err(),
                "approval credentials must be rejected before persistence"
            );
            assert!(result.err().unwrap().message.contains("credential"));
        }
    }
    assert!(
        state.pending_approvals.lock().is_empty(),
        "rejected payloads cannot create pending approvals"
    );
    assert!(
        state
            .storage
            .read_conversation("approval-session", "approval-session-queen", None)
            .await
            .unwrap()
            .is_empty(),
        "credentials cannot enter conversation storage"
    );
    assert!(transport.messages.lock().is_empty());
    while let Ok(Ok(event)) = tokio::time::timeout(std::time::Duration::from_millis(30), events.recv()).await {
        assert_ne!(
            event.event_type,
            crate::domain::event::EventType::ConversationMessage,
            "rejected credentials cannot enter live conversation events"
        );
    }
}
