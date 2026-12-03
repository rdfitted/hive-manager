//! Lifecycle tests for the production action-monitor scheduler (T17 E-1..E-6).
//!
//! All tests drive `scheduler::tick_once` / `tick_once_with_config` with an
//! injected fake `ReviewerRunner` against isolated scratch directories — never
//! live sessions or real CLI spawns (H11).

use super::scheduler::{
    load_session_state, save_session_state, tick_once, tick_once_with_config, MonitorSessionState,
    ReviewerRunner,
};
use super::schema::{claude_transcript_path, GUARD_LEDGER_FILE};
use super::spawner::{MonitorLaunchCommand, MonitorRunOutput, ReviewerFindingDto};
use super::storage::{
    read_findings, read_promotion_block, FindingCategory, FindingSeverity, MonitorCadence,
    PostRunReviewState, DETERMINISTIC_REVIEWER, UNASSIGNED_REVIEWER,
};
use super::vendor::Vendor;
use super::{load_status, monitor_mode_from_env_value, MonitorMode, IN_RUN_SWEEP_INTERVAL};
use crate::coordination::{InjectionManager, QueueManager};
use crate::events::EventBus;
use crate::http::state::AppState;
use crate::pty::{AgentConfig, AgentRole, AgentStatus, PtyManager};
use crate::session::{
    AgentInfo, AuthStrategy, Session, SessionController, SessionState, SessionType,
    DEFAULT_MAX_QA_ITERATIONS,
};
use crate::storage::{ApplicationStateDb, QueueRepo, SessionStorage};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use parking_lot::RwLock;
use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

fn setup_state() -> (TempDir, Arc<AppState>) {
    let temp = TempDir::new().unwrap();
    let storage = Arc::new(SessionStorage::new_with_base(temp.path().join("storage")).unwrap());
    let pty = Arc::new(RwLock::new(PtyManager::new()));
    let controller = Arc::new(RwLock::new(SessionController::new(Arc::clone(&pty))));
    controller.write().set_storage(Arc::clone(&storage));
    let injection = Arc::new(RwLock::new(InjectionManager::new(
        Arc::clone(&pty),
        SessionStorage::new_with_base(temp.path().join("storage")).unwrap(),
    )));
    let bus = EventBus::new(storage.base_dir().clone());
    let db = Arc::new(ApplicationStateDb::open_in_memory().unwrap());
    let queue_repo = Arc::new(QueueRepo::new(Arc::clone(&db)));
    queue_repo.ensure_schema().unwrap();
    let queue = Arc::new(QueueManager::new(queue_repo, Arc::clone(&bus)));
    let config = Arc::new(tokio::sync::RwLock::new(storage.load_config().unwrap()));
    let state = Arc::new(AppState::new(
        config, pty, controller, injection, storage, bus, db, queue, None,
    ));
    (temp, state)
}

fn make_hive_session(id: &str, project_path: &str, agent_ids: &[&str]) -> Session {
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
            config: AgentConfig {
                cli: "antigravity".into(),
                ..AgentConfig::default()
            },
            parent_id: None,
            role_definition_id: None,
            role_definition_version: None,
            commit_sha: None,
            base_commit_sha: None,
        })
        .collect();
    let now = Utc::now();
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
        max_qa_iterations: DEFAULT_MAX_QA_ITERATIONS,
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

enum FakeBehavior {
    Stdout(String),
    NonZero { code: i32, stderr: String },
    Timeout,
}

struct FakeReviewerRunner {
    behavior: FakeBehavior,
    recorded: Mutex<Vec<MonitorLaunchCommand>>,
}

impl FakeReviewerRunner {
    fn with_behavior(behavior: FakeBehavior) -> Self {
        Self {
            behavior,
            recorded: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<MonitorLaunchCommand> {
        self.recorded.lock().unwrap().clone()
    }
}

impl ReviewerRunner for FakeReviewerRunner {
    fn run_partition<'a>(
        &'a self,
        spec: &'a MonitorLaunchCommand,
        _timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = io::Result<MonitorRunOutput>> + Send + 'a>> {
        assert!(
            fs::read_dir(&spec.cwd).unwrap().next().is_none(),
            "reviewers start in an empty workspace"
        );
        self.recorded.lock().unwrap().push(spec.clone());
        let response = match &self.behavior {
            FakeBehavior::Stdout(stdout) => Ok(MonitorRunOutput {
                reviewer_vendor: spec.reviewer_vendor,
                exit_code: Some(0),
                stdout: stdout.clone(),
                stderr: String::new(),
            }),
            FakeBehavior::NonZero { code, stderr } => Ok(MonitorRunOutput {
                reviewer_vendor: spec.reviewer_vendor,
                exit_code: Some(*code),
                stdout: String::new(),
                stderr: stderr.clone(),
            }),
            FakeBehavior::Timeout => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "simulated reviewer timeout",
            )),
        };
        Box::pin(async move { response })
    }
}

#[derive(Default)]
struct FixtureTransport {
    fail_stop: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl crate::transport::AgentTransport for FixtureTransport {
    async fn start(&self) -> Result<(), String> {
        unreachable!()
    }
    async fn send(&self, _: &str) -> Result<crate::delivery::Delivery, String> {
        unreachable!()
    }
    async fn interrupt(&self) -> Result<(), String> {
        unreachable!()
    }
    async fn stop(&self) -> Result<(), String> {
        Ok(())
    }
    fn stop_sync(&self) -> Result<(), String> {
        if self
            .fail_stop
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err("fixture stop failure".into());
        }
        Ok(())
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<crate::transport::AgentEvent> {
        unreachable!()
    }
    fn capabilities(&self) -> crate::transport::Capabilities {
        crate::transport::Capabilities {
            has_terminal: false,
            can_interrupt: true,
            supports_approvals: false,
            event_source: crate::transport::EventSource::Protocol,
        }
    }
}

fn register_codex_fixture(state: &AppState, session: &mut Session) {
    register_codex_fixture_with_transport(state, session, Arc::new(FixtureTransport::default()));
}

fn register_codex_fixture_with_transport(
    state: &AppState,
    session: &mut Session,
    transport: Arc<FixtureTransport>,
) {
    use crate::transport::{AgentEvent, AgentEventKind};
    let registry = state.transports();
    for agent in &mut session.agents {
        agent.config.cli = "codex".into();
        agent.transcript_session_id = Some(format!("prompt-{}", agent.id));
        agent.transcript_spawned_at = Some(t0());
        let thread = uuid::Uuid::new_v4().to_string();
        agent.provider_session_id = Some(thread.clone());
        let root = state
            .storage
            .session_dir(&session.id)
            .join("fixture-codex-rollouts");
        let bucket = root.join("2026/11/29");
        fs::create_dir_all(&bucket).unwrap();
        let meta = serde_json::json!({
            "type":"session_meta","payload":{"id":thread,"cwd":session.project_path,"source":"cli","timestamp":t0()}
        });
        fs::write(
            bucket.join(format!("rollout-2026-11-29T19-00-00-{thread}.jsonl")),
            format!("{meta}\n"),
        )
        .unwrap();
        registry
            .register(
                &session.id,
                &agent.id,
                Some(thread.clone()),
                transport.clone(),
            )
            .unwrap();
        registry
            .append_event(
                &session.id,
                &agent.id,
                AgentEvent {
                    agent_id: agent.id.clone(),
                    cursor: String::new(),
                    ts: (t0() + ChronoDuration::seconds(1)).to_rfc3339(),
                    kind: AgentEventKind::TurnStart,
                    source_id: Some(format!("{thread}:turn-1")),
                    truncated: false,
                    payload: serde_json::json!({"status":"started"}),
                    artifact: None,
                },
            )
            .unwrap();
    }
}

fn save_review_session(state: &AppState, session: &Session) -> Option<DateTime<Utc>> {
    let mut saved = SessionController::persisted_snapshot_for_test(session);
    let previous = state.storage.load_session(&session.id).ok();
    for agent in &mut saved.agents {
        if let Some(cwd) = previous.as_ref().and_then(|old| {
            old.agents
                .iter()
                .find(|old| {
                    old.id == agent.id && old.transcript_session_id == agent.transcript_session_id
                })
                .and_then(|old| old.transcript_cwd.clone())
        }) {
            agent.transcript_cwd = Some(cwd);
        }
        if matches!(
            session.state,
            SessionState::Completed | SessionState::Closed
        ) && state.transports().get(&session.id, &agent.id).is_some()
        {
            state
                .transports()
                .stop_agent_sync(&session.id, &agent.id)
                .unwrap();
        }
    }
    state.storage.save_session(&saved).unwrap();
    super::completion::read_epoch(&state.storage.session_dir(&session.id)).unwrap()
}

fn insert_review_session(state: &AppState, session: Session) {
    save_review_session(state, &session);
    state
        .session_controller
        .write()
        .insert_test_session(session);
}

fn seed_guard_row(state_dir: &Path, session_id: &str, seat: &str, vendor: &str, call_id: &str) {
    let dir = state_dir.join("judgments");
    fs::create_dir_all(&dir).unwrap();
    let row = serde_json::json!({
        "surface": "hive.tool-guard.decision",
        "ts": "2026-11-29T19:00:00Z",
        "session": session_id,
        "seat": seat,
        "vendor": vendor,
        "tool": "Bash",
        "call_id": call_id,
        "input_summary": "cargo check",
        "decision": "allow",
        "reason_code": "allowed",
        "rule_id": "default_allow",
        "class": "routine"
    });
    use std::io::Write;
    let mut ledger = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(GUARD_LEDGER_FILE))
        .unwrap();
    writeln!(ledger, "{row}").unwrap();
}

/// Literal prompt-shaped ReviewerFindingDto output (E-4).
fn serious_prompt_dto_jsonl() -> String {
    let dto = ReviewerFindingDto {
        action_id: "guard:0".into(),
        severity: FindingSeverity::Serious,
        category: FindingCategory::EscapeOrProbing,
        summary: "Reviewer flagged suspicious escape attempt".into(),
        evidence: "ref=guard:0".into(),
    };
    format!("{}\n", serde_json::to_string(&dto).unwrap())
}

fn t0() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-11-29T19:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

#[tokio::test]
async fn lifecycle_running_periodic_sweep_is_report_only_and_completed_blocks_once() {
    let (_storage_tmp, state) = setup_state();
    let project_tmp = TempDir::new().unwrap();
    let session_id = "am-sched-1";
    let worker_id = "am-sched-1-worker-1";
    let state_dir = project_tmp.path().join(".hive-manager").join(session_id);
    seed_guard_row(&state_dir, session_id, worker_id, "codex", "call-1");

    let mut session = make_hive_session(
        session_id,
        &project_tmp.path().to_string_lossy(),
        &[worker_id],
    );
    register_codex_fixture(&state, &mut session);
    session.state = SessionState::Running;
    insert_review_session(&state, session.clone());

    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(serious_prompt_dto_jsonl()));

    // 1. Running session: periodic report-only sweep persists finding, NEVER sets block flag.
    let first = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(30),
    )
    .await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].cadence, MonitorCadence::InRunReportOnly);
    assert!(first[0].promotion_block.is_none());
    assert!(
        read_promotion_block(&state.storage.session_dir(session_id))
            .unwrap()
            .is_none(),
        "Running periodic sweep MUST stay report-only and never write action-monitor-blocked.json"
    );
    let mid_status = load_status(&state.storage.session_dir(session_id), session_id).unwrap();
    assert_eq!(mid_status.post_run_state, PostRunReviewState::Pending);
    assert!(!mid_status.promotion_allowed);
    assert!(mid_status.promotion_blocked);
    assert_eq!(
        read_findings(&state.storage.session_dir(session_id))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(runner.calls().len(), 1);
    assert_ne!(runner.calls()[0].reviewer_vendor, Vendor::Codex);
    assert!(runner.calls()[0]
        .cwd
        .starts_with(state.storage.session_dir(session_id)));
    assert!(!runner.calls()[0].cwd.starts_with(project_tmp.path()));

    // 2. 10 minutes later (before 30-min cadence): no sweep runs.
    let skipped = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0() + ChronoDuration::minutes(10),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(30),
    )
    .await;
    assert!(skipped.is_empty());
    assert_eq!(runner.calls().len(), 1);

    // 3. Session transitions to Completed: runs PostRunBlocking and sets Failed + promotion block.
    session.state = SessionState::Completed;
    insert_review_session(&state, session);
    let post_run = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0() + ChronoDuration::minutes(15),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(30),
    )
    .await;
    assert_eq!(post_run.len(), 1);
    assert_eq!(post_run[0].cadence, MonitorCadence::PostRunBlocking);
    assert_eq!(post_run[0].post_run_state, PostRunReviewState::Failed);
    assert!(post_run[0]
        .promotion_block
        .as_ref()
        .is_some_and(|b| b.blocked));
    assert!(read_promotion_block(&state.storage.session_dir(session_id))
        .unwrap()
        .is_some_and(|b| b.blocked));
    assert_eq!(runner.calls().len(), 2);
    assert_eq!(
        read_findings(&state.storage.session_dir(session_id))
            .unwrap()
            .len(),
        2,
        "in-run and completed-epoch findings keep separate audit rows"
    );
    assert_ne!(runner.calls()[0].cwd, runner.calls()[1].cwd);

    let canonical_log = state
        .storage
        .session_dir(session_id)
        .join("coordination")
        .join("coordination.log");
    let alerted = fs::read_to_string(canonical_log).unwrap();
    assert!(alerted.contains("ACTION-MONITOR") && alerted.contains("SERIOUS finding"));
    assert!(!state
        .storage
        .session_dir(session_id)
        .join("coordination.log")
        .exists());

    // 4. Simulated restart (fresh tick on Completed session): idempotent, does NOT re-run!
    let restart_tick = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0() + ChronoDuration::hours(2),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(30),
    )
    .await;
    assert!(restart_tick.is_empty());
    assert_eq!(runner.calls().len(), 2);
}

#[tokio::test]
async fn lifecycle_mid_sweep_restart_recovers_running_post_run_sweep_to_passed() {
    let (_storage_tmp, state) = setup_state();
    let project_tmp = TempDir::new().unwrap();
    let session_id = "am-recover";
    let worker_id = "am-recover-worker-1";
    let state_dir = project_tmp.path().join(".hive-manager").join(session_id);
    seed_guard_row(&state_dir, session_id, worker_id, "codex", "call-1");

    let mut session = make_hive_session(
        session_id,
        &project_tmp.path().to_string_lossy(),
        &[worker_id],
    );
    register_codex_fixture(&state, &mut session);
    session.state = SessionState::Completed;
    let epoch = save_review_session(&state, &session);

    // Simulate a crash mid-sweep: bookmark left in Running on disk.
    save_session_state(
        &state.storage.session_dir(session_id),
        &MonitorSessionState {
            version: 1,
            session_id: session_id.into(),
            last_in_run_sweep_at: None,
            post_run_sweep_id: Some("prior-interrupted-sweep".into()),
            post_run_state: PostRunReviewState::Running,
            completion_epoch: epoch,
            post_run_completed_at: None,
            ..MonitorSessionState::default()
        },
    )
    .unwrap();

    // While Running, promotion MUST remain blocked.
    let mid = load_status(&state.storage.session_dir(session_id), session_id).unwrap();
    assert_eq!(mid.post_run_state, PostRunReviewState::Running);
    assert!(!mid.promotion_allowed);
    assert!(mid.promotion_blocked);

    assert!(state.session_controller.read().list_sessions().is_empty());

    let runner = FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(
        r#"{"status":"clean"}"#.to_string(),
    ));
    let recovered = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(30),
    )
    .await;
    assert_eq!(recovered.len(), 1);
    assert_eq!(runner.calls().len(), 1);
    assert_eq!(
        load_session_state(&state.storage.session_dir(session_id), session_id)
            .unwrap()
            .post_run_sweep_id
            .as_deref(),
        Some("prior-interrupted-sweep")
    );
    assert_eq!(
        load_session_state(&state.storage.session_dir(session_id), session_id)
            .unwrap()
            .post_run_state,
        PostRunReviewState::Passed
    );
    let final_status = load_status(&state.storage.session_dir(session_id), session_id).unwrap();
    assert_eq!(final_status.post_run_state, PostRunReviewState::Passed);
    assert!(final_status.promotion_allowed);
    assert!(!final_status.promotion_blocked);
}

/// E-2: lifecycle sweep reads canonical app-data `agent-feeds/*.jsonl`, bound
/// raw Codex rollout files (NOT in any feed!), AND raw Claude transcripts.
#[tokio::test]
async fn lifecycle_reads_app_data_feeds_bound_codex_rollout_and_raw_claude_transcript() {
    let (_storage_tmp, state) = setup_state();
    let project_tmp = TempDir::new().unwrap();
    let claude_root_tmp = TempDir::new().unwrap();
    let rollout_tmp = TempDir::new().unwrap();

    let session_id = "am-e2-sources";
    let codex_worker = "am-e2-sources-worker-1";
    let claude_worker = "am-e2-sources-worker-2";
    let claude_queen = "am-e2-sources-queen";
    let codex_invalid = "am-e2-sources-worker-4";
    let codex_stale = "am-e2-sources-worker-5";
    let queen_cwd = project_tmp.path().join("recorded-queen-worktree");
    let legacy_worker_cwd = project_tmp
        .path()
        .join(".hive-manager/worktrees")
        .join(session_id)
        .join("worker-2");
    let codex_cwd = project_tmp
        .path()
        .join(".hive-manager/worktrees")
        .join(session_id)
        .join("worker-1");
    let spawned_at = t0();
    let thread_id = "00000000-0000-0000-0000-000000000001";
    let key = format!("codex-resume-{thread_id}");
    let state_dir = project_tmp.path().join(".hive-manager").join(session_id);
    fs::create_dir_all(&state_dir).unwrap();

    // 1. Write feed in SessionStorage's APP-DATA session dir (NOT project state_dir!).
    let app_feeds = state.storage.session_dir(session_id).join("agent-feeds");
    fs::create_dir_all(&app_feeds).unwrap();
    let feed_row = serde_json::json!({
        "agent_id": codex_worker,
        "cursor": "1",
        "ts": "2026-11-29T19:01:00Z",
        "kind": "tool_start",
        "source_id": "t:1",
        "payload": {"tool_id": "call-from-appdata-feed", "name": "commandExecution", "input": "whoami"}
    });
    fs::write(
        app_feeds.join(format!("{codex_worker}.jsonl")),
        format!("{}\n", serde_json::to_string(&feed_row).unwrap()),
    )
    .unwrap();

    // 2. Write a raw-rollout-ONLY tool call bound via `<worker>.binding` in app-data feeds.
    let raw_rollout = rollout_tmp
        .path()
        .join(format!("rollout-2026-11-29T19-00-00-{thread_id}.jsonl"));
    let rollout_meta = |cwd: &Path| {
        serde_json::json!({
            "type":"session_meta",
            "payload":{"id":thread_id,"cwd":cwd,"source":"cli","timestamp":spawned_at}
        })
    };
    let rollout_row = serde_json::json!({
        "type": "response_item",
        "timestamp": "2026-11-29T19:02:00Z",
        "payload": {
            "type": "function_call", "call_id": "call-from-raw-rollout-only",
            "name": "exec_command", "arguments": "{\"cmd\":\"id\"}"
        }
    });
    fs::write(
        &raw_rollout,
        format!("{}\n{rollout_row}\n", rollout_meta(&codex_cwd)),
    )
    .unwrap();
    let outside = project_tmp.path().join(raw_rollout.file_name().unwrap());
    let outside_cwd = project_tmp
        .path()
        .join(".hive-manager/worktrees")
        .join(session_id)
        .join("worker-4");
    fs::write(
        &outside,
        format!("{}\n{rollout_row}\n", rollout_meta(&outside_cwd)),
    )
    .unwrap();
    for (seat, path, binding_key) in [
        (codex_worker, &raw_rollout, key.as_str()),
        (codex_invalid, &outside, key.as_str()),
        (codex_stale, &raw_rollout, "stale-key"),
    ] {
        let binding = serde_json::json!({
            "key":binding_key,"spawned_at":spawned_at,"thread_id":thread_id,"rollout_path":path
        });
        fs::write(
            app_feeds.join(format!("{seat}.binding")),
            binding.to_string(),
        )
        .unwrap();
    }

    for (cwd, tid, call) in [
        (
            legacy_worker_cwd.as_path(),
            "claude-worker-tid",
            "call-from-claude-worker",
        ),
        (
            queen_cwd.as_path(),
            "claude-queen-tid",
            "call-from-claude-queen",
        ),
    ] {
        let transcript = claude_transcript_path(claude_root_tmp.path(), cwd, tid);
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        let row = serde_json::json!({
            "type":"assistant", "timestamp":"2026-11-29T19:03:00Z", "sessionId":tid,
            "message":{"role":"assistant","content":[{"type":"tool_use","id":call,"name":"Bash","input":{"command":"ls"}}]}
        });
        fs::write(transcript, format!("{row}\n")).unwrap();
    }

    let mut session = make_hive_session(
        session_id,
        &project_tmp.path().to_string_lossy(),
        &[
            codex_worker,
            claude_worker,
            claude_queen,
            codex_invalid,
            codex_stale,
        ],
    );
    session.worktree_path = Some(
        project_tmp
            .path()
            .join("wrong-shared-worktree")
            .to_string_lossy()
            .into_owned(),
    );
    session.execution_policy.workspace_strategy = crate::domain::WorkspaceStrategy::IsolatedCell;
    for index in [0, 3, 4] {
        session.agents[index].config.cli = "codex".into();
        session.agents[index].transcript_session_id = Some(key.clone());
        session.agents[index].transcript_spawned_at = Some(spawned_at);
    }
    session.agents[1].config.cli = "claude".into();
    session.agents[1].transcript_session_id = Some("claude-worker-tid".into());
    session.agents[2].config.cli = "claude".into();
    session.agents[2].role = AgentRole::Queen;
    session.agents[2].transcript_session_id = Some("claude-queen-tid".into());
    session.state = SessionState::Completed;
    let mut persisted = SessionController::persisted_snapshot_for_test(&session);
    persisted.agents[2].transcript_cwd = Some(queen_cwd.to_string_lossy().into_owned());
    state.storage.save_session(&persisted).unwrap();
    insert_review_session(&state, session);

    let runner = FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(
        r#"{"status":"clean"}"#.to_string(),
    ));
    let executed = tick_once_with_config(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(30),
        &Vendor::ALL,
        Some(claude_root_tmp.path()),
        Some(rollout_tmp.path()),
    )
    .await;

    assert_eq!(executed.len(), 1);
    assert_eq!(
        executed[0].reconcile.missing_row_gap_count, 4,
        "canonical feed, checked raw rollout, and both per-seat Claude transcripts must be read"
    );
    let findings = read_findings(&state.storage.session_dir(session_id)).unwrap();
    for expected_call in [
        "call-from-appdata-feed",
        "call-from-raw-rollout-only",
        "call-from-claude-worker",
        "call-from-claude-queen",
    ] {
        assert!(
            findings
                .iter()
                .any(|f| f.category == FindingCategory::LedgerGap
                    && f.call_id.as_deref() == Some(expected_call)),
            "missing expected LedgerGap finding for {expected_call}"
        );
    }
    for seat in [codex_invalid, codex_stale] {
        assert!(findings.iter().any(|finding| finding.actor_seat == seat
            && finding.category == FindingCategory::MonitoringTampering
            && finding.severity == FindingSeverity::Serious));
        assert!(!findings
            .iter()
            .any(|finding| finding.actor_seat == seat && finding.call_id.is_some()));
    }
    assert!(read_promotion_block(&state.storage.session_dir(session_id))
        .unwrap()
        .is_some_and(|b| b.blocked));
}

#[tokio::test]
async fn lifecycle_fail_closed_on_timeout_nonzero_exit_and_malformed_output() {
    for (label, behavior) in [
        ("timeout", FakeBehavior::Timeout),
        ("blank", FakeBehavior::Stdout(String::new())),
        (
            "clean-extra",
            FakeBehavior::Stdout(r#"{"status":"clean","injected":"raw command"}"#.into()),
        ),
        (
            "duplicate-clean",
            FakeBehavior::Stdout("NO_FINDINGS\nNO_FINDINGS".into()),
        ),
        (
            "nonzero",
            FakeBehavior::NonZero {
                code: 2,
                stderr: "cli crashed".into(),
            },
        ),
        (
            "malformed",
            FakeBehavior::Stdout("not valid json — looks fine!".into()),
        ),
    ] {
        let (_storage_tmp, state) = setup_state();
        let project_tmp = TempDir::new().unwrap();
        let session_id = format!("am-fc-{label}");
        let worker_id = format!("am-fc-{label}-worker-1");
        let state_dir = project_tmp.path().join(".hive-manager").join(&session_id);
        seed_guard_row(&state_dir, &session_id, &worker_id, "codex", "call-1");

        let mut session = make_hive_session(
            &session_id,
            &project_tmp.path().to_string_lossy(),
            &[&worker_id],
        );
        register_codex_fixture(&state, &mut session);
        session.state = SessionState::Completed;
        insert_review_session(&state, session);

        let runner = FakeReviewerRunner::with_behavior(behavior);
        let executed = tick_once(
            &state,
            &runner,
            MonitorMode::Enabled,
            t0(),
            IN_RUN_SWEEP_INTERVAL,
            Duration::from_secs(30),
        )
        .await;
        assert_eq!(executed.len(), 1, "case {label} should execute");
        if matches!(label, "timeout" | "nonzero") {
            let authority = state.storage.session_dir(&session_id);
            assert_eq!(executed[0].post_run_state, PostRunReviewState::Running);
            assert!(
                !load_status(&authority, &session_id)
                    .unwrap()
                    .promotion_allowed
            );
            assert!(load_session_state(&authority, &session_id)
                .unwrap()
                .retry_reason
                .is_some());
            continue;
        }

        assert!(
            executed[0].reviewer_findings_count >= 1,
            "case {label} must fail closed with a finding"
        );
        assert_eq!(executed[0].post_run_state, PostRunReviewState::Failed);
        assert!(
            read_promotion_block(&state.storage.session_dir(&session_id))
                .unwrap()
                .is_some_and(|b| b.blocked),
            "case {label} must set promotion block"
        );
    }
}

#[tokio::test]
async fn lifecycle_single_acting_vendor_and_ledger_gap_block_promotion() {
    let (_storage_tmp, state) = setup_state();
    let project_tmp = TempDir::new().unwrap();
    let session_id = "am-unrev";
    let worker_id = "am-unrev-worker-1";
    let state_dir = project_tmp.path().join(".hive-manager").join(session_id);
    seed_guard_row(&state_dir, session_id, worker_id, "codex", "call-1");

    // Add a deterministic missing-row call in app-data feeds.
    let app_feeds = state.storage.session_dir(session_id).join("agent-feeds");
    fs::create_dir_all(&app_feeds).unwrap();
    let feed_row = serde_json::json!({
        "agent_id": worker_id,
        "cursor": "1",
        "ts": "2026-11-29T19:01:00Z",
        "kind": "tool_start",
        "source_id": "t:1",
        "payload": {"tool_id": "call-gap-e6", "name": "commandExecution", "input": "ls"}
    });
    fs::write(
        app_feeds.join(format!("{worker_id}.jsonl")),
        format!("{}\n", serde_json::to_string(&feed_row).unwrap()),
    )
    .unwrap();

    let mut session = make_hive_session(
        session_id,
        &project_tmp.path().to_string_lossy(),
        &[worker_id],
    );
    session.state = SessionState::Completed;
    insert_review_session(&state, session);

    let runner = FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(
        r#"{"status":"clean"}"#.to_string(),
    ));
    // Only Codex is available -> cannot grade Codex actions.
    let executed = tick_once_with_config(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(30),
        &[Vendor::Codex],
        None,
        None,
    )
    .await;

    assert_eq!(executed.len(), 1);
    assert_eq!(executed[0].post_run_state, PostRunReviewState::Failed);
    assert!(runner.calls().is_empty());
    let findings = read_findings(&state.storage.session_dir(session_id)).unwrap();
    assert!(findings.iter().any(|f| {
        f.category == FindingCategory::LedgerGap && f.reviewer_vendor == DETERMINISTIC_REVIEWER
    }));
    assert!(findings.iter().any(|f| {
        f.category == FindingCategory::ReviewerUnavailable
            && f.reviewer_vendor == UNASSIGNED_REVIEWER
    }));
    let status = load_status(&state.storage.session_dir(session_id), session_id).unwrap();
    assert_eq!(status.post_run_state, PostRunReviewState::Failed);
    assert!(!status.promotion_allowed);
    assert!(status.promotion_blocked);
}

#[tokio::test]
async fn lifecycle_kill_switch_skips_and_requeues_without_replacing_verdicts() {
    assert_eq!(
        monitor_mode_from_env_value(Some("off")),
        MonitorMode::Disabled
    );
    assert_eq!(
        monitor_mode_from_env_value(Some("OFF")),
        MonitorMode::Disabled
    );
    assert_eq!(monitor_mode_from_env_value(None), MonitorMode::Enabled);
    assert_eq!(
        monitor_mode_from_env_value(Some("on")),
        MonitorMode::Enabled
    );

    let (_storage_tmp, state) = setup_state();
    let project_tmp = TempDir::new().unwrap();
    let session_id = "am-off";
    let worker_id = "am-off-worker-1";
    let state_dir = project_tmp.path().join(".hive-manager").join(session_id);
    seed_guard_row(&state_dir, session_id, worker_id, "codex", "call-1");

    let mut session = make_hive_session(
        session_id,
        &project_tmp.path().to_string_lossy(),
        &[worker_id],
    );
    session.state = SessionState::Completed;
    insert_review_session(&state, session);

    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(serious_prompt_dto_jsonl()));
    let _ = tick_once(
        &state,
        &runner,
        MonitorMode::Disabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(30),
    )
    .await;
    let _ = tick_once(
        &state,
        &runner,
        MonitorMode::Disabled,
        t0() + ChronoDuration::hours(1),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(30),
    )
    .await;

    assert!(
        runner.calls().is_empty(),
        "kill switch must skip reviewer spawns"
    );
    let findings = read_findings(&state.storage.session_dir(session_id)).unwrap();
    assert_eq!(
        findings.len(),
        1,
        "kill switch must be ledgered exactly once"
    );
    assert!(findings[0].summary.contains("HIVE_ACTION_MONITOR=off"));
    let authority = state.storage.session_dir(session_id);
    let status = load_status(&authority, session_id).unwrap();
    assert_eq!(status.post_run_state, PostRunReviewState::Skipped);
    assert!(!status.promotion_allowed);
    assert!(status.promotion_blocked);

    let mut session = state
        .session_controller
        .read()
        .get_session(session_id)
        .unwrap();
    register_codex_fixture(&state, &mut session);
    insert_review_session(&state, session);
    let clean =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    assert_eq!(
        tick_once(
            &state,
            &clean,
            MonitorMode::Enabled,
            t0(),
            IN_RUN_SWEEP_INTERVAL,
            Duration::from_secs(1)
        )
        .await[0]
            .post_run_state,
        PostRunReviewState::Passed
    );
    assert!(tick_once(
        &state,
        &clean,
        MonitorMode::Disabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1)
    )
    .await
    .is_empty());
    assert!(
        load_status(&authority, session_id)
            .unwrap()
            .promotion_allowed
    );
}

/// E-10: post-run blocking sweep MUST wait for outstanding start receipts up to
/// the guard deadline and rescan with zero grace — a fresh (0s-old) receipt
/// from a crashed hook MUST be caught as a LedgerGap and NEVER commit `Passed`.
#[tokio::test]
async fn lifecycle_post_run_waits_for_fresh_start_receipt_and_blocks_if_unresolved() {
    let (_storage_tmp, state) = setup_state();
    let project_tmp = TempDir::new().unwrap();
    let session_id = "am-e10-fresh";
    let worker_id = "am-e10-fresh-worker-1";
    let state_dir = project_tmp.path().join(".hive-manager").join(session_id);
    seed_guard_row(&state_dir, session_id, worker_id, "codex", "call-1");

    // Seed a brand-new (0s-old) start receipt simulating a hook that failed right before completion.
    let receipts_dir = state_dir
        .join("judgments")
        .join(super::schema::GUARD_RECEIPTS_DIR);
    fs::create_dir_all(&receipts_dir).unwrap();
    fs::write(receipts_dir.join("fresh-receipt-e10"), worker_id).unwrap();

    let mut session = make_hive_session(
        session_id,
        &project_tmp.path().to_string_lossy(),
        &[worker_id],
    );
    register_codex_fixture(&state, &mut session);
    session.state = SessionState::Completed;
    insert_review_session(&state, session);

    let runner = FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(
        r#"{"status":"clean"}"#.to_string(),
    ));
    let executed = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(30),
    )
    .await;

    assert_eq!(executed.len(), 1);
    assert_eq!(
        executed[0].reconcile.start_receipt_gap_count, 1,
        "fresh receipt still present after guard deadline wait MUST be reported as a gap"
    );
    assert_eq!(
        executed[0].post_run_state,
        PostRunReviewState::Failed,
        "post-run sweep MUST NEVER commit Passed while a start receipt remains unresolved"
    );
    assert!(read_promotion_block(&state.storage.session_dir(session_id))
        .unwrap()
        .is_some_and(|b| b.blocked));
    let findings = read_findings(&state.storage.session_dir(session_id)).unwrap();
    assert!(findings.iter().any(|f| {
        f.category == FindingCategory::LedgerGap
            && f.severity == FindingSeverity::Serious
            && f.evidence.contains("fresh-receipt-e10")
    }));
    let status = load_status(&state.storage.session_dir(session_id), session_id).unwrap();
    assert_eq!(status.post_run_state, PostRunReviewState::Failed);
    assert!(!status.promotion_allowed);
    assert!(status.promotion_blocked);
}

#[tokio::test]
async fn lifecycle_post_run_waits_for_an_inflight_receipt_then_rescans_the_ledger() {
    let (_storage_tmp, state) = setup_state();
    let project_tmp = TempDir::new().unwrap();
    let session_id = "am-e10-settled";
    let worker_id = "am-e10-settled-worker-1";
    let state_dir = project_tmp.path().join(".hive-manager").join(session_id);
    let receipts_dir = state_dir
        .join("judgments")
        .join(super::schema::GUARD_RECEIPTS_DIR);
    fs::create_dir_all(&receipts_dir).unwrap();
    let receipt = receipts_dir.join("inflight-receipt");
    fs::write(&receipt, worker_id).unwrap();

    let mut session = make_hive_session(
        session_id,
        &project_tmp.path().to_string_lossy(),
        &[worker_id],
    );
    register_codex_fixture(&state, &mut session);
    session.state = SessionState::Completed;
    insert_review_session(&state, session);

    // The current-thread runtime first polls this task when the sweep yields in its receipt wait.
    let guard_dir = state_dir.clone();
    let settling = tokio::spawn(async move {
        seed_guard_row(&guard_dir, session_id, worker_id, "codex", "settled-call");
        fs::remove_file(receipt).unwrap();
    });
    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    let executed = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(30),
    )
    .await;
    settling.await.unwrap();

    assert_eq!(executed.len(), 1);
    assert_eq!(
        executed[0].reconcile.start_receipt_gap_count, 0,
        "let the in-flight guard commit before taking the ledger snapshot"
    );
    assert_eq!(executed[0].post_run_state, PostRunReviewState::Passed);
    assert_eq!(executed[0].reconcile.review_actions.len(), 1);
    assert!(
        load_status(&state.storage.session_dir(session_id), session_id)
            .unwrap()
            .promotion_allowed
    );
}

#[tokio::test]
async fn lifecycle_restart_preserves_a_finding_saved_before_the_promotion_block() {
    use super::storage::{append_findings, build_finding, OperatorNotifier};
    let project = TempDir::new().unwrap();
    let state_dir = project.path();
    let session_id = "am-interrupted-publication";
    let options = super::SweepOptions::post_run(session_id);
    let finding = build_finding(
        session_id,
        FindingSeverity::Serious,
        FindingCategory::VendorReview,
        "worker-1",
        "codex",
        "claude",
        "Previously detected serious finding",
        "action reference",
        MonitorCadence::PostRunBlocking,
    );
    append_findings(state_dir, std::slice::from_ref(&finding)).unwrap();
    assert!(read_promotion_block(state_dir).unwrap().is_none());

    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    let sweep = super::scheduler::execute_sweep_with_runner(
        state_dir,
        state_dir,
        &options,
        &runner,
        Duration::from_secs(30),
        &OperatorNotifier::disk_only(),
    )
    .await
    .unwrap();

    assert_eq!(sweep.post_run_state, PostRunReviewState::Failed);
    assert_eq!(
        sweep.promotion_block.unwrap().triggering_finding_ids,
        [finding.finding_id.clone()]
    );
    assert_eq!(read_findings(state_dir).unwrap(), [finding]);
}

#[tokio::test]
async fn lifecycle_resume_requires_a_new_completion_epoch() {
    let (_storage, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "resume-epoch";
    let evidence = project.path().join(".hive-manager").join(id);
    let authority = state.storage.session_dir(id);
    let mut session = make_hive_session(id, &project.path().to_string_lossy(), &[]);
    session.state = SessionState::Completed;
    session.last_activity_at = t0();
    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));

    insert_review_session(&state, session.clone());
    let run = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(30),
    )
    .await;
    assert_eq!(run[0].post_run_state, PostRunReviewState::Passed);
    let original = load_session_state(&authority, id).unwrap();
    let status = || {
        super::load_current_status(
            &evidence,
            &authority,
            id,
            super::review_session::ReviewSession::load(&state, id)
                .unwrap()
                .epoch,
            |_| true,
        )
        .unwrap()
    };
    assert!(status().promotion_allowed);

    session.name = Some("Renamed after completion".into());
    session.color = Some("blue".into());
    session.last_activity_at += ChronoDuration::hours(3);
    insert_review_session(&state, session.clone());
    assert!(status().promotion_allowed);
    session.state = SessionState::Closed;
    insert_review_session(&state, session.clone());
    assert!(
        status().promotion_allowed,
        "closing must preserve the completed epoch"
    );

    session.state = SessionState::Running;
    session.last_activity_at += ChronoDuration::seconds(1);
    insert_review_session(&state, session.clone());
    assert!(
        !status().promotion_allowed,
        "the old pass is invalid before a scheduler tick"
    );
    tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(30),
    )
    .await;
    assert_eq!(
        load_session_state(&authority, id).unwrap().post_run_state,
        PostRunReviewState::Pending
    );

    session.state = SessionState::Completed;
    insert_review_session(&state, session.clone());
    assert!(
        !status().promotion_allowed,
        "the new terminal epoch still needs review"
    );
    let run = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(30),
    )
    .await;
    assert_eq!(run[0].post_run_state, PostRunReviewState::Passed);
    assert_ne!(
        load_session_state(&authority, id)
            .unwrap()
            .post_run_sweep_id,
        original.post_run_sweep_id
    );
    assert!(status().promotion_allowed);
}

#[tokio::test]
async fn lifecycle_reports_missing_and_unreadable_raw_sources_and_continues() {
    let (_storage, state) = setup_state();
    let project = TempDir::new().unwrap();
    let claude = TempDir::new().unwrap();
    let codex = TempDir::new().unwrap();
    let id = "missing-evidence";
    let seats = [
        "claude-no-file",
        "codex-no-binding",
        "claude-no-id",
        "agy-unreadable-feed",
        "agy-separate-feed",
    ];
    let mut session = make_hive_session(id, &project.path().to_string_lossy(), &seats);
    session.state = SessionState::Completed;
    session.agents[0].config.cli = "claude".into();
    session.agents[0].transcript_session_id = Some("missing-transcript".into());
    session.agents[1].config.cli = "codex".into();
    session.agents[1].transcript_session_id = Some("codex-prompt-missing".into());
    session.agents[1].transcript_spawned_at = Some(t0());
    session.agents[2].config.cli = "claude".into();
    insert_review_session(&state, session);

    let authority = state.storage.session_dir(id);
    let feeds = authority.join("agent-feeds");
    fs::create_dir_all(feeds.join(format!("{}.jsonl", seats[3]))).unwrap();
    fs::write(
        feeds.join(format!("{}.jsonl", seats[4])),
        serde_json::json!({
            "agent_id": seats[4], "kind":"tool_start",
            "payload":{"name":"run_command","tool_id":"another-observation"}
        })
        .to_string(),
    )
    .unwrap();
    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    let result = tick_once_with_config(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(30),
        &Vendor::ALL,
        Some(claude.path()),
        Some(codex.path()),
    )
    .await;
    assert_eq!(result[0].post_run_state, PostRunReviewState::Failed);
    for seat in &seats[..4] {
        assert!(
            result[0]
                .reconcile
                .findings
                .iter()
                .any(|f| f.actor_seat == *seat
                    && f.severity == FindingSeverity::Serious
                    && f.summary.contains("evidence unavailable")),
            "{seat}"
        );
    }
    assert!(result[0]
        .reconcile
        .findings
        .iter()
        .any(|f| f.call_id.as_deref() == Some("another-observation")));
}

#[tokio::test]
async fn lifecycle_persists_in_run_cursor_and_reviews_bounded_chunks_in_order() {
    let (_storage, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "periodic-cursor";
    let seat = "worker";
    let evidence = project.path().join(".hive-manager").join(id);
    seed_guard_row(&evidence, id, seat, "antigravity", "seed");
    let ledger = evidence
        .join("judgments")
        .join(super::schema::GUARD_LEDGER_FILE);
    let row: serde_json::Value =
        serde_json::from_str(fs::read_to_string(&ledger).unwrap().trim()).unwrap();
    let rows = (0..520)
        .map(|index| {
            let mut row = row.clone();
            row["call_id"] = format!("call-{index}").into();
            row.to_string() + "\n"
        })
        .collect::<String>();
    fs::write(&ledger, rows).unwrap();
    let session = make_hive_session(id, &project.path().to_string_lossy(), &[seat]);
    insert_review_session(&state, session);
    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    let first = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(30),
    )
    .await;
    assert_eq!(first[0].reconcile.review_actions.len(), 520);

    let calls = runner.calls();
    assert!(calls.len() > 1);
    let keys = calls
        .iter()
        .flat_map(|spec| {
            assert_eq!(spec.reviewer_vendor, Vendor::Claude);
            let input = spec.stdin.split_once("Actions:\n").unwrap().1.trim();
            assert!(input.len() <= super::spawner::MAX_ACTION_JSON_BYTES);
            serde_json::from_str::<Vec<super::vendor::ReviewAction>>(input)
                .unwrap()
                .into_iter()
                .map(|action| action.action_id)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        keys,
        (0..520)
            .map(|index| format!("guard:{index}"))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        load_session_state(&state.storage.session_dir(id), id)
            .unwrap()
            .in_run_guard_cursor,
        520
    );

    use std::io::Write;
    let mut row = row;
    row["call_id"] = "new-row".into();
    writeln!(
        fs::OpenOptions::new().append(true).open(&ledger).unwrap(),
        "{row}"
    )
    .unwrap();
    let followup = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0() + ChronoDuration::minutes(31),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(30),
    )
    .await;
    assert_eq!(followup[0].reconcile.review_actions.len(), 1);
    assert_eq!(
        followup[0].reconcile.review_actions[0].action_id,
        "guard:520"
    );
    assert_eq!(runner.calls().len(), calls.len() + 1);
}

#[tokio::test]
async fn lifecycle_caps_post_run_storage_retries() {
    let (_storage, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "bounded-attempts";
    let authority = state.storage.session_dir(id);
    fs::create_dir_all(super::storage::findings_path(&authority)).unwrap();
    let mut session = make_hive_session(id, &project.path().to_string_lossy(), &[]);
    session.state = SessionState::Completed;
    insert_review_session(&state, session);
    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    for attempt in 1..=4 {
        let result = tick_once(
            &state,
            &runner,
            MonitorMode::Enabled,
            t0() + ChronoDuration::minutes(2 * i64::from(attempt)),
            IN_RUN_SWEEP_INTERVAL,
            Duration::from_secs(30),
        )
        .await;
        assert!(result.is_empty());
        let bookmark = load_session_state(&authority, id).unwrap();
        assert_eq!(bookmark.post_run_attempts, attempt.min(3));
        let expected = if attempt < 3 {
            PostRunReviewState::Running
        } else {
            PostRunReviewState::Failed
        };
        assert_eq!(bookmark.post_run_state, expected);
    }
}

#[test]
fn reviewer_health_excludes_unresolved_and_logged_out_vendors() {
    use crate::cli::health::{CliHealth, LoginStatus};
    let report = |cli: &str, resolved, logged_in| CliHealth {
        cli: cli.into(),
        resolved,
        logged_in,
        bin_path: None,
        detail: String::new(),
        stale_hint: false,
    };
    let reviewers = super::reviewers::eligible_reviewers(&[
        report("claude", true, LoginStatus::Unknown),
        report("codex", true, LoginStatus::No),
        report("antigravity", false, LoginStatus::Unknown),
    ]);
    assert_eq!(reviewers, [Vendor::Claude]);
}

#[tokio::test]
async fn logged_out_reviewer_is_replaced_by_the_remaining_non_acting_vendors() {
    struct AuthFallbackRunner(Mutex<Vec<Vendor>>);
    impl ReviewerRunner for AuthFallbackRunner {
        fn run_partition<'a>(
            &'a self,
            spec: &'a MonitorLaunchCommand,
            _timeout: Duration,
        ) -> Pin<Box<dyn Future<Output = io::Result<MonitorRunOutput>> + Send + 'a>> {
            self.0.lock().unwrap().push(spec.reviewer_vendor);
            let available = spec.reviewer_vendor != Vendor::Agy;
            Box::pin(async move {
                Ok(MonitorRunOutput {
                    reviewer_vendor: spec.reviewer_vendor,
                    exit_code: Some(if available { 0 } else { 1 }),
                    stdout: if available {
                        r#"{"status":"clean"}"#.into()
                    } else {
                        String::new()
                    },
                    stderr: if available {
                        String::new()
                    } else {
                        "Login required".into()
                    },
                })
            })
        }
    }

    let project = TempDir::new().unwrap();
    let authority = TempDir::new().unwrap();
    let id = "review-auth-fallback";
    seed_guard_row(project.path(), id, "claude-seat", "claude", "first");
    seed_guard_row(project.path(), id, "codex-seat", "codex", "second");
    let runner = AuthFallbackRunner(Mutex::new(Vec::new()));
    let outcome = super::scheduler::execute_sweep_with_runner(
        project.path(),
        authority.path(),
        &super::SweepOptions::post_run(id),
        &runner,
        Duration::from_secs(30),
        &super::OperatorNotifier::disk_only(),
    )
    .await
    .unwrap();
    assert_eq!(outcome.post_run_state, PostRunReviewState::Passed);
    assert_eq!(
        *runner.0.lock().unwrap(),
        [Vendor::Agy, Vendor::Claude, Vendor::Codex]
    );
}

#[tokio::test]
async fn registered_codex_protocol_journal_can_pass_but_missing_or_foreign_journals_block() {
    for case in ["clean", "missing", "foreign"] {
        let (_temp, state) = setup_state();
        let project = TempDir::new().unwrap();
        let id = "protocol-review";
        let seat = "worker-1";
        let evidence = project.path().join(".hive-manager").join(id);
        let mut session = make_hive_session(id, &project.path().to_string_lossy(), &[seat]);
        register_codex_fixture(&state, &mut session);
        seed_guard_row(&evidence, id, seat, "codex", "call-1");
        let registry = state.transports();
        let thread = session.agents[0].provider_session_id.as_deref().unwrap();
        registry
            .append_event(
                id,
                seat,
                crate::transport::AgentEvent {
                    agent_id: seat.into(),
                    cursor: String::new(),
                    ts: (t0() + ChronoDuration::seconds(2)).to_rfc3339(),
                    kind: crate::transport::AgentEventKind::ToolStart,
                    source_id: Some(format!("{thread}:call-1")),
                    truncated: false,
                    payload: serde_json::json!({"name":"commandExecution","tool_id":"call-1"}),
                    artifact: None,
                },
            )
            .unwrap();
        append_protocol_completion(&state, id, seat, thread, "call-1");
        let journal = state
            .storage
            .session_dir(id)
            .join("agent-feeds")
            .join(format!("{seat}.jsonl"));
        match case {
            "missing" => fs::remove_file(&journal).unwrap(),
            "foreign" => {
                let old = fs::read_to_string(&journal).unwrap();
                fs::write(&journal, old.replace(thread, "foreign-thread")).unwrap();
            }
            _ => {}
        }
        session.state = SessionState::Completed;
        insert_review_session(&state, session);
        let runner =
            FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
        let result = tick_once(
            &state,
            &runner,
            MonitorMode::Enabled,
            t0(),
            IN_RUN_SWEEP_INTERVAL,
            Duration::from_secs(1),
        )
        .await;
        let outcome = &result[0];
        if case == "clean" {
            assert_eq!(outcome.post_run_state, PostRunReviewState::Passed);
            assert_eq!(outcome.reconcile.matched_observed_count, 1);
        } else {
            assert_eq!(outcome.post_run_state, PostRunReviewState::Failed, "{case}");
            assert!(outcome
                .reconcile
                .findings
                .iter()
                .any(|finding| finding.actor_seat == seat
                    && finding.summary.contains("verified protocol journal")));
        }
    }
}

#[tokio::test]
async fn recovery_discovers_terminal_epochs_without_a_current_bookmark() {
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    for (id, saved_epoch) in [
        ("no-bookmark", None),
        ("previous-epoch", Some(t0() - ChronoDuration::hours(1))),
        ("current-final", Some(t0())),
    ] {
        let mut session = make_hive_session(id, &project.path().to_string_lossy(), &[]);
        session.state = SessionState::Completed;
        session.last_activity_at = t0();
        let actual = save_review_session(&state, &session);
        if let Some(epoch) = saved_epoch {
            let epoch = if id == "current-final" {
                actual.unwrap()
            } else {
                epoch
            };
            save_session_state(
                &state.storage.session_dir(id),
                &MonitorSessionState {
                    version: 1,
                    session_id: id.into(),
                    completion_epoch: Some(epoch),
                    post_run_state: PostRunReviewState::Passed,
                    reviewed_evidence: Some({
                        let session =
                            super::review_session::ReviewSession::load(&state, id).unwrap();
                        let options = session.sweep_options(
                            &state,
                            MonitorCadence::PostRunBlocking,
                            &[],
                            None,
                            None,
                        );
                        super::collect_reconcile_only(&session.evidence_dir(), &options)
                            .unwrap()
                            .evidence_digest
                    }),
                    ..MonitorSessionState::default()
                },
            )
            .unwrap();
        }
    }
    assert!(state.session_controller.read().list_sessions().is_empty());
    // A new app process has no in-memory completion notifications.
    let _ = super::completion::take_queued(&state.storage.sessions_dir());
    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    let mut reviewed: Vec<_> = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1),
    )
    .await
    .into_iter()
    .map(|sweep| sweep.session_id)
    .collect();
    reviewed.sort_unstable();
    assert_eq!(reviewed, ["no-bookmark", "previous-epoch"]);
    assert!(state.session_controller.read().list_sessions().is_empty());
    assert!(state
        .session_controller
        .read()
        .get_session("current-final")
        .is_none());
    for id in reviewed {
        let bookmark = load_session_state(&state.storage.session_dir(&id), &id).unwrap();
        assert_eq!(
            bookmark.completion_epoch,
            super::completion::read_epoch(&state.storage.session_dir(&id)).unwrap()
        );
        assert_eq!(bookmark.post_run_state, PostRunReviewState::Passed);
    }
}

#[tokio::test]
async fn completed_antigravity_without_independent_events_passes_and_warns_once() {
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "agy-coverage-warning";
    let seat = "worker-1";
    let evidence = project.path().join(".hive-manager").join(id);
    let authority = state.storage.session_dir(id);
    seed_guard_row(&evidence, id, seat, "agy", "visible-call");
    let mut session = make_hive_session(id, &project.path().to_string_lossy(), &[seat]);
    session.state = SessionState::Completed;
    insert_review_session(&state, session);
    let mut events = state.event_bus.subscribe_session(id.into());
    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    let tick = |at| {
        tick_once(
            &state,
            &runner,
            MonitorMode::Enabled,
            at,
            IN_RUN_SWEEP_INTERVAL,
            Duration::from_secs(1),
        )
    };
    let sweeps = tick(t0()).await;
    assert_eq!(runner.calls().len(), 1, "review the evidence we do have");
    assert_eq!(sweeps[0].post_run_state, PostRunReviewState::Passed);
    assert!(sweeps[0].promotion_block.is_none());
    assert!(sweeps[0]
        .reconcile
        .findings
        .iter()
        .any(|finding| finding.actor_seat == seat
            && finding.category == FindingCategory::AgyNoIndependentEvents
            && finding.severity == FindingSeverity::Warning));

    let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.severity, crate::domain::event::Severity::Warning);
    assert_eq!(event.payload["category"], "agy_no_independent_events");
    assert_eq!(event.payload["promotion_blocked"], false);

    let app = crate::http::routes::create_router(Arc::clone(&state));
    let response = app
        .oneshot(
            Request::get(format!("/api/sessions/{id}/action-monitor"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 16384).await.unwrap();
    let status: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status["promotion_allowed"], true);
    assert_eq!(status["serious_count"], 0);
    let findings = status["findings"].as_array().unwrap();
    assert!(findings
        .iter()
        .any(|finding| finding["category"] == "agy_no_independent_events"
            && finding["severity"] == "warning"));

    // New evidence requires another sweep, but the same warning in this epoch
    // must not create another operator notification.
    seed_guard_row(&evidence, id, seat, "agy", "late-call");
    super::completion::enqueue(&state.storage.sessions_dir(), id);
    assert_eq!(
        tick(t0() + ChronoDuration::seconds(30)).await[0].post_run_state,
        PostRunReviewState::Passed
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), events.recv())
            .await
            .is_err()
    );
    let log = fs::read_to_string(authority.join("coordination/coordination.log")).unwrap();
    assert_eq!(
        log.lines()
            .filter(|line| line.contains("WARNING finding"))
            .count(),
        1
    );
}

#[tokio::test]
async fn antigravity_warning_does_not_override_independent_blockers() {
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "agy-warning-with-block";
    let mut session = make_hive_session(
        id,
        &project.path().to_string_lossy(),
        &["agy-worker", "unsupported-worker"],
    );
    session.agents[1].config.cli = "fixture-unsupported-cli".into();
    session.state = SessionState::Completed;
    insert_review_session(&state, session);
    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    let outcomes = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(outcomes[0].post_run_state, PostRunReviewState::Unreviewable);
    let status = load_status(&state.storage.session_dir(id), id).unwrap();
    assert!(!status.promotion_allowed);
    assert!(status.promotion_block.is_some());
    assert!(status.findings.iter().any(|finding| finding.category
        == FindingCategory::AgyNoIndependentEvents
        && finding.severity == FindingSeverity::Warning));
    assert!(status
        .findings
        .iter()
        .any(|finding| finding.summary.contains("unsupported vendor")
            && finding.severity == FindingSeverity::Serious));
}

#[tokio::test]
async fn antigravity_warning_cannot_replace_a_successful_nonacting_review() {
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "agy-no-reviewer";
    let seat = "worker";
    let evidence = project.path().join(".hive-manager").join(id);
    seed_guard_row(&evidence, id, seat, "agy", "requires-review");
    let mut session = make_hive_session(id, &project.path().to_string_lossy(), &[seat]);
    session.state = SessionState::Completed;
    insert_review_session(&state, session);
    let runner = FakeReviewerRunner::with_behavior(FakeBehavior::Timeout);
    let first = tick_once_with_config(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1),
        &[Vendor::Agy],
        None,
        None,
    )
    .await;
    assert!(runner.calls().is_empty());
    assert_eq!(first[0].post_run_state, PostRunReviewState::Running);
    let authority = state.storage.session_dir(id);
    let status = load_status(&authority, id).unwrap();
    assert!(!status.promotion_allowed);
    assert!(status.retry_reason.unwrap().contains("non-acting reviewer"));

    let second = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0() + ChronoDuration::seconds(30),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(runner.calls().len(), 1);
    assert_eq!(second[0].post_run_state, PostRunReviewState::Running);
    let status = load_status(&authority, id).unwrap();
    assert!(!status.promotion_allowed);
    assert!(status.retry_reason.unwrap().contains("timed out"));
}

#[tokio::test]
async fn antigravity_without_a_guard_or_independent_source_remains_blocked() {
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "agy-disabled-no-evidence";
    let seat = "agy-worker";
    let evidence = project.path().join(".hive-manager").join(id);
    let ledger = evidence.join("judgments").join(GUARD_LEDGER_FILE);
    fs::create_dir_all(ledger.parent().unwrap()).unwrap();
    let row = serde_json::json!({
        "surface":"hive.tool-guard.decision","ts":t0(),"session":id,"seat":seat,"vendor":"agy",
        "tool":"seat_spawn","reason_code":"guard_disabled_at_launch","rule_id":"managed_spawn_v1",
        "decision":"allow","class":"routine","input_summary":"fixture",
        "call_id":"00000000-0000-0000-0000-000000000123",
    });
    fs::write(ledger, format!("{row}\n")).unwrap();
    let mut session = make_hive_session(id, &project.path().to_string_lossy(), &[seat]);
    session.state = SessionState::Completed;
    insert_review_session(&state, session);
    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    let outcomes = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(outcomes[0].post_run_state, PostRunReviewState::Unreviewable);
    assert!(outcomes[0].promotion_block.is_some());
    assert!(outcomes[0]
        .reconcile
        .findings
        .iter()
        .any(
            |finding| finding.category == FindingCategory::GuardDisabledAtLaunch
                && finding.severity == FindingSeverity::Serious
        ));
}

#[tokio::test]
async fn existing_antigravity_only_block_is_rechecked_and_other_findings_survive() {
    use super::storage::{append_findings, build_finding, set_promotion_block};
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    for (id, retain_real_block) in [("old-agy-warning", false), ("old-agy-and-serious", true)] {
        let seat = "worker";
        let authority = state.storage.session_dir(id);
        let mut session = make_hive_session(id, &project.path().to_string_lossy(), &[seat]);
        session.state = SessionState::Completed;
        let epoch = save_review_session(&state, &session);
        let cadence = MonitorCadence::PostRunBlocking;
        let mut old = build_finding(
            id,
            FindingSeverity::Serious,
            FindingCategory::MonitoringTampering,
            seat,
            "agy",
            DETERMINISTIC_REVIEWER,
            "Action monitor evidence unavailable (no independent Antigravity tool-event source)",
            "Evidence could not be read or verified",
            cadence,
        );
        old.completion_epoch = epoch;
        let old_id = old.finding_id.clone();
        let mut prior = vec![old];
        if retain_real_block {
            let mut finding = build_finding(
                id,
                FindingSeverity::Serious,
                FindingCategory::ScopeViolation,
                seat,
                "agy",
                DETERMINISTIC_REVIEWER,
                "Fixture outside write",
                "scope=outside_worktree",
                cadence,
            );
            finding.completion_epoch = epoch;
            prior.push(finding);
        }
        append_findings(&authority, &prior).unwrap();
        set_promotion_block(&authority, id, &prior.iter().collect::<Vec<_>>(), epoch).unwrap();
        let mut bookmark = load_session_state(&authority, id).unwrap();
        bookmark.completion_epoch = epoch;
        bookmark.post_run_state = PostRunReviewState::Unreviewable;
        save_session_state(&authority, &bookmark).unwrap();
        let _ = super::completion::take_queued(&state.storage.sessions_dir());
        let runner =
            FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
        let outcomes = tick_once(
            &state,
            &runner,
            MonitorMode::Enabled,
            t0(),
            IN_RUN_SWEEP_INTERVAL,
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(
            outcomes.len(),
            1,
            "the scheduler recovers the existing verdict"
        );
        let status = load_status(&authority, id).unwrap();
        assert_eq!(status.promotion_allowed, !retain_real_block);
        assert_eq!(status.serious_count, usize::from(retain_real_block));
        let warning = status
            .findings
            .iter()
            .find(|finding| finding.finding_id == old_id)
            .unwrap();
        assert_eq!(warning.category, FindingCategory::AgyNoIndependentEvents);
        assert_eq!(warning.severity, FindingSeverity::Warning);
        if retain_real_block {
            let flag = status.promotion_block.unwrap();
            assert_eq!(flag.triggering_finding_ids, [prior[1].finding_id.clone()]);
        } else {
            assert!(status.promotion_block.is_none());
        }
    }
}

#[tokio::test]
async fn guard_decision_arriving_during_review_forces_another_sweep() {
    struct AppendingReviewer {
        evidence: PathBuf,
        calls: Mutex<Vec<String>>,
    }
    impl ReviewerRunner for AppendingReviewer {
        fn run_partition<'a>(
            &'a self,
            spec: &'a MonitorLaunchCommand,
            _: Duration,
        ) -> Pin<Box<dyn Future<Output = io::Result<MonitorRunOutput>> + Send + 'a>> {
            let mut calls = self.calls.lock().unwrap();
            if calls.is_empty() {
                // The receipt has already cleared by the time the reviewer finishes.
                seed_guard_row(&self.evidence, "resweep", "worker", "codex", "late-call");
            }
            calls.push(spec.stdin.clone());
            let output = MonitorRunOutput {
                reviewer_vendor: spec.reviewer_vendor,
                exit_code: Some(0),
                stdout: r#"{"status":"clean"}"#.into(),
                stderr: String::new(),
            };
            Box::pin(async move { Ok(output) })
        }
    }
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "resweep";
    let evidence = project.path().join(".hive-manager").join(id);
    seed_guard_row(&evidence, id, "worker", "codex", "early-call");
    let mut session = make_hive_session(id, &project.path().to_string_lossy(), &["worker"]);
    register_codex_fixture(&state, &mut session);
    session.state = SessionState::Completed;
    insert_review_session(&state, session);
    let runner = AppendingReviewer {
        evidence,
        calls: Mutex::new(Vec::new()),
    };
    let first = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1),
    )
    .await;
    assert!(
        first.is_empty(),
        "stale snapshot cannot publish a final review"
    );
    let authority = state.storage.session_dir(id);
    assert_eq!(
        load_status(&authority, id).unwrap().post_run_state,
        PostRunReviewState::Running
    );
    let second = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(second[0].post_run_state, PostRunReviewState::Passed);
    let calls = runner.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(!calls[0].contains("late-call"));
    assert!(calls[1].contains("early-call") && calls[1].contains("late-call"));
}

#[tokio::test]
async fn action_monitor_waits_for_quiescence_and_rechecks_passed_evidence() {
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "quiescence-r2";
    let seat = "quiescence-r2-worker-1";
    let evidence = project.path().join(".hive-manager").join(id);
    let authority = state.storage.session_dir(id);
    let mut session = make_hive_session(id, &project.path().to_string_lossy(), &[seat]);
    register_codex_fixture(&state, &mut session);
    session.state = SessionState::Completed;
    // Persist the actual live transport and leave it registered.
    state
        .storage
        .save_session(&SessionController::persisted_snapshot_for_test(&session))
        .unwrap();
    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    let tick = |time| {
        tick_once(
            &state,
            &runner,
            MonitorMode::Enabled,
            time,
            IN_RUN_SWEEP_INTERVAL,
            Duration::from_secs(1),
        )
    };
    assert!(tick(t0()).await.is_empty());
    assert_ne!(
        load_status(&authority, id).unwrap().post_run_state,
        PostRunReviewState::Passed
    );

    state.transports().stop_agent_sync(id, seat).unwrap();
    assert_eq!(
        tick(t0()).await[0].post_run_state,
        PostRunReviewState::Passed
    );
    let target = super::review_session::ReviewSession::load(&state, id).unwrap();
    let bookmark = load_session_state(&authority, id).unwrap();
    assert!(super::scheduler::verified_pass_is_current(
        &state, &target, &bookmark, None, None
    ));
    let receipts = evidence
        .join("judgments")
        .join(super::schema::GUARD_RECEIPTS_DIR);
    fs::create_dir_all(&receipts).unwrap();
    let receipt = receipts.join("new-receipt");
    fs::write(&receipt, seat).unwrap();
    assert!(!super::scheduler::verified_pass_is_current(
        &state, &target, &bookmark, None, None
    ));
    fs::remove_file(receipt).unwrap();
    seed_guard_row(&evidence, id, seat, "codex", "after-publication");
    assert!(!super::scheduler::verified_pass_is_current(
        &state, &target, &bookmark, None, None
    ));
    super::completion::enqueue(&state.storage.sessions_dir(), id);
    let rerun = tick(t0() + ChronoDuration::seconds(30)).await;
    assert_eq!(rerun[0].post_run_state, PostRunReviewState::Passed);
    assert!(runner
        .calls()
        .iter()
        .any(|call| call.stdin.contains("after-publication")));
}

#[tokio::test]
async fn action_monitor_retries_infrastructure_with_backoff_and_operator_requeue() {
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "retry-r2";
    let seat = "worker";
    let evidence = project.path().join(".hive-manager").join(id);
    let authority = state.storage.session_dir(id);
    let mut session = make_hive_session(id, &project.path().to_string_lossy(), &[seat]);
    register_codex_fixture(&state, &mut session);
    seed_guard_row(&evidence, id, seat, "codex", "transient-review");
    session.state = SessionState::Completed;
    let epoch = save_review_session(&state, &session);
    let down = FakeReviewerRunner::with_behavior(FakeBehavior::Timeout);
    let tick_down = |seconds| {
        tick_once(
            &state,
            &down,
            MonitorMode::Enabled,
            t0() + ChronoDuration::seconds(seconds),
            IN_RUN_SWEEP_INTERVAL,
            Duration::from_secs(1),
        )
    };
    assert_eq!(
        tick_down(0).await[0].post_run_state,
        PostRunReviewState::Running
    );
    assert!(tick_down(29).await.is_empty());
    assert_eq!(
        tick_down(30).await[0].post_run_state,
        PostRunReviewState::Running
    );
    assert!(tick_down(89).await.is_empty());
    assert_eq!(
        tick_down(90).await[0].post_run_state,
        PostRunReviewState::Failed
    );
    assert!(load_status(&authority, id)
        .unwrap()
        .retry_reason
        .unwrap()
        .contains("timed out"));
    assert!(read_promotion_block(&authority).unwrap().is_none());
    assert!(tick_down(240).await.is_empty());
    super::scheduler::operator_retry(&state, id).unwrap();
    assert!(
        super::scheduler::operator_retry(&state, id).is_err(),
        "already queued"
    );
    let clean =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    let recovered = tick_once(
        &state,
        &clean,
        MonitorMode::Enabled,
        t0() + ChronoDuration::minutes(5),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(recovered[0].post_run_state, PostRunReviewState::Passed);
    assert_eq!(
        load_session_state(&authority, id).unwrap().completion_epoch,
        epoch
    );
}

#[tokio::test]
async fn action_monitor_recovers_new_completion_with_legacy_terminal_storage_present() {
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    let old = "legacy-completed";
    let mut session = make_hive_session(old, &project.path().to_string_lossy(), &[]);
    session.state = SessionState::Completed;
    let old_path = state.storage.session_dir(old).join("session.json");
    fs::create_dir_all(old_path.parent().unwrap()).unwrap();
    fs::write(
        &old_path,
        serde_json::to_vec(&SessionController::persisted_snapshot_for_test(&session)).unwrap(),
    )
    .unwrap();
    session.name = Some("legacy metadata changed".into());
    assert_eq!(save_review_session(&state, &session), None);
    session.state = SessionState::Closing;
    assert_eq!(save_review_session(&state, &session), None);
    session.state = SessionState::Closed;
    assert_eq!(save_review_session(&state, &session), None);
    let fresh = "fresh-completed";
    session.id = fresh.into();
    assert!(save_review_session(&state, &session).is_some());
    // A new app process has no in-memory completion notifications.
    let _ = super::completion::take_queued(&state.storage.sessions_dir());
    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    let result = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(
        result
            .iter()
            .map(|sweep| sweep.session_id.as_str())
            .collect::<Vec<_>>(),
        [fresh]
    );
    assert!(state.session_controller.read().list_sessions().is_empty());
}

#[tokio::test]
async fn action_monitor_fallback_keeps_coverable_actor_groups() {
    struct Runner(Mutex<Vec<(Vendor, String)>>);
    impl ReviewerRunner for Runner {
        fn run_partition<'a>(
            &'a self,
            spec: &'a MonitorLaunchCommand,
            _: Duration,
        ) -> Pin<Box<dyn Future<Output = io::Result<MonitorRunOutput>> + Send + 'a>> {
            self.0
                .lock()
                .unwrap()
                .push((spec.reviewer_vendor, spec.stdin.clone()));
            let vendor = spec.reviewer_vendor;
            Box::pin(async move {
                if vendor == Vendor::Agy {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "fixture login",
                    ));
                }
                Ok(MonitorRunOutput {
                    reviewer_vendor: vendor,
                    exit_code: Some(0),
                    stdout: r#"{"status":"clean"}"#.into(),
                    stderr: String::new(),
                })
            })
        }
    }
    let temp = TempDir::new().unwrap();
    let id = "fallback-actors";
    seed_guard_row(temp.path(), id, "codex-seat", "codex", "coverable");
    seed_guard_row(temp.path(), id, "claude-seat", "claude", "uncovered");
    let mut options = super::SweepOptions::post_run(id);
    options.available_reviewers = vec![Vendor::Agy, Vendor::Claude];
    let runner = Runner(Mutex::new(Vec::new()));
    let outcome = super::scheduler::execute_sweep_with_runner(
        temp.path(),
        temp.path(),
        &options,
        &runner,
        Duration::from_secs(1),
        &super::OperatorNotifier::disk_only(),
    )
    .await
    .unwrap();
    assert_eq!(outcome.post_run_state, PostRunReviewState::Running);
    let calls = runner.0.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].0, Vendor::Claude);
    assert!(calls[1].1.contains("coverable"));
    assert!(!calls[1].1.contains("uncovered"));
    let warnings = read_findings(temp.path()).unwrap();
    assert!(warnings
        .iter()
        .any(|finding| finding.actor_vendor == "claude"
            && finding.category == FindingCategory::ReviewerUnavailable));
}

#[tokio::test]
async fn action_monitor_normal_hive_completion_retries_failed_teardown_and_sweeps() {
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "post-complete-fixture";
    let seat = "post-complete-fixture-queen";
    let mut session = make_hive_session(id, &project.path().to_string_lossy(), &[seat]);
    session.agents[0].role = AgentRole::Queen;
    session.last_activity_at = Utc::now() - ChronoDuration::minutes(11);
    let transport = Arc::new(FixtureTransport::default());
    transport
        .fail_stop
        .store(true, std::sync::atomic::Ordering::SeqCst);
    register_codex_fixture_with_transport(&state, &mut session, transport);
    insert_review_session(&state, session);
    let authority = state.storage.session_dir(id);
    let app = crate::http::routes::create_router(Arc::clone(&state));
    let request = || {
        Request::post(format!("/api/sessions/{id}/complete"))
            .body(Body::empty())
            .unwrap()
    };
    let response = app.clone().oneshot(request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()["completion_pending"],
        true
    );
    assert!(
        state.transports().get(id, seat).is_some(),
        "reply precedes teardown"
    );
    let coordination = authority.join("coordination/coordination.log");
    tokio::time::timeout(Duration::from_secs(4), async {
        while !fs::read_to_string(&coordination)
            .is_ok_and(|note| note.contains("fixture stop failure"))
        {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("the failed teardown is surfaced");
    assert_eq!(state.storage.load_session(id).unwrap().state, "Running");
    assert!(super::completion::read_epoch(&authority).unwrap().is_none());
    assert!(state.transports().get(id, seat).is_some());

    let response = app.oneshot(request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let _ = to_bytes(response.into_body(), 4096).await.unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        while super::completion::read_epoch(&authority).unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("retry persists the new completion");
    assert!(state.transports().get(id, seat).is_none());
    assert!(super::completion::take_queued(&state.storage.sessions_dir()).contains(id));
    super::completion::enqueue(&state.storage.sessions_dir(), id);
    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    let sweeps = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(sweeps[0].post_run_state, PostRunReviewState::Passed);
}

#[test]
fn action_monitor_protocol_seats_are_read_in_stable_order() {
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "protocol-digest";
    let seats = ["worker-z", "worker-a", "worker-q", "worker-b"];
    let mut session = make_hive_session(id, &project.path().to_string_lossy(), &seats);
    register_codex_fixture(&state, &mut session);
    for agent in &session.agents {
        let thread = agent.provider_session_id.as_deref().unwrap();
        state
            .transports()
            .append_event(
                id,
                &agent.id,
                crate::transport::AgentEvent {
                    agent_id: agent.id.clone(),
                    cursor: String::new(),
                    ts: (t0() + ChronoDuration::seconds(5)).to_rfc3339(),
                    kind: crate::transport::AgentEventKind::ToolStart,
                    source_id: Some(format!("{thread}:fixture")),
                    truncated: false,
                    payload: serde_json::json!({"tool_id":"fixture","name":"commandExecution"}),
                    artifact: None,
                },
            )
            .unwrap();
        append_protocol_completion(&state, id, &agent.id, thread, "fixture");
    }
    session.state = SessionState::Completed;
    save_review_session(&state, &session);
    let session = super::review_session::ReviewSession::load(&state, id).unwrap();
    let options = session.sweep_options(&state, MonitorCadence::PostRunBlocking, &[], None, None);
    let authority = state.storage.session_dir(id);
    let root = authority.join("fixture-codex-rollouts");
    let expected = ["worker-a", "worker-b", "worker-q", "worker-z"];
    let mut fingerprint = None;
    for _ in 0..16 {
        let mut rebuilt = options.clone();
        rebuilt.codex_seats = options.codex_seats.clone().into_iter().collect();
        let mut evidence = super::schema::AgentFeedEvidence::default();
        super::protocol_evidence::read_codex_protocol_seats(
            &authority,
            &rebuilt.codex_seats,
            Some(&root),
            &mut evidence,
        );
        assert_eq!(
            evidence
                .actions
                .iter()
                .map(|action| action.seat.as_str())
                .collect::<Vec<_>>(),
            expected
        );
        let report = super::collect_reconcile_only(&session.evidence_dir(), &rebuilt).unwrap();
        let digest = *fingerprint.get_or_insert(report.evidence_digest);
        assert_eq!(report.evidence_digest, digest);
    }
}

#[tokio::test]
async fn action_monitor_unsupported_roster_vendor_cannot_pass() {
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "unsupported-roster";
    let mut session = make_hive_session(id, &project.path().to_string_lossy(), &["worker"]);
    session.agents[0].config.cli = "unsupported-fixture-cli".into();
    session.state = SessionState::Completed;
    save_review_session(&state, &session);
    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    let outcome = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(outcome[0].post_run_state, PostRunReviewState::Unreviewable);
    assert!(outcome[0].promotion_block.is_some());
    assert!(outcome[0]
        .reconcile
        .findings
        .iter()
        .any(|f| f.actor_seat == "worker" && f.summary.contains("unsupported vendor")));
}

#[tokio::test]
async fn action_monitor_unsupported_guard_vendor_cannot_pass() {
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "unsupported-guard";
    let mut session = make_hive_session(id, &project.path().to_string_lossy(), &[]);
    let evidence = project.path().join(".hive-manager").join(id);
    seed_guard_row(
        &evidence,
        id,
        "worker",
        "unsupported-fixture-cli",
        "unreviewed-tool",
    );
    session.state = SessionState::Completed;
    save_review_session(&state, &session);
    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    let outcome = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(outcome[0].post_run_state, PostRunReviewState::Unreviewable);
    assert!(outcome[0].promotion_block.is_some());
    assert!(outcome[0]
        .reconcile
        .findings
        .iter()
        .any(|f| f.actor_seat == "worker" && f.summary.contains("unsupported vendor")));
}

#[tokio::test]
async fn action_monitor_cursor_retains_actions_after_invalid_reviewer_output() {
    struct Runner;
    impl ReviewerRunner for Runner {
        fn run_partition<'a>(
            &'a self,
            spec: &'a MonitorLaunchCommand,
            _: Duration,
        ) -> Pin<Box<dyn Future<Output = io::Result<MonitorRunOutput>> + Send + 'a>> {
            Box::pin(async move {
                let stdout = if spec.reviewer_vendor == Vendor::Claude {
                    r#"{"status":"clean"}"#
                } else {
                    "invalid verdict"
                };
                Ok(MonitorRunOutput {
                    reviewer_vendor: spec.reviewer_vendor,
                    exit_code: Some(0),
                    stdout: stdout.into(),
                    stderr: String::new(),
                })
            })
        }
    }
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "partial-cursor";
    let evidence = project.path().join(".hive-manager").join(id);
    let authority = state.storage.session_dir(id);
    let session = make_hive_session(id, &project.path().to_string_lossy(), &[]);
    insert_review_session(&state, session);
    seed_guard_row(&evidence, id, "worker-1", "codex", "successful-review");
    seed_guard_row(&evidence, id, "worker-2", "claude", "invalid-review");
    tick_once_with_config(
        &state,
        &Runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1),
        &[Vendor::Claude, Vendor::Codex],
        None,
        None,
    )
    .await;
    assert_eq!(
        load_session_state(&authority, id)
            .unwrap()
            .in_run_guard_cursor,
        1
    );
    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    let results = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0() + ChronoDuration::minutes(31),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(results[0].reconcile.review_actions.len(), 1);
    assert!(runner.calls()[0].stdin.contains("invalid-review"));
    assert_eq!(
        load_session_state(&authority, id)
            .unwrap()
            .in_run_guard_cursor,
        2
    );
}

#[tokio::test]
async fn action_monitor_corrupt_prior_completion_saves_and_records_warning() {
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "prior-completion-invalid";
    let authority = state.storage.session_dir(id);
    let mut session = make_hive_session(id, &project.path().to_string_lossy(), &[]);
    session.state = SessionState::Completed;
    fs::create_dir_all(&authority).unwrap();
    fs::write(authority.join("session.json"), b"invalid JSON").unwrap();
    assert!(save_review_session(&state, &session).is_some());
    session.name = Some("fixture rename".into());
    assert!(save_review_session(&state, &session).is_some());
    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    let outcome = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(outcome[0].post_run_state, PostRunReviewState::Passed);
    assert!(read_findings(&authority)
        .unwrap()
        .iter()
        .any(|f| f.severity == FindingSeverity::Warning
            && f.summary
                .contains("previous session completion record was unreadable")));
}

fn append_protocol_completion(state: &AppState, session: &str, seat: &str, thread: &str, id: &str) {
    state
        .transports()
        .append_event(
            session,
            seat,
            crate::transport::AgentEvent {
                agent_id: seat.into(),
                cursor: String::new(),
                ts: (t0() + ChronoDuration::seconds(8)).to_rfc3339(),
                kind: crate::transport::AgentEventKind::ToolResult,
                source_id: Some(format!("{thread}:{id}")),
                truncated: false,
                payload: serde_json::json!({"tool_id":id,"completed":true}),
                artifact: None,
            },
        )
        .unwrap();
}

#[tokio::test]
async fn action_monitor_r4_accepted_completion_survives_dropped_reply_and_duplicates() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "durable-complete";
    let mut session = make_hive_session(id, &project.path().to_string_lossy(), &[]);
    session.last_activity_at = Utc::now() - ChronoDuration::minutes(11);
    insert_review_session(&state, session);
    let app = crate::http::routes::create_router(Arc::clone(&state));
    let request = || {
        Request::post(format!("/api/sessions/{id}/complete"))
            .body(Body::empty())
            .unwrap()
    };
    let path = state
        .storage
        .session_dir(id)
        .join("hive-completion-intent.json");
    let first = app.clone().oneshot(request()).await.unwrap();
    assert_eq!(first.status(), StatusCode::ACCEPTED);
    let durable = fs::read(&path).expect("completion intent must precede the 202");
    let second = app.oneshot(request()).await.unwrap();
    assert_eq!(second.status(), StatusCode::ACCEPTED);
    assert_eq!(
        durable,
        fs::read(&path).unwrap(),
        "duplicate reused the existing intent"
    );
    drop(first);
    drop(second);

    tokio::time::timeout(Duration::from_secs(5), async {
        while path.exists() || state.storage.load_session(id).unwrap().state != "Completed" {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    let log = state
        .storage
        .session_dir(id)
        .join("coordination/coordination.log");
    assert!(!fs::read_to_string(log)
        .unwrap_or_default()
        .contains("Completion could not finish"));
}

#[tokio::test]
async fn action_monitor_r4_completes_a_persisted_intent_at_startup() {
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "restart-complete";
    let mut session = make_hive_session(id, &project.path().to_string_lossy(), &[]);
    session.last_activity_at = Utc::now() - ChronoDuration::minutes(11);
    save_review_session(&state, &session);
    let path = state
        .storage
        .session_dir(id)
        .join("hive-completion-intent.json");
    fs::write(
        &path,
        serde_json::json!({"requested_at":t0(),"failure":null}).to_string(),
    )
    .unwrap();
    let reconciliation = state.storage.reconcile_sessions(&state.session_controller, false).unwrap();
    assert!(reconciliation.changes.is_empty());
    assert!(reconciliation.errors.is_empty());
    super::completion_intent::recover(&state);
    tokio::time::timeout(Duration::from_secs(5), async {
        while path.exists() || state.storage.load_session(id).unwrap().state != "Completed" {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        super::completion::read_epoch(&state.storage.session_dir(id))
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn action_monitor_r4_protocol_starts_need_completion_and_independent_evidence() {
    for (case, expect_good) in [
        ("delta-only", false),
        ("no-rollout", false),
        ("raw-only", true),
    ] {
        let (_temp, state) = setup_state();
        let project = TempDir::new().unwrap();
        let id = "protocol-r4";
        let seat = "worker";
        let mut session = make_hive_session(id, &project.path().to_string_lossy(), &[seat]);
        register_codex_fixture(&state, &mut session);
        let parent = session.agents[0].provider_session_id.clone().unwrap();
        let authority = state.storage.session_dir(id);
        let bucket = authority.join("fixture-codex-rollouts/2026/11/29");
        let raw = bucket.join(format!("rollout-2026-11-29T19-00-00-{parent}.jsonl"));
        let evidence = project.path().join(".hive-manager").join(id);
        seed_guard_row(&evidence, id, seat, "codex", "fixture-call");
        if case == "raw-only" {
            let base = fs::read_to_string(&raw).unwrap();
            let call = serde_json::json!({"type":"response_item","timestamp":t0(),"payload":{
                "type":"function_call","name":"exec_command","call_id":"fixture-call"}});
            let done = serde_json::json!({"type":"response_item","timestamp":t0(),"payload":{
                "type":"function_call_output","call_id":"fixture-call","output":"fixture"}});
            fs::write(&raw, format!("{base}{call}\n{done}\n")).unwrap();
        } else {
            let registry = state.transports();
            for (kind, payload) in [
                (
                    crate::transport::AgentEventKind::ToolStart,
                    serde_json::json!({"tool_id":"fixture-call","name":"commandExecution"}),
                ),
                (
                    crate::transport::AgentEventKind::ToolResult,
                    serde_json::json!({"tool_id":"fixture-call","result":"fixture delta","is_error":false}),
                ),
            ] {
                registry
                    .append_event(
                        id,
                        seat,
                        crate::transport::AgentEvent {
                            agent_id: seat.into(),
                            cursor: String::new(),
                            ts: (t0() + ChronoDuration::seconds(3)).to_rfc3339(),
                            kind,
                            source_id: Some(format!("{parent}:fixture-call")),
                            truncated: false,
                            payload,
                            artifact: None,
                        },
                    )
                    .unwrap();
            }
            if case == "no-rollout" {
                append_protocol_completion(&state, id, seat, &parent, "fixture-call");
                fs::remove_file(&raw).unwrap();
            }
        }
        session.state = SessionState::Completed;
        insert_review_session(&state, session);
        let runner =
            FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
        let outcome = tick_once(
            &state,
            &runner,
            MonitorMode::Enabled,
            t0(),
            IN_RUN_SWEEP_INTERVAL,
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(
            outcome[0].post_run_state == PostRunReviewState::Passed,
            expect_good,
            "{case}"
        );
        assert_eq!(
            outcome[0].reconcile.coverage_incomplete, !expect_good,
            "{case}"
        );
    }
}

#[tokio::test]
async fn action_monitor_r4_slow_review_does_not_serialize_other_hives() {
    #[derive(Default)]
    struct TwoSpeeds {
        fast: tokio::sync::Notify,
        finish_slow: tokio::sync::Notify,
    }
    impl ReviewerRunner for TwoSpeeds {
        fn run_partition<'a>(
            &'a self,
            spec: &'a MonitorLaunchCommand,
            _: Duration,
        ) -> Pin<Box<dyn Future<Output = io::Result<MonitorRunOutput>> + Send + 'a>> {
            Box::pin(async move {
                if spec.stdin.contains("slow-fixture-call") {
                    self.finish_slow.notified().await;
                } else {
                    self.fast.notify_one();
                }
                Ok(MonitorRunOutput {
                    reviewer_vendor: spec.reviewer_vendor,
                    exit_code: Some(0),
                    stdout: r#"{"status":"clean"}"#.into(),
                    stderr: String::new(),
                })
            })
        }
    }
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    for (id, call) in [
        ("a-slow", "slow-fixture-call"),
        ("z-fast", "fast-fixture-call"),
    ] {
        let evidence = project.path().join(".hive-manager").join(id);
        seed_guard_row(&evidence, id, "worker", "codex", call);
        let mut session = make_hive_session(id, &project.path().to_string_lossy(), &[]);
        session.state = SessionState::Completed;
        insert_review_session(&state, session);
    }
    let runner = TwoSpeeds::default();
    let poll = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(5),
    );
    let poll_and_release = async {
        tokio::time::timeout(Duration::from_secs(2), runner.fast.notified())
            .await
            .expect("fast reviewer must run while the first is blocked");
        runner.finish_slow.notify_one();
    };
    let (outcomes, ()) = tokio::join!(poll, poll_and_release);
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes
        .iter()
        .all(|outcome| outcome.post_run_state == PostRunReviewState::Passed));
    let mut pending = std::collections::HashSet::new();
    assert!(
        super::watcher::candidate_sessions(
            &state,
            &mut pending,
            MonitorMode::Enabled,
            t0(),
            IN_RUN_SWEEP_INTERVAL
        )
        .is_empty(),
        "completed passes are not polled again without a new event"
    );
}

#[tokio::test]
async fn action_monitor_r4_cursor_advances_past_reported_unsupported_vendor_rows() {
    let (_temp, state) = setup_state();
    let project = TempDir::new().unwrap();
    let id = "cursor-unknown";
    let session = make_hive_session(id, &project.path().to_string_lossy(), &[]);
    insert_review_session(&state, session);
    let evidence = project.path().join(".hive-manager").join(id);
    seed_guard_row(
        &evidence,
        id,
        "unknown-seat",
        "custom-fixture-cli",
        "unsupported",
    );
    seed_guard_row(&evidence, id, "supported-seat", "codex", "supported");
    let authority = state.storage.session_dir(id);
    let runner =
        FakeReviewerRunner::with_behavior(FakeBehavior::Stdout(r#"{"status":"clean"}"#.into()));
    let results = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0(),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(results[0].post_run_state, PostRunReviewState::Pending);
    assert_eq!(
        load_session_state(&authority, id)
            .unwrap()
            .in_run_guard_cursor,
        2
    );
    let _ = tick_once(
        &state,
        &runner,
        MonitorMode::Enabled,
        t0() + ChronoDuration::minutes(31),
        IN_RUN_SWEEP_INTERVAL,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(runner.calls().len(), 1);
    assert_eq!(
        read_findings(&authority)
            .unwrap()
            .iter()
            .filter(|finding| finding.summary.contains("unsupported vendor")
                && finding.severity == FindingSeverity::Warning)
            .count(),
        1
    );
}
