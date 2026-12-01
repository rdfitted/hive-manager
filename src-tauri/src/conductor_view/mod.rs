pub mod admission;
pub mod reaper;
mod watcher;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::claims::{self, Claim, ClaimsError, ClaimsStore, RepoKey};
use crate::http::state::AppState;
use crate::session::Session;
use crate::storage::{ConversationMessage, PersistedSession, SessionStorage, StorageError};

pub async fn watch(state: Arc<AppState>) {
    watcher::run(state, watcher::headroom).await;
}

#[derive(Debug, thiserror::Error)]
pub enum ViewError {
    #[error(transparent)]
    Claims(#[from] ClaimsError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Join(#[from] tokio::task::JoinError),
}

#[derive(Debug, Serialize)]
pub struct HiveAgent {
    pub id: String,
    pub role: String,
    pub status: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct HiveView {
    pub session_id: String,
    pub name: Option<String>,
    pub state: String,
    pub last_activity_at: DateTime<Utc>,
    pub agents: Vec<HiveAgent>,
    pub claims: Vec<Claim>,
    pub landed_commits: Vec<String>,
    pub shared_tail: Vec<ConversationMessage>,
}

pub async fn list_hives(
    storage: Arc<SessionStorage>,
    active: Vec<Session>,
    repo: RepoKey,
    tail: usize,
) -> Result<Vec<HiveView>, ViewError> {
    let mut hives = tokio::task::spawn_blocking({
        let storage = storage.clone();
        move || project_hives(&storage, active, &repo)
    })
    .await??;
    for hive in &mut hives {
        let mut messages = storage
            .read_conversation(&hive.session_id, "shared", None)
            .await?;
        if let Some(latest) = messages.last() {
            hive.last_activity_at = hive.last_activity_at.max(latest.timestamp);
        }
        let start = messages.len().saturating_sub(tail);
        hive.shared_tail = messages.split_off(start);
    }
    hives.sort_by(|a, b| {
        b.last_activity_at
            .cmp(&a.last_activity_at)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    Ok(hives)
}

fn project_hives(
    storage: &SessionStorage,
    active: Vec<Session>,
    repo: &RepoKey,
) -> Result<Vec<HiveView>, ViewError> {
    let active_ids: HashSet<_> = active.iter().map(|session| session.id.as_str()).collect();
    let mut resolved_paths = HashMap::new();
    let mut hives = Vec::new();
    for summary in storage.list_sessions()? {
        if active_ids.contains(summary.id.as_str())
            || !matches_repo(&mut resolved_paths, Path::new(&summary.project_path), repo)
        {
            continue;
        }
        match storage.load_session(&summary.id) {
            Ok(session) => hives.push(from_persisted(session)),
            Err(StorageError::SessionNotFound(_)) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    hives.extend(active.into_iter().filter_map(|session| {
        matches_repo(&mut resolved_paths, &session.project_path, repo).then(|| from_active(session))
    }));

    let mut by_session: HashMap<String, Vec<Claim>> = HashMap::new();
    for claim in ClaimsStore::new(storage.base_dir()).list(repo)?.claims {
        by_session
            .entry(claim.session_id.clone())
            .or_default()
            .push(claim);
    }
    for hive in &mut hives {
        hive.claims = by_session.remove(&hive.session_id).unwrap_or_default();
        hive.landed_commits = hive
            .claims
            .iter()
            .filter_map(|claim| claim.landing_commit.clone())
            .collect();
        hive.landed_commits.sort_unstable();
        hive.landed_commits.dedup();
    }
    Ok(hives)
}

fn matches_repo(
    cache: &mut HashMap<PathBuf, Option<RepoKey>>,
    path: &Path,
    requested: &RepoKey,
) -> bool {
    cache
        .entry(path.to_path_buf())
        .or_insert_with(|| match claims::repo_key(path) {
            Ok(key) => Some(key),
            Err(error) => {
                tracing::debug!(%error, "conductor view could not resolve a session repository");
                None
            }
        })
        .as_ref()
        == Some(requested)
}

fn from_persisted(session: PersistedSession) -> HiveView {
    HiveView {
        session_id: session.id,
        name: session.name,
        state: session.state,
        last_activity_at: session.last_activity_at.unwrap_or(session.created_at),
        agents: session
            .agents
            .into_iter()
            .map(|agent| HiveAgent {
                id: agent.id,
                role: agent.role,
                status: None,
            })
            .collect(),
        claims: Vec::new(),
        landed_commits: Vec::new(),
        shared_tail: Vec::new(),
    }
}

fn from_active(session: Session) -> HiveView {
    HiveView {
        session_id: session.id,
        name: session.name,
        state: format!("{:?}", session.state),
        last_activity_at: session.last_activity_at,
        agents: session
            .agents
            .into_iter()
            .map(|agent| HiveAgent {
                id: agent.id,
                role: format!("{:?}", agent.role),
                status: Some(format!("{:?}", agent.status)),
            })
            .collect(),
        claims: Vec::new(),
        landed_commits: Vec::new(),
        shared_tail: Vec::new(),
    }
}

#[cfg(test)]
mod tests;
