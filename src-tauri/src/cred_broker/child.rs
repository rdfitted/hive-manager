use super::stream::Patterns;
use super::{Failure, Result};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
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

pub(super) fn reserved_env(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.starts_with("HIVE_")
        && matches!(
            name.as_str(),
            "HIVE_AGENT_TOKEN"
                | "HIVE_AGENT_ID"
                | "HIVE_SESSION_ID"
                | "HIVE_ROLE"
                | "HIVE_TOOL_GUARD"
        )
        || matches!(
            name.as_str(),
            "PATH"
                | "PATHEXT"
                | "SYSTEMROOT"
                | "COMSPEC"
                | "WINDIR"
                | "HOME"
                | "USERPROFILE"
                | "LD_PRELOAD"
                | "LD_LIBRARY_PATH"
        )
        || name.starts_with("DYLD_")
}

#[cfg(unix)]
pub(super) fn run(
    executable: &Path,
    cwd: &Path,
    args: &[OsString],
    env: &str,
    secret: &str,
    patterns: Patterns,
) -> Result<Output> {
    let mut command = std::process::Command::new(executable);
    crate::process::hide_std_console_window(&mut command);
    use std::os::unix::process::CommandExt as _;
    command.process_group(0);
    let mut child = command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env(env, secret)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| Failure::ChildStart)?;
    let tree = match crate::transport::process::ProcessTree::attach(&child) {
        Ok(tree) => tree,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Failure::ChildStart);
        }
    };
    let stdout = child.stdout.take().ok_or(Failure::ChildOutput)?;
    let stderr = child.stderr.take().ok_or(Failure::ChildOutput)?;
    let result = collect(stdout, stderr, patterns, |deadline| {
        wait(&mut child, &tree, deadline)
    });
    if result.is_err() {
        let _ = crate::transport::process::stop_child(&mut child, Some(&tree));
    }
    result
}

#[cfg(windows)]
pub(super) fn run(
    executable: &Path,
    cwd: &Path,
    args: &[OsString],
    env: &str,
    secret: &str,
    patterns: Patterns,
) -> Result<Output> {
    let (child, stdout, stderr) =
        windows::spawn(executable, cwd, args, env, secret).map_err(|_| Failure::ChildStart)?;
    collect(stdout, stderr, patterns, |deadline| child.wait(deadline))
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
