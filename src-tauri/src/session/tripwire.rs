//! App-side view of the guard's persistent incident, independent of seat lifetimes.

use crate::adapters::{self, GuardAttachment, GuardSpawn};
use crate::cli::{agent_store, folder_trust};
use crate::cred_broker;
use crate::guard::frozen::{self, FreezeRecord, TripwireAlert, ALERT_FILE, FLAG_FILE};
use crate::http::state::AppState;
use crate::session::SessionState;
use crate::tauri_shim::Emitter;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub(crate) const EVENT: &str = "tripwire-updated";
const MAX_MARKER_BYTES: u64 = 256 * 1024;

#[derive(Debug, Serialize)]
pub(crate) struct Incident {
    pub id: String,
    #[serde(flatten)]
    record: FreezeRecord,
}

#[derive(Debug, Serialize)]
pub(crate) struct Alert {
    pub id: String,
    #[serde(flatten)]
    alert: TripwireAlert,
}

impl Alert {
    pub(crate) fn from_parts(id: String, alert: TripwireAlert) -> Self {
        Self { id, alert }
    }
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct Status {
    pub frozen: bool,
    pub incident: Option<Incident>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alert: Option<Alert>,
}

pub(crate) fn state_dir(project: &Path, session_id: &str) -> PathBuf {
    project.join(".hive-manager").join(session_id)
}

pub(crate) fn managed_session_id(id: &str) -> Option<&str> {
    let session_id = id.get(..36)?;
    (id.as_bytes().get(36) == Some(&b'-')
        && id.get(37..).is_some_and(|suffix| !suffix.is_empty())
        && uuid::Uuid::parse_str(session_id).is_ok())
    .then_some(session_id)
}

pub(crate) fn input_state_dir(
    id: &str,
    project_of: &dyn Fn(&str) -> Option<PathBuf>,
) -> Result<Option<PathBuf>, String> {
    let session = managed_session_id(id).or_else(|| {
        id.strip_prefix("scratch:")?
            .split_once(':')
            .map(|(session, _)| session)
    });
    let Some(session) = session else {
        return Ok(None);
    };
    let project = project_of(session)
        .ok_or_else(|| "Cannot resolve the session's tripwire state".to_owned())?;
    Ok(Some(state_dir(&project, session)))
}

/// Prepare the guard attachment and credential environment before a managed
/// launch picks its PTY or protocol transport.
pub(crate) struct ManagedSeatLaunch<'a> {
    pub(crate) attachment: GuardAttachment<'a>,
    pub(crate) removed_env: Vec<String>,
    project: PathBuf,
    state_dir: PathBuf,
    workspace: PathBuf,
}

impl<'a> ManagedSeatLaunch<'a> {
    pub(crate) fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub(crate) fn prepare(
        project_of: &dyn Fn(&str) -> Option<PathBuf>,
        id: &str,
        command: &str,
        args: &[&'a str],
        cwd: Option<&str>,
        api_port: Option<u16>,
    ) -> Result<Option<Self>, String> {
        let Some(session) = managed_session_id(id) else {
            return Ok(None);
        };
        let project = project_of(session)
            .ok_or_else(|| "Cannot resolve the managed session's tool guard state".to_owned())?;
        let cwd = cwd.map(Path::new).unwrap_or(&project);
        let state_dir = state_dir(&project, session);
        let project_root = project.canonicalize().ok();
        let worktree = folder_trust::managed_worktree_project(cwd, session)
            .and_then(|root| root.canonicalize().ok())
            .filter(|root| project_root.as_ref() == Some(root))
            .map(|_| cwd);
        let removed_env = cred_broker::app_env_names().map_err(|error| error.to_string())?;
        let attachment = adapters::guard_attachment(
            command,
            args,
            &GuardSpawn {
                session,
                seat: id,
                state_dir: &state_dir,
                cwd,
                worktree,
                project_of,
                store_dir: &agent_store::store_dir_for(id),
                agy_settings_overlay: None,
                api_port,
            },
        )?;
        let workspace = worktree
            .map(Path::to_path_buf)
            .unwrap_or_else(|| project.clone());
        Ok(Some(Self {
            attachment,
            removed_env,
            project,
            state_dir,
            workspace,
        }))
    }

    pub(crate) fn provision_context(
        &self,
        id: &str,
        command: &str,
        token: &str,
        api_port: u16,
    ) -> Result<(), String> {
        let session =
            managed_session_id(id).expect("managed guard attachment is session qualified");
        let vendor = Path::new(command)
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let vendor = if vendor == "antigravity" {
            "agy"
        } else {
            &vendor
        };
        cred_broker::context::provision(cred_broker::context::Launch {
            session,
            seat: id,
            vendor,
            state_dir: &self.state_dir,
            project_root: &self.project,
            worktree: &self.workspace,
            seat_token: token,
            api_port,
            scrubbed_app_env: &self.removed_env,
        })
        .map_err(|error| format!("Cannot provision seat credentials: {error}"))
    }
}

pub(crate) fn is_stopped(state: &SessionState) -> bool {
    matches!(state, SessionState::Completed | SessionState::Closed)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AdmissionError {
    #[error("hive_frozen: review the tripwire in Hive Manager")]
    Frozen,
    #[error("tripwire_state_unavailable: could not check the freeze marker")]
    Unavailable,
}

pub(crate) fn ensure_unfrozen(dir: &Path) -> Result<(), AdmissionError> {
    match frozen::is_frozen(dir) {
        Ok(false) => Ok(()),
        Ok(true) => Err(AdmissionError::Frozen),
        Err(error) => {
            tracing::warn!(%error, "Tripwire marker could not be checked");
            Err(AdmissionError::Unavailable)
        }
    }
}

pub(crate) fn load(dir: &Path) -> io::Result<Status> {
    let alert = load_alert(&dir.join(ALERT_FILE))?;
    let path = dir.join(FLAG_FILE);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Status {
                frozen: false,
                incident: None,
                alert,
            })
        }
        Err(error) => return Err(error),
    };
    let incident = if metadata.is_file() {
        match read_incident(&path) {
            Ok(incident) => incident,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Status {
                    frozen: false,
                    incident: None,
                    alert,
                })
            }
            Err(_) => None,
        }
    } else {
        None
    };
    Ok(Status {
        frozen: true,
        incident,
        alert,
    })
}

fn load_alert(path: &Path) -> io::Result<Option<Alert>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    match File::open(path) {
        Ok(file) => {
            file.take(MAX_MARKER_BYTES + 1).read_to_end(&mut bytes)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    if bytes.len() as u64 > MAX_MARKER_BYTES {
        return Ok(None);
    }
    Ok(serde_json::from_slice(&bytes).ok().map(|alert| Alert {
        id: format!("{:x}", Sha256::digest(&bytes)),
        alert,
    }))
}

fn read_incident(path: &Path) -> io::Result<Option<Incident>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_MARKER_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_MARKER_BYTES {
        return Ok(None);
    }
    Ok(serde_json::from_slice(&bytes).ok().map(|record| Incident {
        id: format!("{:x}", Sha256::digest(&bytes)),
        record,
    }))
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct WatchMarker {
    frozen: bool,
    incident_id: Option<String>,
    alert_id: Option<String>,
}

/// The first scan reports persisted freezes and tripwire alerts, including those written before app startup.
pub(crate) async fn watch(state: Arc<AppState>) {
    let Some(app) = state.app_handle.as_ref() else {
        return;
    };
    let mut seen: HashMap<String, WatchMarker> = HashMap::new();
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let controller = Arc::clone(&state.session_controller);
        let Ok(current) = tokio::task::spawn_blocking(move || {
            let sessions = controller.read().list_sessions();
            sessions
                .into_iter()
                .filter_map(|session| {
                    if is_stopped(&session.state) {
                        return None;
                    }
                    let dir = state_dir(&session.project_path, &session.id);
                    match load(&dir) {
                        Ok(status) if !status.frozen && status.alert.is_none() => None,
                        Ok(status) => Some((
                            session.id,
                            WatchMarker {
                                frozen: status.frozen,
                                incident_id: status.incident.map(|incident| incident.id),
                                alert_id: status.alert.map(|alert| alert.id),
                            },
                        )),
                        Err(_) => Some((
                            session.id,
                            WatchMarker {
                                frozen: true,
                                incident_id: None,
                                alert_id: None,
                            },
                        )),
                    }
                })
                .collect::<HashMap<_, _>>()
        })
        .await
        else {
            continue;
        };

        for session_id in changed_sessions(&seen, &current) {
            let _ = app.emit(EVENT, session_id);
        }
        seen = current;
    }
}

fn changed_sessions<'a, T: PartialEq>(
    previous: &'a HashMap<String, T>,
    current: &'a HashMap<String, T>,
) -> impl Iterator<Item = &'a str> {
    current
        .iter()
        .filter_map(|(id, marker)| (previous.get(id) != Some(marker)).then_some(id.as_str()))
        .chain(
            previous
                .keys()
                .filter_map(|id| (!current.contains_key(id)).then_some(id.as_str())),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tripwire_announces_persisted_incidents_on_first_scan_and_replacements_once() {
        let initial: HashMap<String, Option<String>> = HashMap::new();
        let first: HashMap<String, Option<String>> =
            HashMap::from([("fixture".into(), Some("first".into()))]);
        let replacement: HashMap<String, Option<String>> =
            HashMap::from([("fixture".into(), Some("second".into()))]);
        assert_eq!(
            changed_sessions(&initial, &first).collect::<Vec<_>>(),
            ["fixture"]
        );
        assert_eq!(changed_sessions(&first, &first).next(), None);
        assert_eq!(
            changed_sessions(&first, &replacement).collect::<Vec<_>>(),
            ["fixture"]
        );
        assert_eq!(
            changed_sessions(&replacement, &initial).collect::<Vec<_>>(),
            ["fixture"]
        );
    }
}
