use super::{child::HostEnvironment, profile, Failure, Result};
use ring::hmac;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

type LiveSeats = HashMap<(String, String), Context>;
static LIVE_SEATS: LazyLock<Mutex<LiveSeats>> = LazyLock::new(Mutex::default);

pub(crate) struct Launch<'a> {
    pub(crate) session: &'a str,
    pub(crate) seat: &'a str,
    pub(crate) vendor: &'a str,
    pub(crate) state_dir: &'a Path,
    pub(crate) project_root: &'a Path,
    pub(crate) worktree: &'a Path,
    pub(crate) seat_token: &'a str,
    pub(crate) api_port: u16,
    pub(crate) scrubbed_app_env: &'a [String],
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Context {
    pub(super) session: String,
    pub(super) seat: String,
    pub(super) vendor: String,
    pub(super) state_dir: PathBuf,
    pub(super) project_root: PathBuf,
    pub(super) worktree: PathBuf,
    pub(super) api_port: u16,
    pub(super) scrubbed_app_env: Vec<String>,
    #[serde(default)]
    pub(super) child_environment: HostEnvironment,
    pub(super) token_tag: Vec<u8>,
    #[serde(skip)]
    pub(super) record_path: Option<PathBuf>,
    #[serde(skip)]
    pub(super) live: bool,
}

impl Context {
    pub(super) fn load(session: &str, seat: &str, token: &str) -> Result<Self> {
        let path = context_path(&app_root()?, session, seat)?;
        let mut context = Self::read_at(&path)?;
        if context.session != session || context.seat != seat || !context.matches_token(token) {
            return Err(Failure::ContextInvalid);
        }
        context.record_path = Some(path);
        Ok(context)
    }

    /// Server authority comes from the authenticated live launch and controller record.
    /// The CLI's persisted offline convenience record is never read here.
    pub(super) fn from_live(
        session: &str,
        seat: &str,
        token: &str,
        project: &Path,
    ) -> Result<Self> {
        let mut context = LIVE_SEATS
            .lock()
            .map_err(|_| Failure::ContextInvalid)?
            .get(&(session.to_owned(), seat.to_owned()))
            .cloned()
            .filter(|context| context.matches_token(token))
            .ok_or(Failure::ContextInvalid)?;
        let project = project
            .canonicalize()
            .map_err(|_| Failure::ContextInvalid)?;
        let state_dir = crate::session::tripwire::state_dir(&project, session)
            .canonicalize()
            .map_err(|_| Failure::ContextInvalid)?;
        if context.project_root != project || context.state_dir != state_dir {
            return Err(Failure::ContextInvalid);
        }
        context.project_root = project;
        context.state_dir = state_dir;
        Ok(context)
    }

    fn matches_token(&self, token: &str) -> bool {
        if token.is_empty() || token.len() > 256 {
            return false;
        }
        let key = hmac::Key::new(hmac::HMAC_SHA256, self.session.as_bytes());
        hmac::verify(&key, token.as_bytes(), &self.token_tag).is_ok()
    }

    pub(super) fn check_current(&self) -> Result<()> {
        if self.live {
            let seats = LIVE_SEATS.lock().map_err(|_| Failure::ContextInvalid)?;
            if seats.get(&(self.session.clone(), self.seat.clone())) != Some(self) {
                return Err(Failure::ContextInvalid);
            }
        } else if let Some(path) = &self.record_path {
            let mut current = Self::read_at(path)?;
            current.record_path = Some(path.clone());
            if &current != self {
                return Err(Failure::ContextInvalid);
            }
        }
        Ok(())
    }

    fn read_at(path: &Path) -> Result<Self> {
        let file = open_protected(path)?;
        let text = profile::read_text(file).map_err(|_| Failure::ContextInvalid)?;
        serde_json::from_str(&text).map_err(|_| Failure::ContextInvalid)
    }
}

/// Called by the app for a guarded seat before the harness receives its token.
pub(crate) fn provision(launch: Launch<'_>) -> io::Result<()> {
    let root = app_root().map_err(io::Error::other)?;
    let path = context_path(&root, launch.session, launch.seat).map_err(io::Error::other)?;
    let context = launch_context(launch)?;
    let mut seats = LIVE_SEATS
        .lock()
        .map_err(|_| io::Error::other("broker seat registry unavailable"))?;
    publish_protected(&path, &context)?;
    seats.insert((context.session.clone(), context.seat.clone()), context);
    Ok(())
}

fn session_paths(project: &Path, session: &str) -> io::Result<(PathBuf, PathBuf)> {
    if !valid_session(session) {
        return Err(io::Error::other("invalid broker session identity"));
    }
    let project = project.canonicalize()?;
    let state_dir = crate::session::tripwire::state_dir(&project, session);
    if state_dir.canonicalize()? != state_dir {
        return Err(io::Error::other("invalid broker launch state directory"));
    }
    Ok((project, state_dir))
}

fn launch_context(launch: Launch<'_>) -> io::Result<Context> {
    let (project_root, state_dir) = session_paths(launch.project_root, launch.session)?;
    if launch.state_dir.canonicalize()? != state_dir {
        return Err(io::Error::other("invalid broker launch state directory"));
    }
    let worktree = launch.worktree.canonicalize()?;
    let child_environment = HostEnvironment::capture(&project_root, &worktree);
    let mut context = Context {
        session: launch.session.to_owned(),
        seat: launch.seat.to_owned(),
        vendor: launch.vendor.to_owned(),
        state_dir,
        project_root,
        worktree,
        api_port: launch.api_port,
        scrubbed_app_env: launch.scrubbed_app_env.to_vec(),
        child_environment,
        token_tag: Vec::new(),
        record_path: None,
        live: true,
    };
    let key = hmac::Key::new(hmac::HMAC_SHA256, context.session.as_bytes());
    context.token_tag = hmac::sign(&key, launch.seat_token.as_bytes())
        .as_ref()
        .to_vec();
    Ok(context)
}

/// Retire both bindings before the caller can use a replaced seat.
pub(crate) fn revoke(session: &str, seat: &str) -> io::Result<()> {
    let mut seats = LIVE_SEATS
        .lock()
        .map_err(|_| io::Error::other("broker seat registry unavailable"))?;
    seats.remove(&(session.to_owned(), seat.to_owned()));
    let root = app_root().map_err(io::Error::other)?;
    let path = context_path(&root, session, seat).map_err(io::Error::other)?;
    match fs::symlink_metadata(&path) {
        Ok(_) => fs::remove_file(canonical_record(&path).map_err(io::Error::other)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn app_root() -> Result<PathBuf> {
    #[cfg(windows)]
    let config = dirs::config_dir().ok_or(Failure::ContextInvalid)?;
    #[cfg(unix)]
    let config = account_config_dir()?;
    Ok(config.join("hive-manager"))
}

#[cfg(unix)]
fn account_config_dir() -> Result<PathBuf> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt as _;
    // Broker anchors must survive a caller-supplied HOME or XDG_CONFIG_HOME.
    let mut buffer = vec![0u8; 16 * 1024];
    let mut user = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    // SAFETY: all writable storage lives through getpwuid_r, and its result is checked below.
    let code = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            user.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    if code != 0 || result.is_null() {
        return Err(Failure::ContextInvalid);
    }
    // SAFETY: a successful, non-null result initializes passwd and points into buffer.
    let dir = unsafe { (*result).pw_dir };
    if dir.is_null() {
        return Err(Failure::ContextInvalid);
    }
    let home = PathBuf::from(OsStr::from_bytes(unsafe { CStr::from_ptr(dir) }.to_bytes()));
    if !home.is_absolute() {
        return Err(Failure::ContextInvalid);
    }
    #[cfg(target_os = "macos")]
    return Ok(home.join("Library/Application Support"));
    #[cfg(not(target_os = "macos"))]
    Ok(home.join(".config"))
}

pub(super) fn valid_session(session: &str) -> bool {
    uuid::Uuid::parse_str(session).is_ok_and(|id| id.to_string() == session)
}

fn context_path(root: &Path, session: &str, seat: &str) -> Result<PathBuf> {
    let suffix = seat
        .strip_prefix(session)
        .and_then(|name| name.strip_prefix('-'));
    if !valid_session(session) || !suffix.is_some_and(profile::valid_label) {
        return Err(Failure::ContextInvalid);
    }
    Ok(root
        .join("credential-broker")
        .join("seats")
        .join(session)
        .join(format!("{seat}.json")))
}

fn canonical_record(path: &Path) -> Result<PathBuf> {
    let root = app_root()?;
    let relative = path
        .strip_prefix(&root)
        .map_err(|_| Failure::ContextInvalid)?;
    let canonical_root = root.canonicalize().map_err(|_| Failure::ContextInvalid)?;
    let canonical = path.canonicalize().map_err(|_| Failure::ContextInvalid)?;
    if canonical != canonical_root.join(relative) {
        return Err(Failure::ContextInvalid);
    }
    Ok(canonical)
}

pub(super) fn open_protected(path: &Path) -> Result<File> {
    let canonical = canonical_record(path)?;
    let file = File::open(&canonical).map_err(|_| Failure::ContextInvalid)?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(Failure::ContextInvalid);
    }
    #[cfg(windows)]
    if profile::opened_path(&file).as_deref() != Some(canonical.as_path()) {
        return Err(Failure::ContextInvalid);
    }
    Ok(file)
}

pub(crate) fn publish_protected(path: &Path, payload: &impl Serialize) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("invalid broker record path"))?;
    fs::create_dir_all(parent)?;
    let canonical = canonical_record(parent).map_err(io::Error::other)?;
    let mut file = tempfile::NamedTempFile::new_in(&canonical)?;
    serde_json::to_writer(&mut file, payload)?;
    file.write_all(b"\n")?;
    file.as_file().sync_data()?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("invalid broker record name"))?;
    file.persist(canonical.join(name))
        .map(|_| ())
        .map_err(|err| err.error)
}

pub(super) fn fingerprint(data: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut result = String::with_capacity(64);
    for byte in Sha256::digest(data) {
        let _ = write!(result, "{byte:02x}");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_broker_rejects_redirected_state_and_uses_the_registered_paths() {
        let storage = tempfile::tempdir().unwrap();
        let project = storage.path().join("registered-project");
        let other = storage.path().join("another-project");
        let session = uuid::Uuid::new_v4().to_string();
        let seat = format!("{session}-credential-fixture");
        let state = crate::session::tripwire::state_dir(&project, &session);
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(crate::session::tripwire::state_dir(&other, &session)).unwrap();
        let token = "synthetic-seat-fixture";
        let context = launch_context(Launch {
            session: &session,
            seat: &seat,
            seat_token: token,
            vendor: "codex",
            state_dir: &state,
            project_root: &project,
            worktree: &project,
            api_port: 18800,
            scrubbed_app_env: &[],
        })
        .unwrap();
        let identity = (session.clone(), seat.clone());
        LIVE_SEATS.lock().unwrap().insert(identity.clone(), context);

        let result = Context::from_live(&session, &seat, token, &project);
        let rejected_project = Context::from_live(&session, &seat, token, &other);
        let rejected_seat =
            Context::from_live(&session, &seat, "different-synthetic-token", &project);
        LIVE_SEATS.lock().unwrap().remove(&identity);

        let record = result.unwrap();
        assert_eq!(record.project_root, project.canonicalize().unwrap());
        assert_eq!(record.state_dir, state.canonicalize().unwrap());
        assert!(record.record_path.is_none());
        assert!(matches!(rejected_project, Err(Failure::ContextInvalid)));
        assert!(matches!(rejected_seat, Err(Failure::ContextInvalid)));
        assert!(matches!(
            record.check_current(),
            Err(Failure::ContextInvalid)
        ));
    }

    #[test]
    fn offline_seat_record_rejects_an_embedded_approval_key() {
        let mut record = serde_json::json!({
            "session": "fixture-session", "seat": "fixture-seat", "vendor":"codex",
            "state_dir": "fixture-state", "project_root": "fixture-project", "worktree": "fixture-worktree",
            "api_port": 18800, "scrubbed_app_env": [], "token_tag": []
        });
        assert!(serde_json::from_value::<Context>(record.clone()).is_ok());
        record["approval_key"] = serde_json::json!([0, 1, 2, 3]);
        assert!(serde_json::from_value::<Context>(record).is_err());
    }
}
