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
use super::spawner::{
    run_monitor_command, MonitorLaunchCommand, MonitorRunOutput, DEFAULT_MONITOR_TIMEOUT,
};
use super::storage::{
    build_finding, persist_and_notify, FindingCategory, FindingSeverity, MonitorCadence,
    OperatorNotifier, PostRunReviewState, PromotionBlockFlag, UNASSIGNED_REVIEWER,
};
use super::vendor::{assign_available_partitions, MonitorPartition, Vendor};
use super::{
    classify_post_run_state, collect_reconcile_only, is_in_run_sweep_due, launch_mode,
    wait_for_pending_receipts_async, MonitorMode, ReconcileReport, SweepOptions,
    IN_RUN_SWEEP_INTERVAL, MONITOR_MODE_ENV,
};
use super::{completion, review_session::ReviewSession};
use crate::cli::health::CliHealthRegistry;
use crate::http::state::AppState;
use crate::session::SessionType;
use crate::transport::feed::safe_component;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_evidence: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_reason: Option<String>,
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
    pub(super) reviewed_actions: HashSet<String>,
    pub promotion_block: Option<PromotionBlockFlag>,
    retry_reason: Option<String>,
}

/// Long-running background task spawned from `lib.rs` next to `session::tripwire::watch`.
pub(crate) async fn watch(state: Arc<AppState>) {
    let runner = ProcessReviewerRunner;
    let mut interval = tokio::time::interval(WATCH_POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut reviewer_pool = Vec::new();
    let mut pending = recover_incomplete_sessions(&state);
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
        let _ = tick_sessions(
            &state,
            &runner,
            &mut pending,
            &TickConfig {
                mode: launch_mode(),
                now: Utc::now(),
                in_run_interval: IN_RUN_SWEEP_INTERVAL,
                reviewer_timeout: DEFAULT_MONITOR_TIMEOUT,
                reviewers: &reviewer_pool,
                claude_root: default_transcript_root(".claude/projects").as_deref(),
                codex_root: default_transcript_root(".codex/sessions").as_deref(),
            },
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
    let mut pending = recover_incomplete_sessions(state);
    tick_sessions(
        state,
        runner,
        &mut pending,
        &TickConfig {
            mode,
            now,
            in_run_interval,
            reviewer_timeout,
            reviewers: available_reviewers,
            claude_root: claude_projects_root,
            codex_root: codex_rollout_root,
        },
    )
    .await
}

struct TickConfig<'a> {
    mode: MonitorMode,
    now: DateTime<Utc>,
    in_run_interval: Duration,
    reviewer_timeout: Duration,
    reviewers: &'a [Vendor],
    claude_root: Option<&'a Path>,
    codex_root: Option<&'a Path>,
}

async fn tick_sessions(
    state: &AppState,
    runner: &dyn ReviewerRunner,
    pending: &mut HashSet<String>,
    config: &TickConfig<'_>,
) -> Vec<ExecutedSweep> {
    pending.extend(completion::take_queued(&state.storage.sessions_dir()));
    let live: HashSet<_> = state
        .session_controller
        .read()
        .list_sessions()
        .into_iter()
        .filter(|session| matches!(session.session_type, SessionType::Hive { .. }))
        .map(|session| session.id)
        .collect();
    let candidates: Vec<_> = live.union(pending).cloned().collect();
    let mut executed = Vec::new();
    for id in candidates {
        let authority = state.storage.session_dir(&id);
        if super::alerts::has_pending(&authority) {
            super::alerts::retry_operator_alerts(state, &authority, &id).await;
        }
        let session = match ReviewSession::load(state, &id) {
            Ok(session) => session,
            Err(crate::storage::StorageError::SessionNotFound(_)) => {
                if !super::alerts::has_pending(&authority) {
                    pending.remove(&id);
                }
                continue;
            }
            Err(_) => continue,
        };
        if !session.is_hive() || (session.epoch.is_none() && !live.contains(&id)) {
            if !super::alerts::has_pending(&authority) {
                pending.remove(&id);
            }
            continue;
        }
        if config.mode == MonitorMode::Disabled {
            record_disabled_once(&authority, &id, session.epoch);
        } else if let Some(sweep) = process_session(state, &session, runner, config).await {
            executed.push(sweep);
        }
        if session.epoch.is_some()
            && !super::alerts::has_pending(&authority)
            && load_session_state(&authority, &id).is_ok_and(|bookmark| {
                bookmark.completion_epoch == session.epoch
                    && (bookmark.post_run_state.is_final()
                        || bookmark.post_run_state == PostRunReviewState::Skipped)
            })
        {
            pending.remove(&id);
        }
    }
    executed
}

/// One app-start recovery scan. Session saves enqueue newly completed hives.
fn recover_incomplete_sessions(state: &AppState) -> HashSet<String> {
    let Ok(entries) = fs::read_dir(state.storage.sessions_dir()) else {
        return HashSet::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let id = entry.file_name().into_string().ok()?;
            if safe_component(&id).is_err() {
                return None;
            }
            if super::alerts::has_pending(&entry.path()) {
                return Some(id);
            }
            let epoch = completion::read_epoch(&entry.path()).ok()??;
            let bookmark = load_session_state(&entry.path(), &id).ok()?;
            (bookmark.completion_epoch != Some(epoch) || !bookmark.post_run_state.is_final())
                .then_some(id)
        })
        .collect()
}

async fn process_session(
    state: &AppState,
    session: &ReviewSession,
    runner: &dyn ReviewerRunner,
    config: &TickConfig<'_>,
) -> Option<ExecutedSweep> {
    let id = &session.saved.id;
    let evidence = session.evidence_dir();
    let authority = state.storage.session_dir(id);
    let mut bookmark = load_session_state(&authority, id).ok()?;
    let epoch = session.epoch;
    let post_run = epoch.is_some();
    let mut changed = reset_outdated_review(&mut bookmark, epoch);
    if post_run
        && bookmark.post_run_state == PostRunReviewState::Passed
        && !verified_pass_is_current(
            state,
            session,
            &bookmark,
            config.claude_root,
            config.codex_root,
        )
    {
        reset_review(&mut bookmark);
        changed = true;
    }
    if changed {
        save_session_state(&authority, &bookmark).ok()?;
    }
    if post_run && !session.seats_quiesced(state) {
        return None;
    }
    let cadence = select_due_cadence(
        &session.saved.state,
        post_run,
        &bookmark,
        config.now,
        config.in_run_interval,
    )?;
    if post_run && !begin_post_run_attempt(&authority, &mut bookmark, epoch).ok()? {
        return None;
    }
    let mut options = session.sweep_options(
        state,
        cadence,
        config.reviewers,
        config.claude_root,
        config.codex_root,
    );
    options.in_run_guard_cursor = bookmark.in_run_guard_cursor;
    options.reviewed_disabled_actions = bookmark.reviewed_disabled_actions.clone();
    let notifier = OperatorNotifier {
        coordination_log: options.storage_coordination_log.as_deref(),
        event_bus: Some(Arc::clone(&state.event_bus)),
        app_handle: state.app_handle.as_ref(),
    };
    let outcome = execute_sweep_with_runner(
        &evidence,
        &authority,
        &options,
        runner,
        config.reviewer_timeout,
        &notifier,
    )
    .await;
    let mut outcome =
        handle_sweep_result(&authority, &mut bookmark, post_run, config.now, outcome)?;
    if post_run {
        let current = ReviewSession::load(state, id).ok()?;
        if current.epoch != epoch || !current.seats_quiesced(state) {
            bookmark.post_run_attempts = bookmark.post_run_attempts.saturating_sub(1);
            let _ = save_session_state(&authority, &bookmark);
            return None;
        }
        publish_post_run_outcome(&mut bookmark, &mut outcome, config.now);
        if bookmark.post_run_state == PostRunReviewState::Passed
            && !verified_pass_is_current(
                state,
                &current,
                &bookmark,
                config.claude_root,
                config.codex_root,
            )
        {
            reset_review(&mut bookmark);
            save_session_state(&authority, &bookmark).ok()?;
            return None;
        }
    } else {
        super::reviewers::record_in_run_outcome(&mut bookmark, &outcome, config.now);
    }
    save_session_state(&authority, &bookmark).ok()?;
    Some(outcome)
}

fn handle_sweep_result(
    authority: &Path,
    bookmark: &mut MonitorSessionState,
    post_run: bool,
    now: DateTime<Utc>,
    outcome: io::Result<ExecutedSweep>,
) -> Option<ExecutedSweep> {
    match outcome {
        Ok(outcome) => Some(outcome),
        Err(error)
            if error
                .get_ref()
                .is_some_and(|cause| cause.is::<EvidenceChanged>()) =>
        {
            bookmark.post_run_attempts = bookmark.post_run_attempts.saturating_sub(1);
            let _ = save_session_state(authority, bookmark);
            None
        }
        Err(error) => {
            tracing::warn!(session_id = %bookmark.session_id, %error, "Action monitor sweep failed");
            if post_run {
                schedule_retry(
                    bookmark,
                    now,
                    "Could not read or persist review state".to_owned(),
                );
                let _ = save_session_state(authority, bookmark);
            }
            None
        }
    }
}

fn publish_post_run_outcome(
    bookmark: &mut MonitorSessionState,
    outcome: &mut ExecutedSweep,
    now: DateTime<Utc>,
) {
    if let Some(reason) = outcome.retry_reason.take() {
        schedule_retry(bookmark, now, reason);
        outcome.post_run_state = bookmark.post_run_state;
        return;
    }
    bookmark.retry_reason = None;
    bookmark.retry_at = None;
    bookmark.post_run_state = outcome.post_run_state;
    bookmark.post_run_completed_at = Some(now);
    bookmark.reviewed_evidence = (outcome.post_run_state == PostRunReviewState::Passed)
        .then_some(outcome.reconcile.evidence_digest);
}

fn schedule_retry(bookmark: &mut MonitorSessionState, now: DateTime<Utc>, reason: String) {
    bookmark.retry_reason = Some(reason);
    if bookmark.post_run_attempts >= MAX_POST_RUN_ATTEMPTS {
        bookmark.post_run_state = PostRunReviewState::Failed;
        bookmark.retry_at = None;
    } else {
        let delay = 30_i64 * 2_i64.pow(u32::from(bookmark.post_run_attempts.saturating_sub(1)));
        bookmark.post_run_state = PostRunReviewState::Running;
        bookmark.retry_at = Some(now + chrono::Duration::seconds(delay));
    }
}

pub(crate) fn verified_pass_is_current(
    state: &AppState,
    session: &ReviewSession,
    bookmark: &MonitorSessionState,
    claude_root: Option<&Path>,
    codex_root: Option<&Path>,
) -> bool {
    session.epoch.is_some()
        && bookmark.completion_epoch == session.epoch
        && session.seats_quiesced(state)
        && session.watermark_is_current(state, bookmark, claude_root, codex_root)
        && session.seats_quiesced(state)
        && completion::read_epoch(&state.storage.session_dir(&session.saved.id))
            .ok()
            .flatten()
            == session.epoch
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
        bookmark
            .retry_reason
            .get_or_insert_with(|| "Review interrupted before producing a result".to_owned());
        bookmark.retry_at = None;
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

fn reset_outdated_review(bookmark: &mut MonitorSessionState, epoch: Option<DateTime<Utc>>) -> bool {
    if bookmark.completion_epoch == epoch
        && (epoch.is_some() || bookmark.post_run_state == PostRunReviewState::Pending)
    {
        return false;
    }
    reset_review(bookmark);
    true
}

fn reset_review(bookmark: &mut MonitorSessionState) {
    bookmark.completion_epoch = None;
    bookmark.post_run_state = PostRunReviewState::Pending;
    bookmark.post_run_attempts = 0;
    bookmark.post_run_sweep_id = None;
    bookmark.post_run_completed_at = None;
    bookmark.reviewed_evidence = None;
    bookmark.retry_at = None;
    bookmark.retry_reason = None;
}

/// Decide which sweep cadence (if any) is due for a session right now.
///
/// R5 invariant: ONLY `Completed`/`Closed` sessions run `PostRunBlocking`, and
/// only when `post_run_state` is `Pending` or `Running` (mid-sweep recovery).
/// `Running` sessions ONLY run `InRunReportOnly` on the 30-minute cadence.
pub fn select_due_cadence(
    session_state: &str,
    post_run: bool,
    bookmark: &MonitorSessionState,
    now: DateTime<Utc>,
    in_run_interval: Duration,
) -> Option<MonitorCadence> {
    match session_state {
        "Running" if !post_run => {
            if is_in_run_sweep_due(bookmark.last_in_run_sweep_at, now, in_run_interval) {
                Some(MonitorCadence::InRunReportOnly)
            } else {
                None
            }
        }
        "Completed" | "Closed" if post_run => match bookmark.post_run_state {
            PostRunReviewState::Pending | PostRunReviewState::Skipped => {
                Some(MonitorCadence::PostRunBlocking)
            }
            PostRunReviewState::Running => bookmark
                .retry_at
                .is_none_or(|at| now >= at)
                .then_some(MonitorCadence::PostRunBlocking),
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
    let (partitions, uncovered) =
        assign_available_partitions(&reconcile.review_actions, &options.available_reviewers);
    let mut reviewer_outcome =
        review_partitions(authority, options, runner, reviewer_timeout, &partitions).await;
    for actor in uncovered {
        reviewer_outcome.record_actor_unavailable(options, actor);
    }
    let reviewer_findings_count = reviewer_outcome.findings.len();
    let unreviewable = reviewer_outcome.unreviewable || reconcile.coverage_incomplete;
    let retry_reason = reviewer_outcome.retry_reason;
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

    if let Err(error) = super::alerts::retry_pending(authority, notifier).await {
        tracing::warn!(session_id = %options.session_id, %error, "Action monitor alert delivery pending");
    }
    let post_run_state = classify_post_run_state(
        state_dir,
        options.cadence,
        unreviewable,
        promotion_block.is_some(),
        &all_findings,
    );

    let retry_reason = retry_reason.filter(|_| post_run_state == PostRunReviewState::Passed);
    let post_run_state = if retry_reason.is_some() {
        PostRunReviewState::Running
    } else {
        post_run_state
    };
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
        reviewed_actions: reviewer_outcome.reviewed_actions,
        promotion_block,
        retry_reason,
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

fn record_disabled_once(state_dir: &Path, session_id: &str, epoch: Option<DateTime<Utc>>) {
    let Ok(mut bookmark) = load_session_state(state_dir, session_id) else {
        return;
    };
    let mut dirty = false;

    if !bookmark.disabled_ledgered {
        let finding = build_finding(
            session_id,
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
            session_id,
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

pub(crate) fn operator_retry(state: &AppState, id: &str) -> Result<(), String> {
    static OPERATOR_RETRY: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let _guard = OPERATOR_RETRY.lock();
    let session = ReviewSession::load(state, id).map_err(|error| error.to_string())?;
    let authority = state.storage.session_dir(id);
    let mut bookmark = load_session_state(&authority, id).map_err(|error| error.to_string())?;
    if session.epoch.is_none()
        || bookmark.completion_epoch != session.epoch
        || bookmark.post_run_state != PostRunReviewState::Failed
        || bookmark.retry_reason.is_none()
        || super::read_promotion_block(&authority)
            .map_err(|error| error.to_string())?
            .is_some_and(|block| block.blocked && block.completion_epoch == session.epoch)
    {
        return Err(
            "The current completion has no exhausted infrastructure-only review to retry".into(),
        );
    }
    reset_review(&mut bookmark);
    bookmark.completion_epoch = session.epoch;
    save_session_state(&authority, &bookmark).map_err(|error| error.to_string())?;
    completion::enqueue(&state.storage.sessions_dir(), id);
    Ok(())
}

pub(crate) fn default_transcript_root(_relative: &str) -> Option<PathBuf> {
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
