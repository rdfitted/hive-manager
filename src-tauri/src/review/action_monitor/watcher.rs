//! Schedule bounded independent sweeps. A slow reviewer never owns the poll loop.

use super::reviewers::eligible_reviewers;
use super::scheduler::{
    default_transcript_root, load_session_state, process_candidate, recover_incomplete_sessions,
    ProcessReviewerRunner, TickConfig,
};
use super::spawner::DEFAULT_MONITOR_TIMEOUT;
use super::{completion, is_in_run_sweep_due, launch_mode, MonitorMode, IN_RUN_SWEEP_INTERVAL};
use crate::cli::health::CliHealthRegistry;
use crate::http::state::AppState;
use crate::session::{SessionState, SessionType};
use chrono::{DateTime, Utc};
use futures::FutureExt;
use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;

pub(super) const MAX_ACTIVE_SWEEPS: usize = 4;

pub(crate) async fn watch(state: Arc<AppState>) {
    super::completion_intent::recover(&state);
    let mut interval = tokio::time::interval(Duration::from_secs(30));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut reviewer_pool = Vec::new();
    let mut pending = recover_incomplete_sessions(&state);
    let mut active = HashSet::new();
    let mut jobs = JoinSet::<(String, bool)>::new();
    let mut last_health_check: Option<tokio::time::Instant> = None;
    loop {
        interval.tick().await;
        while let Some(result) = jobs.try_join_next() {
            if let Ok((id, keep)) = result {
                active.remove(&id);
                if keep {
                    pending.insert(id);
                }
            }
        }
        let mode = launch_mode();
        if mode == MonitorMode::Enabled
            && last_health_check.is_none_or(|last| last.elapsed() >= Duration::from_secs(5 * 60))
        {
            let api_port = state.config.read().await.api.port;
            let health = CliHealthRegistry::check_all(api_port).await;
            reviewer_pool = eligible_reviewers(&health.clis);
            last_health_check = Some(tokio::time::Instant::now());
        }

        for id in candidate_sessions(
            &state,
            &mut pending,
            mode,
            Utc::now(),
            IN_RUN_SWEEP_INTERVAL,
        ) {
            if jobs.len() >= MAX_ACTIVE_SWEEPS {
                break;
            }
            if !active.insert(id.clone()) {
                continue;
            }
            pending.remove(&id);
            let state = Arc::clone(&state);
            let reviewers = reviewer_pool.clone();
            jobs.spawn(async move {
                let claude_root = default_transcript_root(".claude/projects");
                let codex_root = default_transcript_root(".codex/sessions");
                let config = TickConfig {
                    mode,
                    now: Utc::now(),
                    in_run_interval: IN_RUN_SWEEP_INTERVAL,
                    reviewer_timeout: DEFAULT_MONITOR_TIMEOUT,
                    reviewers: &reviewers,
                    claude_root: claude_root.as_deref(),
                    codex_root: codex_root.as_deref(),
                };
                let task = process_candidate(&state, &ProcessReviewerRunner, &id, &config);
                let keep = AssertUnwindSafe(task)
                    .catch_unwind()
                    .await
                    .map(|(_, keep)| keep)
                    .unwrap_or_else(|_| {
                        tracing::warn!(%id, "Action monitor sweep interrupted");
                        true
                    });
                (id, keep)
            });
        }
    }
}

pub(super) fn candidate_sessions(
    state: &AppState,
    pending: &mut HashSet<String>,
    mode: MonitorMode,
    now: DateTime<Utc>,
    in_run_interval: Duration,
) -> Vec<String> {
    pending.extend(completion::take_queued(&state.storage.sessions_dir()));
    let mut terminal: Vec<_> = pending
        .iter()
        .filter(|id| {
            let authority = state.storage.session_dir(id);
            mode == MonitorMode::Disabled
                || super::alerts::has_pending(&authority)
                || load_session_state(&authority, id)
                    .is_ok_and(|bookmark| bookmark.retry_at.is_none_or(|at| now >= at))
        })
        .cloned()
        .collect();
    terminal.sort_unstable();
    let mut running: Vec<_> = state
        .session_controller
        .read()
        .list_sessions()
        .into_iter()
        .filter(|session| {
            session.state == SessionState::Running
                && matches!(session.session_type, SessionType::Hive { .. })
                && !pending.contains(&session.id)
        })
        .filter(|session| {
            let authority = state.storage.session_dir(&session.id);
            load_session_state(&authority, &session.id).is_ok_and(|bookmark| match mode {
                MonitorMode::Enabled => {
                    is_in_run_sweep_due(bookmark.last_in_run_sweep_at, now, in_run_interval)
                }
                MonitorMode::Disabled => !bookmark.disabled_ledgered,
            })
        })
        .map(|session| session.id)
        .collect();
    running.sort_unstable();
    terminal.extend(running);
    terminal
}
