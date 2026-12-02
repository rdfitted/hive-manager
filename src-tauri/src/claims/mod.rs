mod glob;

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use crate::repo_identity::RepoKey;
use crate::repo_identity::{self, RepoIdentityError};

#[derive(Debug, thiserror::Error)]
pub enum ClaimsError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("claim not found")]
    NotFound,
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Storage(#[from] crate::storage::StorageError),
}

impl From<RepoIdentityError> for ClaimsError {
    fn from(error: RepoIdentityError) -> Self {
        match error {
            RepoIdentityError::Invalid(reason) => Self::Invalid(reason),
            RepoIdentityError::Io(error) => Self::Io(error),
        }
    }
}

pub fn repo_key(path: &Path) -> Result<RepoKey, ClaimsError> {
    repo_identity::repo_key(path).map_err(ClaimsError::from)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimState {
    #[default]
    Claimed,
    Landed,
    Released,
}

#[derive(Debug, Deserialize)]
pub struct RegisterClaim {
    pub session_id: String,
    pub principal_id: String,
    #[serde(default)]
    pub node_ids: Vec<String>,
    #[serde(default)]
    pub path_globs: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct UpdateClaim {
    pub node_ids: Option<Vec<String>>,
    pub path_globs: Option<Vec<String>>,
    pub state: Option<ClaimState>,
    pub landing_commit: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Claim {
    pub id: Uuid,
    pub session_id: String,
    pub principal_id: String,
    pub node_ids: Vec<String>,
    pub path_globs: Vec<String>,
    pub state: ClaimState,
    pub landing_commit: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ClaimOverlap {
    pub claim_ids: [Uuid; 2],
    pub session_ids: [String; 2],
    pub first_seen_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct ClaimsSnapshot {
    pub claims: Vec<Claim>,
    pub overlaps: Vec<ClaimOverlap>,
}

impl ClaimsSnapshot {
    pub fn into_session(mut self, session_id: &str) -> Self {
        self.claims.retain(|claim| claim.session_id == session_id);
        self.overlaps
            .retain(|overlap| overlap.session_ids.iter().any(|id| id == session_id));
        self
    }
}

#[derive(Debug, Serialize)]
pub struct ClaimChange {
    pub claim: Claim,
    pub overlaps: Vec<ClaimOverlap>,
}

pub struct ClaimsStore {
    root: PathBuf,
}

pub fn list(repo_key: &RepoKey) -> Result<ClaimsSnapshot, ClaimsError> {
    #[cfg(not(test))]
    {
        let root = crate::storage::SessionStorage::get_app_data_dir()?;
        ClaimsStore::new(&root).list(repo_key)
    }
    #[cfg(test)]
    {
        let _ = repo_key;
        Err(ClaimsError::Invalid("use an explicit fixture ClaimsStore in tests"))
    }
}

impl ClaimsStore {
    pub fn new(app_data: &Path) -> Self {
        Self {
            root: app_data.join("claims"),
        }
    }

    pub fn list(&self, repo_key: &RepoKey) -> Result<ClaimsSnapshot, ClaimsError> {
        let dir = self.root.join(repo_key.as_str());
        let lock = match File::open(dir.join("claims.lock")) {
            Ok(lock) => lock,
            // The first writer creates the lock before publishing a snapshot.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ClaimsSnapshot::default());
            }
            Err(error) => return Err(error.into()),
        };
        FileExt::lock_shared(&lock)?;
        read_snapshot(&dir.join("claims.json"))
    }

    pub fn register(
        &self,
        repo_key: &RepoKey,
        input: RegisterClaim,
    ) -> Result<ClaimChange, ClaimsError> {
        let mut claim = Claim {
            id: Uuid::new_v4(),
            session_id: input.session_id,
            principal_id: input.principal_id,
            node_ids: input.node_ids,
            path_globs: input.path_globs,
            state: ClaimState::Claimed,
            landing_commit: None,
        };
        normalize_claim(&mut claim)?;
        self.write(repo_key, |snapshot| {
            snapshot.claims.push(claim.clone());
            Ok(claim)
        })
    }

    pub fn update(
        &self,
        repo_key: &RepoKey,
        id: Uuid,
        input: UpdateClaim,
    ) -> Result<ClaimChange, ClaimsError> {
        self.write(repo_key, |snapshot| {
            let claim = snapshot
                .claims
                .iter_mut()
                .find(|claim| claim.id == id)
                .ok_or(ClaimsError::NotFound)?;
            apply_update(claim, input)?;
            Ok(claim.clone())
        })
    }

    fn write<F>(&self, repo_key: &RepoKey, update: F) -> Result<ClaimChange, ClaimsError>
    where
        F: FnOnce(&mut ClaimsSnapshot) -> Result<Claim, ClaimsError>,
    {
        let dir = self.root.join(repo_key.as_str());
        fs::create_dir_all(&dir)?;
        // Lock a stable file, since the snapshot's inode is replaced by rename.
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("claims.lock"))?;
        FileExt::lock_exclusive(&lock)?;

        let path = dir.join("claims.json");
        let mut snapshot = read_snapshot(&path)?;
        let claim = update(&mut snapshot)?;
        let overlaps = refresh_overlaps(&mut snapshot, &claim);
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
        serde_json::to_writer(&mut tmp, &snapshot)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&path).map_err(|error| error.error)?;
        Ok(ClaimChange { claim, overlaps })
    }
}

// Callers hold the shared or exclusive lock until this closes the snapshot file.
fn read_snapshot(path: &Path) -> Result<ClaimsSnapshot, ClaimsError> {
    match File::open(path) {
        Ok(file) => Ok(serde_json::from_reader(io::BufReader::new(file))?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(ClaimsSnapshot::default()),
        Err(error) => Err(error.into()),
    }
}

fn normalize_claim(claim: &mut Claim) -> Result<(), ClaimsError> {
    crate::instance::guard_id(&claim.session_id)
        .map_err(|_| ClaimsError::Invalid("invalid session ID"))?;
    crate::instance::guard_id(&claim.principal_id)
        .map_err(|_| ClaimsError::Invalid("invalid principal ID"))?;
    if claim.node_ids.len() > 128 || claim.path_globs.len() > 64 {
        return Err(ClaimsError::Invalid("too many node IDs or path globs"));
    }
    if claim
        .node_ids
        .iter()
        .any(|id| id.trim().is_empty() || id.len() > 256 || id.chars().any(char::is_control))
    {
        return Err(ClaimsError::Invalid("invalid work-graph node ID"));
    }
    for pattern in &mut claim.path_globs {
        *pattern = glob::normalize(pattern, cfg!(windows))?;
    }
    claim.node_ids.sort_unstable();
    claim.node_ids.dedup();
    claim.path_globs.sort_unstable();
    claim.path_globs.dedup();
    if claim.node_ids.is_empty() && claim.path_globs.is_empty() {
        return Err(ClaimsError::Invalid(
            "at least one node ID or path glob is required",
        ));
    }
    Ok(())
}

fn apply_update(claim: &mut Claim, input: UpdateClaim) -> Result<(), ClaimsError> {
    let next = input.state.unwrap_or(claim.state);
    if claim.state != ClaimState::Claimed
        && (next != claim.state || input.node_ids.is_some() || input.path_globs.is_some())
    {
        return Err(ClaimsError::Invalid("landed and released claims are final"));
    }
    if let Some(ids) = input.node_ids {
        claim.node_ids = ids;
    }
    if let Some(globs) = input.path_globs {
        claim.path_globs = globs;
    }
    if let Some(commit) = input.landing_commit {
        if next != ClaimState::Landed
            || !matches!(commit.len(), 40 | 64)
            || !commit.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(ClaimsError::Invalid(
                "a landing commit must be a full Git object ID on a landed claim",
            ));
        }
        let commit = commit.to_ascii_lowercase();
        if claim
            .landing_commit
            .as_ref()
            .is_some_and(|existing| existing != &commit)
        {
            return Err(ClaimsError::Invalid("the landing commit is final"));
        }
        claim.landing_commit = Some(commit);
    }
    if next == ClaimState::Landed && claim.landing_commit.is_none() {
        return Err(ClaimsError::Invalid("a landed claim requires a landing commit"));
    }
    claim.state = next;
    normalize_claim(claim)
}

fn refresh_overlaps(snapshot: &mut ClaimsSnapshot, touched: &Claim) -> Vec<ClaimOverlap> {
    let now = Utc::now();
    let mut intersecting = std::collections::BTreeMap::new();
    if touched.state == ClaimState::Claimed {
        for other in &snapshot.claims {
            if other.state == ClaimState::Claimed
                && other.session_id != touched.session_id
                && claims_intersect(touched, other)
            {
                let pair = if touched.id < other.id {
                    [touched, other]
                } else {
                    [other, touched]
                };
                intersecting.insert(
                    pair.map(|claim| claim.id),
                    pair.map(|claim| claim.session_id.clone()),
                );
            }
        }
    }

    for overlap in &mut snapshot.overlaps {
        if overlap.ended_at.is_none()
            && overlap.claim_ids.contains(&touched.id)
            && intersecting.remove(&overlap.claim_ids).is_none()
        {
            overlap.ended_at = Some(now);
        }
    }
    let changes: Vec<_> = intersecting
        .into_iter()
        .map(|(claim_ids, session_ids)| ClaimOverlap {
            claim_ids,
            session_ids,
            first_seen_at: now,
            ended_at: None,
        })
        .collect();
    snapshot.overlaps.extend(changes.iter().cloned());
    changes
}

fn claims_intersect(a: &Claim, b: &Claim) -> bool {
    a.node_ids
        .iter()
        .any(|id| b.node_ids.binary_search(id).is_ok())
        || a.path_globs.iter().any(|left| {
            b.path_globs
                .iter()
                .any(|right| glob::intersects(left, right))
        })
}

#[cfg(test)]
mod tests;
