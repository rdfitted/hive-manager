//! Stable repository identity shared by claims, gate telemetry, and seat telemetry.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde::Serialize;
use sha2::{Digest, Sha256};

#[derive(Debug, thiserror::Error)]
pub enum RepoIdentityError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct RepoKey(String);

impl RepoKey {
    pub fn parse(value: String) -> Result<Self, RepoIdentityError> {
        if value.len() != 64
            || !value
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        {
            return Err(RepoIdentityError::Invalid("invalid repository key"));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn from_identity(identity: &str) -> Self {
        Self(format!("{:x}", Sha256::digest(identity.as_bytes())))
    }
}

pub fn repo_key(path: &Path) -> Result<RepoKey, RepoIdentityError> {
    let origin = git(path, &["config", "--local", "--get", "remote.origin.url"])?;
    let absolute_remote = if origin.status.success() {
        let value = String::from_utf8_lossy(&origin.stdout);
        network_identity(value.trim()).map(|identity| RepoKey::from_identity(&identity))
    } else {
        None
    };
    if let Some(key) = absolute_remote {
        return Ok(key);
    }

    let checkout = main_checkout(path)?;
    if origin.status.success() {
        let value = String::from_utf8_lossy(&origin.stdout);
        let value = value.trim();
        if let Some(local) = local_remote(value, &checkout) {
            return Ok(RepoKey::from_identity(&path_identity(&local)));
        }
    }
    Ok(RepoKey::from_identity(&path_identity(&checkout)))
}

fn main_checkout(path: &Path) -> Result<PathBuf, RepoIdentityError> {
    let output = git(path, &["worktree", "list", "--porcelain", "-z"])?;
    let first = output.stdout.split(|b| *b == 0).next().unwrap_or_default();
    let checkout = first
        .strip_prefix(b"worktree ")
        .and_then(|raw| std::str::from_utf8(raw).ok())
        .filter(|_| output.status.success())
        .ok_or(RepoIdentityError::Invalid("unable to resolve the main Git checkout"))?;
    Ok(Path::new(checkout).canonicalize()?)
}

fn git(path: &Path, args: &[&str]) -> std::io::Result<Output> {
    let mut command = Command::new("git");
    command.current_dir(path).args(args).stdin(Stdio::null());
    crate::process::hide_std_console_window(&mut command);
    command.output()
}

fn network_identity(remote: &str) -> Option<String> {
    if remote.contains("://") {
        let url = tauri::Url::parse(remote).ok()?;
        if url.scheme() == "file" {
            return None;
        }
        let host = url.host_str()?.to_ascii_lowercase();
        let port = url.port().filter(|&port| (url.scheme(), port) != ("ssh", 22));
        return normalized_network(&host, port, url.path());
    }

    let (host, path) = remote.split_once(':')?;
    let host = host.rsplit('@').next()?;
    if host.len() < 2 || host.contains(['/', '\\']) || host.chars().any(char::is_whitespace) {
        return None;
    }
    normalized_network(&host.to_ascii_lowercase(), None, path)
}

fn normalized_network(host: &str, port: Option<u16>, path: &str) -> Option<String> {
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if host.is_empty() || path.is_empty() {
        return None;
    }
    Some(match port {
        Some(port) => format!("remote:{host}:{port}/{path}"),
        None => format!("remote:{host}/{path}"),
    })
}

fn local_remote(remote: &str, checkout: &Path) -> Option<PathBuf> {
    let path = if remote.starts_with("file://") {
        tauri::Url::parse(remote).ok()?.to_file_path().ok()?
    } else if remote.is_empty() || remote.contains("://") {
        return None;
    } else {
        checkout.join(remote)
    };
    Some(path.canonicalize().unwrap_or(path))
}

fn path_identity(path: &Path) -> String {
    let value = path.to_string_lossy();
    let value = if cfg!(windows) {
        let value = value.replace('\\', "/");
        if let Some(unc) = value.strip_prefix("//?/UNC/") {
            format!("//{}", unc.to_lowercase())
        } else {
            value.strip_prefix("//?/").unwrap_or(&value).to_lowercase()
        }
    } else {
        value.into_owned()
    };
    format!("path:{value}")
}

#[cfg(test)]
pub(crate) use tests::fixture_git;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_remote_normalization() {
        let canonical = network_identity("https://name:secret@GITHUB.com/org/Repo.git/").unwrap();
        assert_eq!(canonical, network_identity("git@github.com:org/Repo.git").unwrap());
        assert_eq!(canonical, network_identity("ssh://git@GITHUB.com:22/org/Repo").unwrap());
        assert_ne!(canonical, network_identity("ssh://git@github.com:2222/org/Repo").unwrap());
        assert_ne!(canonical, network_identity("https://github.com/org/repo").unwrap());
    }

    pub(crate) fn fixture_git(path: &Path, args: &[&str]) {
        let output = git(path, args).unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn linked_worktrees_have_one_key_with_or_without_origin() {
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        let linked = temp.path().join("linked");
        std::fs::create_dir(&main).unwrap();
        fixture_git(&main, &["init"]);
        fixture_git(&main, &["-c", "user.name=Claims", "-c", "user.email=claims@example.invalid", "commit", "--allow-empty", "-m", "fixture"]);
        fixture_git(&main, &["worktree", "add", "--detach", linked.to_str().unwrap()]);
        assert_eq!(repo_key(&main).unwrap(), repo_key(&linked).unwrap());

        fixture_git(&main, &["remote", "add", "origin", "https://github.com/org/Repo.git"]);
        assert_eq!(repo_key(&main).unwrap(), repo_key(&linked).unwrap());
        assert_eq!(repo_key(&main).unwrap(), RepoKey::from_identity("remote:github.com/org/Repo"));
    }
}
