//! Durable completion identity and the scheduler's in-process work notifications.

use crate::storage::{PersistedSession, SessionTypeInfo};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

const EPOCH: &str = "action_monitor_completion_epoch";
const PRIOR_UNREADABLE: &str = "action_monitor_prior_completion_unreadable";
static QUEUED: LazyLock<Mutex<HashMap<PathBuf, HashSet<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn is_terminal(state: &str) -> bool {
    matches!(state, "Completed" | "Closed")
}

fn epoch(document: &Value) -> io::Result<Option<DateTime<Utc>>> {
    document
        .get(EPOCH)
        .map(|value| serde_json::from_value(value.clone()).map_err(io::Error::other))
        .transpose()
        .map(Option::flatten)
}

/// Store the run identity in the same atomic write as session state. An old
/// terminal record without an identity remains historical even after a rename.
pub(crate) fn session_document(path: &Path, session: &PersistedSession) -> io::Result<Value> {
    let mut next = serde_json::to_value(session)?;
    if !matches!(session.session_type, SessionTypeInfo::Hive { .. })
        || (!is_terminal(&session.state) && session.state != "Closing")
    {
        return Ok(next);
    }
    let (old, previous_epoch) = match prior_completion(path) {
        Ok(prior) => prior,
        Err(error) => {
            tracing::warn!(session_id = %session.id, %error, "Previous action monitor completion record unreadable");
            next[PRIOR_UNREADABLE] = Value::Bool(true);
            (Value::Null, None)
        }
    };
    if old[PRIOR_UNREADABLE] == Value::Bool(true) {
        next[PRIOR_UNREADABLE] = Value::Bool(true);
    }
    let previous_state = old["state"].as_str().unwrap_or_default();
    let carries_prior_completion =
        is_terminal(previous_state) || previous_state == "Closing" && old.get(EPOCH).is_some();
    if carries_prior_completion {
        // Carry an explicit null through Closing for a pre-monitor terminal hive.
        next[EPOCH] = serde_json::to_value(previous_epoch)?;
    } else if is_terminal(&session.state) {
        next[EPOCH] = serde_json::to_value(Utc::now())?;
    }
    Ok(next)
}

fn prior_completion(path: &Path) -> io::Result<(Value, Option<DateTime<Utc>>)> {
    match fs::read(path) {
        Ok(bytes) => {
            let document = serde_json::from_slice(&bytes)?;
            let completion = epoch(&document)?;
            Ok((document, completion))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((Value::Null, None)),
        Err(error) => Err(error),
    }
}

pub(super) fn read_epoch(authority: &Path) -> io::Result<Option<DateTime<Utc>>> {
    prior_completion(&authority.join("session.json")).map(|(_, completion)| completion)
}

/// Read session state and completion identity from a single committed document.
pub(super) fn load_session(
    storage: &crate::storage::SessionStorage,
    id: &str,
) -> Result<(PersistedSession, Option<DateTime<Utc>>, bool), crate::storage::StorageError> {
    use crate::storage::StorageError;
    crate::instance::guard_id(id).map_err(StorageError::InvalidPath)?;
    let path = storage.session_dir(id).join("session.json");
    crate::instance::guard_path(&path).map_err(StorageError::InvalidPath)?;
    let bytes = fs::read(&path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => StorageError::SessionNotFound(id.to_owned()),
        _ => error.into(),
    })?;
    let document = serde_json::from_slice::<Value>(&bytes)?;
    let completion = epoch(&document)?;
    let prior_unreadable = document[PRIOR_UNREADABLE] == Value::Bool(true);
    let session = serde_json::from_value::<PersistedSession>(document)?;
    crate::instance::guard_stored_session(id, &session).map_err(StorageError::InvalidPath)?;
    let completion = completion.filter(|_| is_terminal(&session.state));
    Ok((session, completion, prior_unreadable))
}

/// Called only after session.json has been replaced successfully.
pub(crate) fn session_saved(sessions_root: &Path, session: &PersistedSession, document: &Value) {
    if is_terminal(&session.state) && document.get(EPOCH).is_some_and(|value| !value.is_null()) {
        enqueue(sessions_root, &session.id);
    }
}

pub(crate) fn enqueue(sessions_root: &Path, id: &str) {
    QUEUED
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entry(sessions_root.to_path_buf())
        .or_default()
        .insert(id.to_owned());
}

pub(super) fn take_queued(sessions_root: &Path) -> HashSet<String> {
    QUEUED
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(sessions_root)
        .unwrap_or_default()
}
