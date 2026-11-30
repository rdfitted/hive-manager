//! Load a review roster without putting a closed hive back into the live controller.

use super::{
    collect_reconcile_only, completion,
    scheduler::MonitorSessionState,
    schema::{claude_transcript_path, CodexSeatIdentity},
    MonitorCadence, SweepOptions, Vendor,
};
use crate::domain::WorkspaceStrategy;
use crate::http::state::AppState;
use crate::session::SessionState;
use crate::storage::{PersistedAgentInfo, PersistedSession, SessionTypeInfo, StorageError};
use crate::transport::{feed::safe_component, EventSource};
use chrono::{DateTime, Utc};
use std::path::{Path, PathBuf};

pub(crate) struct ReviewSession {
    pub saved: PersistedSession,
    pub epoch: Option<DateTime<Utc>>,
    prior_completion_unreadable: bool,
}

impl ReviewSession {
    pub fn load(state: &AppState, id: &str) -> Result<Self, StorageError> {
        let (saved, epoch, prior_completion_unreadable) =
            completion::load_session(&state.storage, id)?;
        let live_is_terminal =
            state
                .session_controller
                .read()
                .get_session(id)
                .is_none_or(|session| {
                    matches!(
                        session.state,
                        SessionState::Completed | SessionState::Closed
                    )
                });
        Ok(Self {
            saved,
            epoch: epoch.filter(|_| live_is_terminal),
            prior_completion_unreadable,
        })
    }

    pub fn is_hive(&self) -> bool {
        matches!(self.saved.session_type, SessionTypeInfo::Hive { .. })
    }

    pub fn evidence_dir(&self) -> PathBuf {
        Path::new(&self.saved.project_path)
            .join(".hive-manager")
            .join(&self.saved.id)
    }

    pub fn seats_quiesced(&self, state: &AppState) -> bool {
        let live = state.session_controller.read().get_session(&self.saved.id);
        let manager = state.pty_manager.read();
        let registry = state.transports();
        let still_running =
            |id: &str| manager.is_alive(id) || registry.get(&self.saved.id, id).is_some();
        if self
            .saved
            .agents
            .iter()
            .any(|agent| still_running(&agent.id))
            || live
                .as_ref()
                .is_some_and(|session| session.agents.iter().any(|agent| still_running(&agent.id)))
        {
            return false;
        }
        let prefix = format!("{}-", self.saved.id);
        !manager
            .list_sessions()
            .iter()
            .any(|(id, _, _)| id.starts_with(&prefix) && still_running(id))
    }

    pub(super) fn watermark_is_current(
        &self,
        state: &AppState,
        bookmark: &MonitorSessionState,
        claude_root: Option<&Path>,
        codex_root: Option<&Path>,
    ) -> bool {
        let Some(reviewed) = bookmark.reviewed_evidence else {
            return false;
        };
        let options = self.sweep_options(
            state,
            MonitorCadence::PostRunBlocking,
            &[],
            claude_root,
            codex_root,
        );
        collect_reconcile_only(&self.evidence_dir(), &options).is_ok_and(|current| {
            !current.coverage_incomplete
                && current.start_receipt_gap_count == 0
                && current.evidence_digest == reviewed
        })
    }

    pub fn sweep_options(
        &self,
        state: &AppState,
        cadence: MonitorCadence,
        reviewers: &[Vendor],
        claude_root: Option<&Path>,
        codex_root: Option<&Path>,
    ) -> SweepOptions {
        let session = &self.saved;
        let mut options = match cadence {
            MonitorCadence::InRunReportOnly => SweepOptions::in_run_report_only(&session.id),
            MonitorCadence::PostRunBlocking => SweepOptions::post_run(&session.id),
        };
        let authority = state.storage.session_dir(&session.id);
        options.storage_coordination_log = Some(authority.join("coordination/coordination.log"));
        options.app_data_session_dir = Some(authority);
        options.available_reviewers = reviewers.to_vec();
        options.completion_epoch = self.epoch;
        options.prior_completion_unreadable = self.prior_completion_unreadable;
        options.codex_rollout_root = codex_root.map(Path::to_path_buf);
        #[cfg(test)]
        if options.codex_rollout_root.is_none() {
            options.codex_rollout_root = options
                .app_data_session_dir
                .as_ref()
                .map(|dir| dir.join("fixture-codex-rollouts"));
        }
        for agent in &session.agents {
            let Some(vendor) = Vendor::parse(&agent.config.cli) else {
                options.unsupported_seats.insert(agent.id.clone());
                continue;
            };
            options.known_seat_vendors.insert(agent.id.clone(), vendor);
            let cwd = seat_cwd(state, session, agent);
            let key = agent.transcript_session_id.as_deref();
            match vendor {
                Vendor::Claude => {
                    if let Some((root, key)) = claude_root
                        .zip(key)
                        .filter(|(_, key)| safe_component(key).is_ok())
                    {
                        options
                            .raw_claude_transcripts
                            .push((agent.id.clone(), claude_transcript_path(root, &cwd, key)));
                    } else {
                        options.invalid_transcript_seats.push(agent.id.clone());
                    }
                }
                Vendor::Codex => {
                    if let Some((key, spawned_at)) = key.zip(agent.transcript_spawned_at) {
                        let (protocol_thread, registered_protocol) =
                            codex_identity(state, session, agent);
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
                Vendor::Agy => {}
            }
        }
        options
    }
}

fn codex_identity(
    state: &AppState,
    session: &PersistedSession,
    agent: &PersistedAgentInfo,
) -> (Option<String>, bool) {
    let transport = state
        .transports()
        .get(&session.id, &agent.id)
        .filter(|entry| entry.transport.capabilities().event_source == EventSource::Protocol);
    let is_uuid = |thread: &String| uuid::Uuid::parse_str(thread).is_ok();
    match transport {
        Some(entry) => (entry.thread_id.filter(is_uuid), true),
        None => (agent.provider_session_id.clone().filter(is_uuid), false),
    }
}

fn seat_cwd(state: &AppState, session: &PersistedSession, agent: &PersistedAgentInfo) -> PathBuf {
    if let Some(cwd) = state
        .pty_manager
        .read()
        .spawn_cwd(&agent.id)
        .or_else(|| agent.transcript_cwd.clone())
    {
        return PathBuf::from(cwd);
    }
    let project = Path::new(&session.project_path);
    if session.no_git || matches!(agent.role.as_str(), "Evaluator" | "Prince") {
        return project.to_path_buf();
    }
    let Some(worktree) = session.worktree_path.as_deref() else {
        return project.to_path_buf();
    };
    if session.execution_policy.workspace_strategy != WorkspaceStrategy::SharedCell {
        let seat = if agent.role == "Queen" {
            Some("queen".to_owned())
        } else {
            agent
                .role
                .strip_prefix("Worker(")
                .and_then(|role| role.split_once(','))
                .map(|(index, _)| format!("worker-{index}"))
        };
        if let Some(seat) = seat {
            return project
                .join(".hive-manager/worktrees")
                .join(&session.id)
                .join(seat);
        }
    }
    PathBuf::from(worktree)
}
