use super::stream::Patterns;
use super::{Failure, Result};
use crate::gate::runner;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::Path;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

const RUN_LIMIT: Duration = Duration::from_secs(120);

#[derive(Deserialize, Serialize)]
pub(crate) struct Output {
    pub(super) status: i32,
    // Use base64 at the HTTP boundary, preserving arbitrary child bytes.
    pub(super) stdout: String,
    pub(super) stderr: String,
}

const HOST_NAMES: &[&str] = &[
    "APPDATA",
    "COMSPEC",
    "HOME",
    "HOMEDRIVE",
    "HOMEPATH",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "LOCALAPPDATA",
    "PATH",
    "PATHEXT",
    "PROGRAMDATA",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "TMPDIR",
    "USERPROFILE",
    "WINDIR",
];

/// The app captures these values when assigning the seat. Its broker can use
/// the same snapshot online and offline without inheriting the caller's environment.
#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub(super) struct HostEnvironment(BTreeMap<String, OsString>);

impl HostEnvironment {
    pub(super) fn capture(project: &Path, worktree: &Path) -> Self {
        let mut values: BTreeMap<_, _> = HOST_NAMES
            .iter()
            .filter_map(|&name| std::env::var_os(name).map(|value| (name.to_owned(), value)))
            .collect();
        if let Some(path) = values.remove("PATH") {
            if let Some(path) = trusted_path(&path, project, worktree) {
                values.insert("PATH".into(), path);
            }
        }
        Self(values)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&str, &OsStr)> {
        self.0
            .iter()
            .filter(|(name, _)| HOST_NAMES.contains(&name.as_str()))
            .map(|(name, value)| (name.as_str(), value.as_os_str()))
    }
}

fn trusted_path(path: &OsStr, project: &Path, worktree: &Path) -> Option<OsString> {
    let trusted = std::env::split_paths(path)
        .filter(|entry| entry.is_absolute())
        .filter_map(|entry| entry.canonicalize().ok())
        .filter(|entry| entry.is_dir() && !within(entry, project) && !within(entry, worktree));
    std::env::join_paths(trusted)
        .ok()
        .filter(|path| !path.is_empty())
}

#[cfg(windows)]
fn within(path: &Path, root: &Path) -> bool {
    let mut parts = path.components();
    root.components().all(|expected| {
        parts
            .next()
            .is_some_and(|part| part.as_os_str().eq_ignore_ascii_case(expected.as_os_str()))
    })
}

#[cfg(not(windows))]
fn within(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

pub(super) fn reserved_env(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    HOST_NAMES.contains(&name.as_str())
        || matches!(
            name.as_str(),
            "HIVE_AGENT_TOKEN"
                | "HIVE_AGENT_ID"
                | "HIVE_SESSION_ID"
                | "HIVE_ROLE"
                | "HIVE_TOOL_GUARD"
                | "BASH_ENV"
                | "ENV"
                | "NODE_OPTIONS"
                | "NODE_PATH"
                | "PYTHONHOME"
                | "PYTHONPATH"
                | "RUBYOPT"
                | "PERL5OPT"
        )
        || name.starts_with("LD_")
        || name.starts_with("DYLD_")
}

pub(super) struct Running(runner::Running);

pub(super) fn start(
    executable: &Path,
    cwd: &Path,
    args: &[OsString],
    host: &HostEnvironment,
    env: &str,
    secret: &str,
) -> Result<Running> {
    let vars = host
        .iter()
        .map(|(name, value)| (OsStr::new(name), value))
        .chain(std::iter::once((OsStr::new(env), OsStr::new(secret))));
    runner::spawn(executable, cwd, args, vars)
        .map(Running)
        .map_err(|_| Failure::ChildStart)
}

impl Running {
    pub(super) fn finish(self, patterns: Patterns) -> Result<Output> {
        let runner::Running {
            mut child,
            stdout,
            stderr,
        } = self.0;
        let result = collect(stdout, stderr, patterns, |deadline| {
            child.wait(Some(deadline)).map_err(|error| match error {
                runner::WaitError::Deadline => Failure::ChildTimeout,
                runner::WaitError::Process(_) => Failure::ChildOutput,
            })
        });
        if result.is_err() {
            child.stop();
        }
        result
    }
}

fn collect(
    stdout: impl Read + Send + 'static,
    stderr: impl Read + Send + 'static,
    patterns: Patterns,
    wait: impl FnOnce(Instant) -> Result<i32>,
) -> Result<Output> {
    let deadline = Instant::now() + RUN_LIMIT;
    let patterns = Arc::new(patterns);
    let stdout = drain(stdout, Arc::clone(&patterns))?;
    let stderr = drain(stderr, patterns)?;
    let status = wait(deadline)?;
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;
    Ok(Output {
        status,
        stdout: STANDARD.encode(receive(stdout, deadline)?),
        stderr: STANDARD.encode(receive(stderr, deadline)?),
    })
}

fn drain(
    reader: impl Read + Send + 'static,
    patterns: Arc<Patterns>,
) -> Result<mpsc::Receiver<std::io::Result<Vec<u8>>>> {
    let (tx, rx) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("hive-credential-output".into())
        .spawn(move || {
            let _ = tx.send(patterns.read(reader));
        })
        .map_err(|_| Failure::ChildOutput)?;
    Ok(rx)
}

fn receive(rx: mpsc::Receiver<std::io::Result<Vec<u8>>>, deadline: Instant) -> Result<Vec<u8>> {
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| Failure::ChildOutput)?
        .map_err(|_| Failure::ChildOutput)
}

pub(super) fn verify_native_executable(path: &Path) -> Result<()> {
    runner::verify_native_executable(path).map_err(|_| Failure::CommandDenied)
}

#[cfg(test)]
mod environment_tests {
    use super::*;

    #[test]
    fn child_path_keeps_only_existing_absolute_directories_outside_seat_code() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let worktree = temp.path().join("worktree");
        let host_tool = temp.path().join("host-tool");
        let relative = Path::new("relative-tools");
        for dir in [&project, &worktree, &host_tool] {
            std::fs::create_dir(dir).unwrap();
        }
        let (project, worktree, host_tool) = (
            project.canonicalize().unwrap(),
            worktree.canonicalize().unwrap(),
            host_tool.canonicalize().unwrap(),
        );
        let input = std::env::join_paths([relative, &project, &host_tool, &worktree]).unwrap();
        let clean = trusted_path(&input, &project, &worktree).unwrap();
        assert_eq!(
            std::env::split_paths(&clean).collect::<Vec<_>>(),
            [host_tool]
        );
        let input = std::env::join_paths([relative, &project, &worktree]).unwrap();
        assert!(trusted_path(&input, &project, &worktree).is_none());
    }

    #[test]
    fn child_environment_revalidates_snapshot_names_and_reserves_loader_controls() {
        let snapshot = HostEnvironment(BTreeMap::from([
            ("SYSTEMROOT".into(), "system-fixture".into()),
            ("UNRELATED_SECRET".into(), "private-fixture".into()),
            ("LD_AUDIT".into(), "private-fixture".into()),
            ("HIVE_AGENT_TOKEN".into(), "private-fixture".into()),
        ]));
        assert_eq!(
            snapshot.iter().collect::<Vec<_>>(),
            [("SYSTEMROOT", OsStr::new("system-fixture"))]
        );
        for name in [
            "SystemRoot",
            "Path",
            "Temp",
            "LD_AUDIT",
            "Node_Options",
            "HIVE_AGENT_TOKEN",
        ] {
            assert!(reserved_env(name), "{name}");
        }
        assert!(!reserved_env("HIVE_FIXTURE_TOKEN"));
    }
}
