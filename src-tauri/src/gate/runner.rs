//! Windowless native child execution shared by gates and the credential broker.

use crate::transport::process::ProcessTree;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::path::Path;
#[cfg(unix)]
use std::time::Instant;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::Child;

#[cfg(unix)]
type OutputPipe = std::process::ChildStdout;
#[cfg(unix)]
type ErrorPipe = std::process::ChildStderr;
#[cfg(windows)]
type OutputPipe = std::fs::File;
#[cfg(windows)]
type ErrorPipe = std::fs::File;

#[derive(Debug)]
pub(crate) enum WaitError {
    Deadline,
    Process(io::Error),
}

impl From<io::Error> for WaitError {
    fn from(error: io::Error) -> Self {
        Self::Process(error)
    }
}

impl From<WaitError> for io::Error {
    fn from(error: WaitError) -> Self {
        match error {
            WaitError::Deadline => io::ErrorKind::TimedOut.into(),
            WaitError::Process(error) => error,
        }
    }
}

pub(crate) struct Running {
    pub(crate) child: Child,
    pub(crate) stdout: OutputPipe,
    pub(crate) stderr: ErrorPipe,
}

#[cfg(windows)]
pub(crate) fn spawn<'a>(
    executable: &Path,
    cwd: &Path,
    args: &[OsString],
    vars: impl IntoIterator<Item = (&'a OsStr, &'a OsStr)>,
) -> io::Result<Running> {
    let (child, stdout, stderr) = windows::spawn(executable, cwd, args, vars)?;
    Ok(Running { child, stdout, stderr })
}

#[cfg(unix)]
pub(crate) struct Child {
    process: std::process::Child,
    tree: ProcessTree,
}

#[cfg(unix)]
impl Child {
    #[cfg(test)]
    pub(crate) fn kill_root(&mut self) -> io::Result<()> {
        self.process.kill()
    }

    pub(crate) fn stop(&mut self) {
        let _ = crate::transport::process::stop_child(&mut self.process, Some(&self.tree));
    }

    pub(crate) fn wait(&mut self, deadline: Option<Instant>) -> Result<i32, WaitError> {
        loop {
            if crate::transport::process::child_has_exited(&mut self.process)
                .map_err(io::Error::other)?
            {
                crate::transport::process::stop_child(&mut self.process, Some(&self.tree))
                    .map_err(io::Error::other)?;
                return Ok(self.process.wait()?.code().unwrap_or(1));
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(WaitError::Deadline);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn into_tree(self) -> ProcessTree {
        self.tree
    }
}

#[cfg(unix)]
fn unix_command(executable: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(executable);
    crate::process::hide_std_console_window(&mut command);
    command
}

#[cfg(unix)]
pub(crate) fn spawn<'a>(
    executable: &Path,
    cwd: &Path,
    args: &[OsString],
    vars: impl IntoIterator<Item = (&'a OsStr, &'a OsStr)>,
) -> io::Result<Running> {
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;

    let mut process = unix_command(executable)
        .process_group(0)
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(vars)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let tree = match ProcessTree::attach(&process) {
        Ok(tree) => tree,
        Err(error) => {
            let _ = process.kill();
            let _ = process.wait();
            return Err(io::Error::other(error));
        }
    };
    let stdout = process.stdout.take().expect("stdout was piped");
    let stderr = process.stderr.take().expect("stderr was piped");
    Ok(Running {
        child: Child { process, tree },
        stdout,
        stderr,
    })
}

/// Run with caller-supplied environment and stream both output pipes as raw bytes.
/// The returned tree remains available for sampling after the child exits.
pub fn run_streaming<'a>(
    executable: &Path,
    cwd: &Path,
    args: &[OsString],
    vars: impl IntoIterator<Item = (&'a OsStr, &'a OsStr)>,
    stdout: impl Write + Send,
    stderr: impl Write + Send,
) -> io::Result<(i32, ProcessTree)> {
    verify_native_executable(executable)?;
    let Running {
        mut child,
        stdout: child_out,
        stderr: child_err,
    } = spawn(executable, cwd, args, vars)?;

    std::thread::scope(move |scope| {
        let out = std::thread::Builder::new()
            .spawn_scoped(scope, move || copy_and_flush(child_out, stdout))?;
        let err = std::thread::Builder::new()
            .spawn_scoped(scope, move || copy_and_flush(child_err, stderr));
        let err = match err {
            Ok(err) => err,
            Err(error) => {
                child.stop();
                return Err(error);
            }
        };
        let status = match child.wait(None) {
            Ok(status) => status,
            Err(error) => {
                child.stop();
                return Err(error.into());
            }
        };
        out.join()
            .map_err(|_| io::Error::other("stdout relay panicked"))??;
        err.join().map_err(|_| io::Error::other("stderr relay panicked"))??;
        Ok((status, child.into_tree()))
    })
}

fn copy_and_flush(mut reader: impl Read, mut writer: impl Write) -> io::Result<()> {
    let mut buffer = [0; 16 * 1024];
    loop {
        let count = match reader.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            return Ok(());
        }
        writer.write_all(&buffer[..count])?;
        writer.flush()?;
    }
}

// With CREATE_NO_WINDOW, a native console-subsystem PE has no visible console.
// Reject GUI binaries and script shims at the process boundary.
#[cfg(windows)]
pub(crate) fn verify_native_executable(path: &Path) -> io::Result<()> {
    use std::io::{Seek as _, SeekFrom};

    let mut file = std::fs::File::open(path)?;
    let mut dos = [0u8; 64];
    file.read_exact(&mut dos)?;
    if &dos[..2] != b"MZ" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let offset = u32::from_le_bytes([dos[60], dos[61], dos[62], dos[63]]);
    file.seek(SeekFrom::Start(u64::from(offset)))?;
    let mut pe = [0u8; 94];
    file.read_exact(&mut pe)?;
    if &pe[..4] != b"PE\0\0"
        || u16::from_le_bytes([pe[20], pe[21]]) < 70
        || !matches!(u16::from_le_bytes([pe[24], pe[25]]), 0x10b | 0x20b)
        || u16::from_le_bytes([pe[92], pe[93]]) != 3
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn verify_native_executable(path: &Path) -> io::Result<()> {
    // A shebang can dispatch through an unpinned interpreter.
    let mut magic = [0u8; 4];
    std::fs::File::open(path)?.read_exact(&mut magic)?;
    match magic {
        [0x7f, b'E', b'L', b'F'] | [0xcf, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe] => Ok(()),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

#[cfg(test)]
mod tests;
