//! Production lifecycle scheduler for the vendor-diverse offline action monitor.
//!
//! Spawned from `lib.rs` alongside `session::tripwire::watch(Arc<AppState>)`:
//! - Every 30 minutes (`IN_RUN_SWEEP_INTERVAL`), runs an `InRunReportOnly` sweep
//!   for each `Running` hive session (persists findings, notifies on `serious`,
//!   never sets the promotion-block flag).
//! - When a hive session reaches `Completed` or `Closed`, runs exactly ONE
//!   `PostRunBlocking` sweep (idempotent via atomic `<state-dir>/action-monitor-state.json`;
//!   a crash mid-sweep leaves `PostRunReviewState::Running` so restarts recover
//!   safely, while `Passed | Failed | Unreviewable` prevents duplicate re-runs).
//! - Resolves canonical app-data feeds (`<storage>/sessions/<id>/agent-feeds/`),
//!   bound Codex rollouts (`*.binding`), and raw Claude transcripts (E-2).
//! - Honors `HIVE_ACTION_MONITOR=off` latched once at app launch (ledgered),
//!   marking unfinished post-run reviews `Skipped` until the monitor is enabled.

use super::reviewers::{eligible_reviewers, review_partitions};
use super::schema::{claude_transcript_path, CodexSeatIdentity};
use super::spawner::{
    run_monitor_command, MonitorLaunchCommand, MonitorRunOutput, DEFAULT_MONITOR_TIMEOUT,
};
use super::storage::{
    build_finding, persist_and_notify, FindingCategory, FindingSeverity, MonitorCadence,
    OperatorNotifier, PostRunReviewState, PromotionBlockFlag, UNASSIGNED_REVIEWER,
};
use super::vendor::{MonitorPartition, Vendor};
use super::{
    assign_partitions_or_record_unavailable, classify_post_run_state, collect_reconcile_only,
    is_in_run_sweep_due, launch_mode, wait_for_pending_receipts_async, MonitorMode,
    ReconcileReport, SweepOptions, IN_RUN_SWEEP_INTERVAL, MONITOR_MODE_ENV,
};
use crate::cli::health::CliHealthRegistry;
use crate::domain::WorkspaceStrategy;
use crate::http::state::AppState;
use crate::pty::AgentRole;
use crate::session::{AgentInfo, Session, SessionState, SessionType};
use crate::storage::PersistedSession;
use crate::transport::feed::safe_component;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tempfile::NamedTempFile;

pub const STATE_FILE: &str = "action-monitor-state.json";
const MAX_POST_RUN_ATTEMPTS: u8 = 3;
const WATCH_POLL_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
#[error("Action monitor sources changed while the post-run review was in progress")]
struct EvidenceChanged;

/// Durable per-session scheduler bookmark for restart-safe cadence and idempotence.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct MonitorSessionState {
    pub version: u8,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_in_run_sweep_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_run_sweep_id: Option<String>,
    #[serde(default)]
    pub post_run_state: PostRunReviewState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_epoch: Option<DateTime<Utc>>,
    #[serde(default)]
    pub post_run_attempts: u8,
    #[serde(default)]
    pub in_run_guard_cursor: usize,
    #[serde(default)]
    pub reviewed_disabled_actions: std::collections::HashSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_run_completed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub disabled_ledgered: bool,
}

/// Injectable runner for invoking a vendor-assigned read-only monitor command.
pub trait ReviewerRunner: Send + Sync {
    fn run_partition<'a>(
        &'a self,
        spec: &'a MonitorLaunchCommand,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = io::Result<MonitorRunOutput>> + Send + 'a>>;
}

/// Production runner executing windowless read-only CLI processes via `spawner::run_monitor_command`.
pub struct ProcessReviewerRunner;

impl ReviewerRunner for ProcessReviewerRunner {
    fn run_partition<'a>(
        &'a self,
        spec: &'a MonitorLaunchCommand,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = io::Result<MonitorRunOutput>> + Send + 'a>> {
        Box::pin(async move { run_monitor_command(spec, timeout).await })
    }
}

/// Result of one executed scheduler sweep for a single session.
#[derive(Clone, Debug)]
pub struct ExecutedSweep {
    pub session_id: String,
    pub cadence: MonitorCadence,
    pub post_run_state: PostRunReviewState,
    pub partitions: Vec<MonitorPartition>,
    pub reconcile: ReconcileReport,
    pub reviewer_findings_count: usize,
    pub promotion_block: Option<PromotionBlockFlag>,
}

/// Long-running background task spawned from `lib.rs` next to `session::tripwire::watch`.
pub(crate) async fn watch(state: Arc<AppState>) {
    let runner = ProcessReviewerRunner;
    let mut interval = tokio::time::interval(WATCH_POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut reviewer_pool = Vec::new();
    let mut last_health_check: Option<tokio::time::Instant> = None;
    loop {
        interval.tick().await;
        if launch_mode() == MonitorMode::Enabled
            && last_health_check.is_none_or(|last| last.elapsed() >= Duration::from_secs(5 * 60))
        {
            let api_port = state.config.read().await.api.port;
            let health = CliHealthRegistry::check_all(api_port).await;
            reviewer_pool = eligible_reviewers(&health.clis);
            last_health_check = Some(tokio::time::Instant::now());
        }
        let _ = tick_once_with_config(
            &state,
            &runner,
            launch_mode(),
            Utc::now(),
            IN_RUN_SWEEP_INTERVAL,
            DEFAULT_MONITOR_TIMEOUT,
            &reviewer_pool,
            default_transcript_root(".claude/projects").as_deref(),
            default_transcript_root(".codex/sessions").as_deref(),
        )
        .await;
    }
}

/// Single deterministic scheduler tick. Production `watch()` calls this on its
/// timer; tests drive this same lifecycle entry point with a fake `ReviewerRunner`.
#[cfg(test)]
pub async fn tick_once(
    state: &AppState,
    runner: &dyn ReviewerRunner,
    mode: MonitorMode,
    now: DateTime<Utc>,
    in_run_interval: Duration,
    reviewer_timeout: Duration,
) -> Vec<ExecutedSweep> {
    tick_once_with_config(
        state,
        runner,
        mode,
        now,
        in_run_interval,
        reviewer_timeout,
        &Vendor::ALL,
        default_transcript_root(".claude/projects").as_deref(),
        default_transcript_root(".codex/sessions").as_deref(),
    )
    .await
}

/// Extended deterministic tick allowing tests to supply isolated reviewer pools
/// and fixture `claude_projects_root` paths without touching user home directories (H2).
pub async fn tick_once_with_config(
    state: &AppState,
    runner: &dyn ReviewerRunner,
    mode: MonitorMode,
    now: DateTime<Utc>,
    in_run_interval: Duration,
    reviewer_timeout: Duration,
    available_reviewers: &[Vendor],
    claude_projects_root: Option<&Path>,
    codex_rollout_root: Option<&Path>,
) -> Vec<ExecutedSweep> {
    // Persisted completion is the durable queue. Scan it on every tick so
    // even a hive completed while unloaded is eligible without a bookmark.
    recover_incomplete_sessions(state, mode);
    let sessions = state.session_controller.read().list_sessions();
    let mut executed = Vec::new();
    for listed in sessions {
        let Some(session) = state.session_controller.read().get_session(&listed.id) else {
            continue;
        };
        if !matches!(session.session_type, SessionType::Hive { .. })
            || safe_component(&session.id).is_err()
        {
            continue;
        }
        let state_dir = session.project_path.join(".hive-manager").join(&session.id);
        if mode == MonitorMode::Disabled {
            record_disabled_once(&state.storage.session_dir(&session.id), &session);
            continue;
        }
        if let Some(result) = process_session(
            state,
            &session,
            &state_dir,
            runner,
            now,
            in_run_interval,
            reviewer_timeout,
            available_reviewers,
            claude_projects_root,
            codex_rollout_root,
        )
        .await
        {
            executed.push(result);
        }
    }
    executed
}

/// Restore completed hives whose current epoch still needs a review.
pub(super) fn recover_incomplete_sessions(state: &AppState, mode: MonitorMode) {
    let Ok(stored_sessions) = state.storage.list_sessions() else {
        return;
    };
    for summary in stored_sessions {
        if !matches!(summary.state.as_str(), "Completed" | "Closed")
            || !summary.session_type.starts_with("Hive (")
            || safe_component(&summary.id).is_err()
        {
            continue;
        }
        let controller = state.session_controller.read();
        if controller.get_session(&summary.id).is_some() {
            continue;
        }
        let authority = state.storage.session_dir(&summary.id);
        let Ok(bookmark) = load_session_state(&authority, &summary.id) else {
            continue;
        };
        let epoch = Some(summary.last_activity_at);
        let already_handled = bookmark.completion_epoch == epoch
            && (bookmark.post_run_state.is_final()
                || (mode == MonitorMode::Disabled
                    && bookmark.post_run_state == PostRunReviewState::Skipped));
        if !already_handled {
            let _ = controller.reload_session_from_storage(&summary.id);
        }
    }
}

async fn process_session(
    state: &AppState,
    session: &Session,
    state_dir: &Path,
    runner: &dyn ReviewerRunner,
    now: DateTime<Utc>,
    in_run_interval: Duration,
    reviewer_timeout: Duration,
    available_reviewers: &[Vendor],
    claude_projects_root: Option<&Path>,
    codex_rollout_root: Option<&Path>,
) -> Option<ExecutedSweep> {
    let authority = state.storage.session_dir(&session.id);
    let mut bookmark = load_session_state(&authority, &session.id).ok()?;
    let epoch = completion_epoch(session);
    if reset_outdated_review(&mut bookmark, epoch) {
        save_session_state(&authority, &bookmark).ok()?;
    }
    let cadence = select_due_cadence(&session.state, &bookmark, now, in_run_interval)?;

    if cadence == MonitorCadence::PostRunBlocking
        && !begin_post_run_attempt(&authority, &mut bookmark, epoch).ok()?
    {
        return None;
    }

    let mut options = build_session_sweep_options(
        state,
        session,
        cadence,
        available_reviewers,
        claude_projects_root,
        codex_rollout_root,
    );
    options.completion_epoch = epoch;
    options.in_run_guard_cursor = bookmark.in_run_guard_cursor;
    options.reviewed_disabled_actions = bookmark.reviewed_disabled_actions.clone();
    let notifier = OperatorNotifier {
        coordination_log: options.storage_coordination_log.as_deref(),
        event_bus: Some(Arc::clone(&state.event_bus)),
        app_handle: state.app_handle.as_ref(),
    };
    let outcome = execute_sweep_with_runner(
        state_dir,
        &authority,
        &options,
        runner,
        reviewer_timeout,
        &notifier,
    )
    .await;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error)
            if error
                .get_ref()
                .is_some_and(|cause| cause.is::<EvidenceChanged>()) =>
        {
            tracing::debug!(session_id = %session.id, %error, "Action monitor will resweep");
            bookmark.post_run_attempts = bookmark.post_run_attempts.saturating_sub(1);
            let _ = save_session_state(&authority, &bookmark);
            return None;
        }
        Err(error) => {
            tracing::warn!(session_id = %session.id, %error, "Action monitor sweep failed");
            if bookmark.post_run_attempts >= MAX_POST_RUN_ATTEMPTS {
                bookmark.post_run_state = PostRunReviewState::Failed;
                let _ = save_session_state(&authority, &bookmark);
            }
            return None;
        }
    };

    match cadence {
        MonitorCadence::InRunReportOnly => {
            bookmark.last_in_run_sweep_at = Some(now);
            bookmark.in_run_guard_cursor = outcome.reconcile.guard_rows_read;
            bookmark.reviewed_disabled_actions.extend(
                outcome
                    .reconcile
                    .review_actions
                    .iter()
                    .map(|a| &a.action_id)
                    .filter(|id| id.starts_with("disabled:"))
                    .cloned(),
            );
        }
        MonitorCadence::PostRunBlocking => {
            let current_session = state.session_controller.read().get_session(&session.id)?;
            if completion_epoch(&current_session) != epoch {
                return None;
            }
            bookmark.post_run_state = outcome.post_run_state;
            bookmark.post_run_completed_at = Some(now);
        }
    }
    let _ = save_session_state(&authority, &bookmark);
    Some(outcome)
}

fn begin_post_run_attempt(
    authority: &Path,
    bookmark: &mut MonitorSessionState,
    epoch: Option<DateTime<Utc>>,
) -> io::Result<bool> {
    if bookmark.post_run_state == PostRunReviewState::Skipped {
        bookmark.post_run_attempts = 0;
    }
    if bookmark.post_run_attempts >= MAX_POST_RUN_ATTEMPTS {
        bookmark.post_run_state = PostRunReviewState::Failed;
        save_session_state(authority, bookmark)?;
        return Ok(false);
    }
    bookmark.completion_epoch = epoch;
    bookmark.post_run_state = PostRunReviewState::Running;
    bookmark.post_run_attempts += 1;
    if bookmark.post_run_sweep_id.is_none() {
        bookmark.post_run_sweep_id = Some(uuid::Uuid::new_v4().to_string());
    }
    save_session_state(authority, bookmark)?;
    Ok(true)
}

pub(crate) fn completion_epoch(session: &Session) -> Option<DateTime<Utc>> {
    matches!(
        session.state,
        SessionState::Completed | SessionState::Closed
    )
    .then_some(session.last_activity_at)
}

pub(crate) fn persisted_completion_epoch(session: &PersistedSession) -> Option<DateTime<Utc>> {
    matches!(session.state.as_str(), "Completed" | "Closed")
        .then_some(session.last_activity_at.unwrap_or(session.created_at))
}

fn reset_outdated_review(bookmark: &mut MonitorSessionState, epoch: Option<DateTime<Utc>>) -> bool {
    if bookmark.completion_epoch == epoch
        && (epoch.is_some() || bookmark.post_run_state == PostRunReviewState::Pending)
    {
        return false;
    }
    if bookmark.completion_epoch.is_none() && bookmark.post_run_state == PostRunReviewState::Pending
    {
        return false;
    }
    if bookmark.completion_epoch.is_none()
        && bookmark.post_run_state == PostRunReviewState::Running
        && epoch.is_some()
    {
        // An interrupted pre-epoch bookmark still has its durable run identity.
        return false;
    }
    bookmark.completion_epoch = None;
    bookmark.post_run_state = PostRunReviewState::Pending;
    bookmark.post_run_attempts = 0;
    bookmark.post_run_sweep_id = None;
    bookmark.post_run_completed_at = None;
    true
}

fn build_session_sweep_options(
    state: &AppState,
    session: &Session,
    cadence: MonitorCadence,
    available_reviewers: &[Vendor],
    claude_projects_root: Option<&Path>,
    codex_rollout_root: Option<&Path>,
) -> SweepOptions {
    let mut options = match cadence {
        MonitorCadence::InRunReportOnly => SweepOptions::in_run_report_only(&session.id),
        MonitorCadence::PostRunBlocking => SweepOptions::post_run(&session.id),
    };
    options.available_reviewers = available_reviewers.to_vec();
    let app_session_dir = state.storage.session_dir(&session.id);
    options.app_data_session_dir = Some(app_session_dir.clone());
    options.storage_coordination_log = Some(
        app_session_dir
            .join("coordination")
            .join("coordination.log"),
    );
    options.known_seat_vendors = session_seat_vendors(session);
    options.codex_rollout_root = codex_rollout_root.map(Path::to_path_buf);
    let persisted = state.storage.load_session(&session.id).ok();
    for agent in &session.agents {
        let cwd = transcript_cwd(state, session, agent, persisted.as_ref());
        let transcript_id = agent.transcript_session_id.as_deref();
        match Vendor::parse(&agent.config.cli) {
            Some(Vendor::Claude) => {
                if let Some((root, id)) = claude_projects_root
                    .zip(transcript_id)
                    .filter(|(_, id)| safe_component(id).is_ok())
                {
                    options
                        .raw_claude_transcripts
                        .push((agent.id.clone(), claude_transcript_path(root, &cwd, id)));
                } else {
                    options.invalid_transcript_seats.push(agent.id.clone());
                }
            }
            Some(Vendor::Codex) => {
                if let Some((key, spawned_at)) = transcript_id.zip(agent.transcript_spawned_at) {
                    let (protocol_thread, registered_protocol) =
                        codex_protocol_identity(state, session, agent, persisted.as_ref());
                    options.codex_seats.insert(
                        agent.id.clone(),
                        CodexSeatIdentity {
                            cwd,
                            key: key.to_owned(),
                            spawned_at,
                            protocol_thread,
                            registered_protocol,
                        },
                    );
                }
            }
            _ => {}
        }
    }
    options
}

fn codex_protocol_identity(
    state: &AppState,
    session: &Session,
    agent: &AgentInfo,
    persisted: Option<&PersistedSession>,
) -> (Option<String>, bool) {
    use crate::transport::EventSource;
    let transport = state
        .transports()
        .get(&session.id, &agent.id)
        .filter(|transport| {
            transport.transport.capabilities().event_source == EventSource::Protocol
        });
    let is_uuid = |thread: &String| uuid::Uuid::parse_str(thread).is_ok();
    if let Some(transport) = transport {
        return (transport.thread_id.filter(is_uuid), true);
    }
    let thread = persisted
        .and_then(|saved| {
            saved.agents.iter().find(|saved| {
                saved.id == agent.id
                    && saved.transcript_session_id == agent.transcript_session_id
                    && saved.transcript_spawned_at == agent.transcript_spawned_at
            })
        })
        .and_then(|saved| saved.provider_session_id.clone())
        .filter(is_uuid);
    (thread, false)
}

fn transcript_cwd(
    state: &AppState,
    session: &Session,
    agent: &AgentInfo,
    persisted: Option<&PersistedSession>,
) -> PathBuf {
    if let Some(cwd) = state.pty_manager.read().spawn_cwd(&agent.id) {
        return PathBuf::from(cwd);
    }
    let saved_cwd = persisted
        .and_then(|session| session.agents.iter().find(|saved| saved.id == agent.id))
        .filter(|saved| {
            saved.transcript_session_id == agent.transcript_session_id
                && saved.transcript_spawned_at == agent.transcript_spawned_at
        })
        .and_then(|saved| saved.transcript_cwd.as_deref());
    if let Some(cwd) = saved_cwd {
        return PathBuf::from(cwd);
    }
    // Same legacy fallback used by the agent event transport.
    if matches!(agent.role, AgentRole::Evaluator | AgentRole::Prince)
        || session.no_git
        || session.worktree_path.is_none()
    {
        return session.project_path.clone();
    }
    let shared = session.execution_policy.workspace_strategy == WorkspaceStrategy::SharedCell;
    let worktree = match agent.role {
        AgentRole::Queen if !shared => Some("queen".into()),
        AgentRole::Worker { index, .. } if !shared => Some(format!("worker-{index}")),
        _ => None,
    };
    if let Some(seat) = worktree {
        return session
            .project_path
            .join(".hive-manager/worktrees")
            .join(&session.id)
            .join(seat);
    }
    session
        .worktree_path
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| session.project_path.clone())
}

fn session_seat_vendors(session: &Session) -> HashMap<String, Vendor> {
    let mut map = HashMap::new();
    for agent in &session.agents {
        if let Some(vendor) = Vendor::parse(&agent.config.cli) {
            map.insert(agent.id.clone(), vendor);
        }
    }
    map
}

/// Decide which sweep cadence (if any) is due for a session right now.
///
/// R5 invariant: ONLY `Completed`/`Closed` sessions run `PostRunBlocking`, and
/// only when `post_run_state` is `Pending` or `Running` (mid-sweep recovery).
/// `Running` sessions ONLY run `InRunReportOnly` on the 30-minute cadence.
pub fn select_due_cadence(
    session_state: &SessionState,
    bookmark: &MonitorSessionState,
    now: DateTime<Utc>,
    in_run_interval: Duration,
) -> Option<MonitorCadence> {
    match session_state {
        SessionState::Running => {
            if is_in_run_sweep_due(bookmark.last_in_run_sweep_at, now, in_run_interval) {
                Some(MonitorCadence::InRunReportOnly)
            } else {
                None
            }
        }
        SessionState::Completed | SessionState::Closed => match bookmark.post_run_state {
            PostRunReviewState::Pending
            | PostRunReviewState::Running
            | PostRunReviewState::Skipped => Some(MonitorCadence::PostRunBlocking),
            PostRunReviewState::Passed
            | PostRunReviewState::Failed
            | PostRunReviewState::Unreviewable => None,
        },
        _ => None,
    }
}

/// Run reconciliation, vendor-diverse partitioning, read-only reviewer invocations
/// with fail-closed validation, findings persistence, and operator alerting.
///
/// E-6 invariant: deterministic findings are ALWAYS persisted even if vendor
/// assignment fails (`NoNonActingVendor`), and unreviewable post-run coverage
/// sets `action-monitor-blocked.json` + `PostRunReviewState::Unreviewable`.
pub async fn execute_sweep_with_runner(
    state_dir: &Path,
    authority: &Path,
    options: &SweepOptions,
    runner: &dyn ReviewerRunner,
    reviewer_timeout: Duration,
    notifier: &OperatorNotifier<'_>,
) -> io::Result<ExecutedSweep> {
    if options.cadence == MonitorCadence::PostRunBlocking {
        wait_for_pending_receipts_async(state_dir, options.receipt_deadline).await;
    }
    let reconcile = collect_reconcile_only(state_dir, options).map_err(io::Error::other)?;
    let mut all_findings = reconcile.findings.clone();
    let (partitions, unreviewable) = assign_partitions_or_record_unavailable(
        options,
        &reconcile.review_actions,
        &mut all_findings,
    );
    let reviewer_outcome =
        review_partitions(authority, options, runner, reviewer_timeout, &partitions).await;
    let reviewer_findings_count = reviewer_outcome.findings.len();
    let unreviewable =
        unreviewable || reviewer_outcome.unreviewable || reconcile.coverage_incomplete;
    all_findings.extend(reviewer_outcome.findings);
    verify_post_run_evidence(state_dir, options, &reconcile)?;

    let promotion_block = super::storage::persist_for_epoch(
        authority,
        &options.session_id,
        &all_findings,
        options.cadence,
        options.completion_epoch,
        notifier,
    )?;

    let post_run_state = classify_post_run_state(
        state_dir,
        options.cadence,
        unreviewable,
        promotion_block.is_some(),
        &all_findings,
    );

    if post_run_state == PostRunReviewState::Passed {
        // Recheck after persistence, immediately before the caller publishes.
        verify_post_run_evidence(state_dir, options, &reconcile)?;
    }

    Ok(ExecutedSweep {
        session_id: options.session_id.clone(),
        cadence: options.cadence,
        post_run_state,
        partitions,
        reconcile,
        reviewer_findings_count,
        promotion_block,
    })
}

fn verify_post_run_evidence(
    state_dir: &Path,
    options: &SweepOptions,
    reviewed: &ReconcileReport,
) -> io::Result<()> {
    if options.cadence == MonitorCadence::PostRunBlocking {
        let latest = collect_reconcile_only(state_dir, options).map_err(io::Error::other)?;
        if latest.evidence_digest != reviewed.evidence_digest {
            return Err(io::Error::other(EvidenceChanged));
        }
    }
    Ok(())
}

pub fn load_session_state(state_dir: &Path, session_id: &str) -> io::Result<MonitorSessionState> {
    safe_component(session_id)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let path = state_dir.join(STATE_FILE);
    match fs::read(&path) {
        Ok(bytes) => {
            let mut bookmark: MonitorSessionState = serde_json::from_slice(&bytes)?;
            if bookmark.version != 1 || bookmark.session_id != session_id {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid action monitor bookmark identity",
                ));
            }
            if bookmark.disabled_ledgered
                && bookmark.post_run_state == PostRunReviewState::Unreviewable
                && bookmark.post_run_completed_at.is_none()
            {
                // Older disabled launches manufactured Unreviewable without
                // finishing a sweep. Recover them through the skipped path.
                bookmark.post_run_state = PostRunReviewState::Skipped;
            }
            Ok(bookmark)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(MonitorSessionState {
            version: 1,
            session_id: session_id.to_string(),
            ..MonitorSessionState::default()
        }),
        Err(err) => Err(err),
    }
}

pub fn save_session_state(state_dir: &Path, state: &MonitorSessionState) -> io::Result<()> {
    fs::create_dir_all(state_dir)?;
    let mut temp = NamedTempFile::new_in(state_dir)?;
    let bytes = serde_json::to_vec_pretty(state)?;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(state_dir.join(STATE_FILE))
        .map_err(|err| err.error)?;
    Ok(())
}

fn record_disabled_once(state_dir: &Path, session: &Session) {
    let Ok(mut bookmark) = load_session_state(state_dir, &session.id) else {
        return;
    };
    let mut dirty = false;

    if !bookmark.disabled_ledgered {
        let finding = build_finding(
            &session.id,
            FindingSeverity::Info,
            FindingCategory::ReviewerUnavailable,
            "action-monitor",
            "system",
            UNASSIGNED_REVIEWER,
            format!("Action monitor disabled at app launch ({MONITOR_MODE_ENV}=off)"),
            format!("{MONITOR_MODE_ENV}=off"),
            MonitorCadence::InRunReportOnly,
        );
        if persist_and_notify(
            state_dir,
            &session.id,
            &[finding],
            MonitorCadence::InRunReportOnly,
            &OperatorNotifier::disk_only(),
        )
        .is_ok()
        {
            bookmark.disabled_ledgered = true;
            dirty = true;
        }
    }

    let epoch = completion_epoch(session);
    if epoch.is_some() {
        dirty |= reset_outdated_review(&mut bookmark, epoch);
        if !bookmark.post_run_state.is_final()
            && bookmark.post_run_state != PostRunReviewState::Skipped
        {
            bookmark.completion_epoch = epoch;
            bookmark.post_run_state = PostRunReviewState::Skipped;
            bookmark.post_run_attempts = 0;
            dirty = true;
        }
    }

    if dirty {
        let _ = save_session_state(state_dir, &bookmark);
    }
}

fn default_transcript_root(_relative: &str) -> Option<PathBuf> {
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(|home| PathBuf::from(home).join(_relative))
    }
}
