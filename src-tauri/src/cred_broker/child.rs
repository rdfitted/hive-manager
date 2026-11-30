use super::stream::Patterns;
use super::{Failure, Result};
#[cfg(unix)]
use crate::transport::process::ProcessTree;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
#[cfg(windows)]
use std::fs::File;
use std::io::Read;
use std::path::Path;
#[cfg(unix)]
use std::process::{Child, Stdio};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

const RUN_LIMIT: Duration = Duration::from_secs(120);

#[cfg(windows)]
#[path = "child_windows.rs"]
mod windows;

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

#[cfg(unix)]
pub(super) struct Running {
    child: Child,
    tree: ProcessTree,
}

#[cfg(windows)]
pub(super) struct Running {
    child: windows::Child,
    stdout: File,
    stderr: File,
}

#[cfg(unix)]
pub(super) fn start(
    executable: &Path,
    cwd: &Path,
    args: &[OsString],
    host: &HostEnvironment,
    env: &str,
    secret: &str,
) -> Result<Running> {
    let mut command = std::process::Command::new(executable);
    crate::process::hide_std_console_window(&mut command);
    use std::os::unix::process::CommandExt as _;
    command.process_group(0);
    let mut child = command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(host.iter())
        .env(env, secret)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| Failure::ChildStart)?;
    let tree = match ProcessTree::attach(&child) {
        Ok(tree) => tree,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Failure::ChildStart);
        }
    };
    Ok(Running { child, tree })
}

#[cfg(windows)]
pub(super) fn start(
    executable: &Path,
    cwd: &Path,
    args: &[OsString],
    host: &HostEnvironment,
    env: &str,
    secret: &str,
) -> Result<Running> {
    let (child, stdout, stderr) = windows::spawn(executable, cwd, args, host, env, secret)
        .map_err(|_| Failure::ChildStart)?;
    Ok(Running {
        child,
        stdout,
        stderr,
    })
}

impl Running {
    #[cfg(unix)]
    pub(super) fn finish(mut self, patterns: Patterns) -> Result<Output> {
        let result = (|| {
            let stdout = self.child.stdout.take().ok_or(Failure::ChildOutput)?;
            let stderr = self.child.stderr.take().ok_or(Failure::ChildOutput)?;
            collect(stdout, stderr, patterns, |deadline| {
                wait(&mut self.child, &self.tree, deadline)
            })
        })();
        if result.is_err() {
            let _ = crate::transport::process::stop_child(&mut self.child, Some(&self.tree));
        }
        result
    }

    #[cfg(windows)]
    pub(super) fn finish(self, patterns: Patterns) -> Result<Output> {
        let result = collect(self.stdout, self.stderr, patterns, |deadline| {
            self.child.wait(deadline)
        });
        if result.is_err() {
            self.child.stop();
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

#[cfg(unix)]
fn wait(
    child: &mut Child,
    tree: &crate::transport::process::ProcessTree,
    deadline: Instant,
) -> Result<i32> {
    loop {
        if crate::transport::process::child_has_exited(child).map_err(|_| Failure::ChildOutput)? {
            crate::transport::process::stop_child(child, Some(tree))
                .map_err(|_| Failure::ChildOutput)?;
            return child
                .wait()
                .map(|status| status.code().unwrap_or(1))
                .map_err(|_| Failure::ChildOutput);
        }
        if Instant::now() >= deadline {
            return Err(Failure::ChildTimeout);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

// With CREATE_NO_WINDOW, a native console-subsystem PE has no visible console.
// Reject GUI binaries and script shims at the broker's process boundary.
#[cfg(windows)]
pub(super) fn verify_native_executable(path: &Path) -> Result<()> {
    use std::io::{Seek as _, SeekFrom};
    let denied = |_| Failure::CommandDenied;
    let mut file = std::fs::File::open(path).map_err(denied)?;
    let mut dos = [0u8; 64];
    file.read_exact(&mut dos).map_err(denied)?;
    if &dos[..2] != b"MZ" {
        return Err(Failure::CommandDenied);
    }
    let offset = u32::from_le_bytes([dos[60], dos[61], dos[62], dos[63]]);
    file.seek(SeekFrom::Start(u64::from(offset)))
        .map_err(denied)?;
    let mut pe = [0u8; 94];
    file.read_exact(&mut pe).map_err(denied)?;
    if &pe[..4] != b"PE\0\0"
        || u16::from_le_bytes([pe[20], pe[21]]) < 70
        || !matches!(u16::from_le_bytes([pe[24], pe[25]]), 0x10b | 0x20b)
        || u16::from_le_bytes([pe[92], pe[93]]) != 3
    {
        return Err(Failure::CommandDenied);
    }
    Ok(())
}

#[cfg(not(windows))]
pub(super) fn verify_native_executable(path: &Path) -> Result<()> {
    // A shebang can dispatch through an unpinned interpreter.
    let mut magic = [0u8; 4];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut magic))
        .map_err(|_| Failure::CommandDenied)?;
    match magic {
        [0x7f, b'E', b'L', b'F'] | [0xcf, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe] => Ok(()),
        _ => Err(Failure::CommandDenied),
    }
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
