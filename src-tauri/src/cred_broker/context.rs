use super::{profile, Failure, Result};
use ring::hmac;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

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

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Context {
    pub(super) session: String,
    pub(super) seat: String,
    pub(super) vendor: String,
    pub(super) state_dir: PathBuf,
    pub(super) project_root: PathBuf,
    pub(super) worktree: PathBuf,
    pub(super) api_port: u16,
    pub(super) approval_key: Vec<u8>,
    pub(super) scrubbed_app_env: Vec<String>,
    pub(super) token_tag: Vec<u8>,
    #[serde(skip)]
    pub(super) record_path: Option<PathBuf>,
}

impl Context {
    pub(super) fn load(session: &str, seat: &str, token: &str) -> Result<Self> {
        let path = context_path(&app_root()?, session, seat)?;
        let mut context = Self::read_at(&path)?;
        if context.session != session
            || context.seat != seat
            || token.is_empty()
            || token.len() > 256
        {
            return Err(Failure::ContextInvalid);
        }
        let key = hmac::Key::new(hmac::HMAC_SHA256, context.session.as_bytes());
        hmac::verify(&key, token.as_bytes(), &context.token_tag)
            .map_err(|_| Failure::ContextInvalid)?;
        context.record_path = Some(path);
        Ok(context)
    }

    pub(super) fn check_current(&self) -> Result<()> {
        if let Some(path) = &self.record_path {
            if Self::read_at(path)?.token_tag != self.token_tag {
                return Err(Failure::ContextInvalid);
            }
        }
        Ok(())
    }

    fn read_at(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|_| Failure::ContextInvalid)?;
        let text = profile::read_text(file).map_err(|_| Failure::ContextInvalid)?;
        serde_json::from_str(&text).map_err(|_| Failure::ContextInvalid)
    }
}

/// Called by the app for a guarded seat before the harness receives its token.
pub(crate) fn provision(launch: Launch<'_>) -> io::Result<()> {
    let root = app_root().map_err(io::Error::other)?;
    let path = context_path(&root, launch.session, launch.seat).map_err(io::Error::other)?;
    let approval_key = super::approval::public_key().map_err(io::Error::other)?;
    let mut context = Context {
        session: launch.session.to_owned(),
        seat: launch.seat.to_owned(),
        vendor: launch.vendor.to_owned(),
        state_dir: fs::canonicalize(launch.state_dir)?,
        project_root: fs::canonicalize(launch.project_root)?,
        worktree: fs::canonicalize(launch.worktree)?,
        api_port: launch.api_port,
        approval_key,
        scrubbed_app_env: launch.scrubbed_app_env.to_vec(),
        token_tag: Vec::new(),
        record_path: None,
    };
    let key = hmac::Key::new(hmac::HMAC_SHA256, context.session.as_bytes());
    context.token_tag = hmac::sign(&key, launch.seat_token.as_bytes())
        .as_ref()
        .to_vec();
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("invalid seat record path"))?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(&serde_json::to_vec(&context)?)?;
    file.as_file().sync_data()?;
    file.persist(path).map(|_| ()).map_err(|err| err.error)
}

/// Retire the offline seat capability when the application stops or replaces a seat.
pub(crate) fn revoke(session: &str, seat: &str) -> io::Result<()> {
    let root = app_root().map_err(io::Error::other)?;
    let path = context_path(&root, session, seat).map_err(io::Error::other)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(super) fn app_root() -> Result<PathBuf> {
    dirs::config_dir()
        .map(|root| root.join("hive-manager"))
        .ok_or(Failure::ContextInvalid)
}

fn context_path(root: &Path, session: &str, seat: &str) -> Result<PathBuf> {
    let suffix = seat
        .strip_prefix(session)
        .and_then(|name| name.strip_prefix('-'));
    let session_valid = uuid::Uuid::parse_str(session).is_ok_and(|id| id.to_string() == session);
    if !session_valid || !suffix.is_some_and(profile::valid_label) {
        return Err(Failure::ContextInvalid);
    }
    Ok(root
        .join("sessions")
        .join(session)
        .join("credential-seats")
        .join(format!("{seat}.json")))
}

pub(super) fn fingerprint(data: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut result = String::with_capacity(64);
    for byte in Sha256::digest(data) {
        let _ = write!(result, "{byte:02x}");
    }
    result
}
