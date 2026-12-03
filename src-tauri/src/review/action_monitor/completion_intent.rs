//! Durable handoff between accepting a Hive completion and tearing down its seats.

use crate::coordination::{CoordinationMessage, MessageType};
use crate::http::{handlers::tripwire::guard_external_stop, state::AppState};
use crate::session::{CompletionError, SessionState};
use crate::tauri_shim::Emitter;
use crate::transport::feed::safe_component;
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tempfile::NamedTempFile;

const INTENT_FILE: &str = "hive-completion-intent.json";
const REPLY_GRACE: Duration = Duration::from_millis(500);

static ACTIVE: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

struct Claim(PathBuf);
impl Drop for Claim {
    fn drop(&mut self) {
        ACTIVE.lock().remove(&self.0);
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Intent {
    requested_at: DateTime<Utc>,
    failure: Option<String>,
}

pub(crate) fn accept(state: &Arc<AppState>, id: &str) -> io::Result<()> {
    safe_component(id).map_err(io::Error::other)?;
    let authority = state.storage.session_dir(id);
    let mut active = ACTIVE.lock();
    if !active.contains(&authority) {
        let current = read_intent(&authority)?;
        let intent = match current {
            Some(intent) if intent.failure.is_none() => intent,
            _ => {
                let intent = Intent {
                    requested_at: Utc::now(),
                    failure: None,
                };
                write_intent(&authority, &intent)?;
                intent
            }
        };
        enqueue(
            &mut active,
            Arc::clone(state),
            id.to_owned(),
            authority,
            intent,
        );
    }
    Ok(())
}

pub(super) fn recover(state: &Arc<AppState>) {
    let Ok(entries) = fs::read_dir(state.storage.sessions_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(id) = entry.file_name().into_string().ok() else {
            continue;
        };
        if safe_component(&id).is_err() {
            continue;
        }
        let authority = entry.path();
        match read_intent(&authority) {
            Ok(Some(intent)) if intent.failure.is_none() => {
                enqueue(&mut ACTIVE.lock(), Arc::clone(state), id, authority, intent);
            }
            Err(error) => tracing::warn!(%id, %error, "Could not recover Hive completion intent"),
            _ => {}
        }
    }
}

fn enqueue(
    active: &mut HashSet<PathBuf>,
    state: Arc<AppState>,
    id: String,
    authority: PathBuf,
    intent: Intent,
) {
    if !active.insert(authority.clone()) {
        return;
    }
    let claim = Claim(authority);
    tokio::spawn(async move {
        let deadline =
            intent.requested_at + chrono::Duration::from_std(REPLY_GRACE).unwrap_or_default();
        let delay = (deadline - Utc::now())
            .to_std()
            .unwrap_or_default()
            .min(REPLY_GRACE);
        tokio::time::sleep(delay).await;
        let result = tokio::task::spawn_blocking(move || execute(&state, &id, claim, intent)).await;
        if let Err(error) = result {
            tracing::warn!(%error, "Hive completion task interrupted");
        }
    });
}

fn execute(state: &AppState, id: &str, claim: Claim, intent: Intent) {
    let authority = &claim.0;
    let live = state.session_controller.read().get_session(id);
    let already_completed = match live {
        Some(session) => session.state == SessionState::Completed,
        None => state
            .storage
            .load_session(id)
            .is_ok_and(|session| session.state == "Completed"),
    };
    if already_completed {
        acknowledge(authority, id);
        return;
    }
    let result = guard_external_stop(state, id).and_then(|()| {
        state
            .session_controller
            .read()
            .mark_session_completed(id)
            .map_err(|error| match error {
                CompletionError::Blocked(error) => error.error,
                CompletionError::NotFound(message) | CompletionError::Storage(message) => message,
            })
    });
    match result {
        Ok(()) => acknowledge(authority, id),
        Err(error) => record_failure(state, id, claim, intent, &error),
    }
}

fn acknowledge(authority: &Path, id: &str) {
    if let Err(error) = fs::remove_file(authority.join(INTENT_FILE)) {
        if error.kind() != io::ErrorKind::NotFound {
            tracing::warn!(%id, %error, "Could not acknowledge completed Hive intent");
        }
    }
}

fn record_failure(state: &AppState, id: &str, claim: Claim, mut intent: Intent, error: &str) {
    let message = format!(
        "Completion could not finish. Retry after resolving the error. {}",
        super::storage::scrub_secret_text(error, &[]),
    );
    intent.failure = Some(message.clone());
    if let Err(error) = write_intent(&claim.0, &intent) {
        tracing::warn!(%id, %error, "Could not save failed Hive completion intent");
    }
    drop(claim);
    let note = CoordinationMessage::new(
        "SESSION-COMPLETION",
        "OPERATOR",
        &message,
        MessageType::Error,
    );
    if let Err(error) = state.storage.append_coordination_log(id, &note) {
        tracing::warn!(%id, %error, "Could not save the completion failure note");
    }
    if let Some(handle) = &state.app_handle {
        let _ = handle.emit(
            "session-completion-failed",
            serde_json::json!({
                "session_id": id,
                "message": message,
            }),
        );
    }
}

fn read_intent(authority: &Path) -> io::Result<Option<Intent>> {
    match fs::read(authority.join(INTENT_FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn has_pending_intent(authority: &Path) -> io::Result<bool> {
    Ok(read_intent(authority)?.is_some_and(|intent| intent.failure.is_none()))
}

fn write_intent(authority: &Path, intent: &Intent) -> io::Result<()> {
    fs::create_dir_all(authority)?;
    let mut file = NamedTempFile::new_in(authority)?;
    serde_json::to_writer(&mut file, intent)?;
    file.as_file().sync_all()?;
    file.persist(authority.join(INTENT_FILE))
        .map_err(|error| error.error)?;
    Ok(())
}
