//! A bounded JSONL client. No home inspection or token handling in Hive.
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

pub const PINNED_VERSION: &str = "0.166.0";
pub const PINNED_SCHEMA_SHA256: &str =
    "5ea4928c2186a75de0ca9f7cc66f682a348f24fdda35d901e24298f87c350620";
pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_RPC_BYTES: u64 = 4 * 1024 * 1024;
type Reply = Result<Value, String>;

pub(crate) fn remove_parent_and_billing_env(
    command: &mut Command,
    inherited: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) {
    for (name, _) in inherited {
        let key = name.to_string_lossy();
        if crate::adapters::wsl::is_parent_session_env(&key)
            || key.eq_ignore_ascii_case("OPENAI_API_KEY")
            || key.eq_ignore_ascii_case("CODEX_API_KEY")
        {
            command.env_remove(name);
        }
    }
    // Also remove exact names when an inherited snapshot was supplied by a test.
    command
        .env_remove("OPENAI_API_KEY")
        .env_remove("CODEX_API_KEY");
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedCommand {
    pub executable: PathBuf,
    pub refreshed_path: Option<std::ffi::OsString>,
}

#[cfg(windows)]
fn find_codex_in_roots(command: &str, roots: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    for root in roots {
        let native = root.join("node_modules/@openai/codex/node_modules/@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc/bin/codex.exe");
        if native.is_file() {
            return Some(native);
        }
        let native = root.join(command).with_extension("exe");
        if native.is_file() {
            return Some(native);
        }
        let shim = root.join(command).with_extension("cmd");
        if shim.is_file() {
            return Some(shim);
        }
    }
    None
}

#[cfg(windows)]
fn resolve_command_with_refresher<F>(
    command: &str,
    process_path: Option<&std::ffi::OsStr>,
    pathext: Option<&std::ffi::OsStr>,
    refresh_path: F,
) -> ResolvedCommand
where
    F: FnOnce() -> Option<std::ffi::OsString>,
{
    let given = PathBuf::from(command);
    let is_codex = Path::new(command)
        .file_stem()
        .is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case("codex"));
    if is_codex {
        if given.is_absolute() {
            let roots = given.parent().into_iter().map(Path::to_path_buf);
            let executable = find_codex_in_roots(command, roots).unwrap_or(given);
            return ResolvedCommand {
                executable,
                refreshed_path: None,
            };
        }
        let current_path = process_path.unwrap_or_else(|| std::ffi::OsStr::new(""));
        if let Some(found) = find_codex_in_roots(command, std::env::split_paths(current_path)) {
            return ResolvedCommand {
                executable: found,
                refreshed_path: None,
            };
        }
        if let Some(found) =
            crate::cli::health::resolve_executable_in_path(command, current_path, pathext)
        {
            return ResolvedCommand {
                executable: found,
                refreshed_path: None,
            };
        }
        if let Some(raw_refreshed) = refresh_path() {
            if let Some(refreshed) =
                crate::cli::health::sanitize_windows_refreshed_path(raw_refreshed.as_os_str())
            {
                if refreshed != current_path {
                    if let Some(found) =
                        find_codex_in_roots(command, std::env::split_paths(&refreshed)).or_else(
                            || {
                                crate::cli::health::resolve_from_refreshed_path_in(
                                    command,
                                    current_path,
                                    Some(refreshed.as_os_str()),
                                    pathext,
                                )
                            },
                        )
                    {
                        let child_path =
                            crate::cli::health::merge_windows_paths(&refreshed, current_path);
                        return ResolvedCommand {
                            executable: found,
                            refreshed_path: Some(child_path),
                        };
                    }
                }
            }
        }
        return ResolvedCommand {
            executable: given,
            refreshed_path: None,
        };
    }

    if let Some(resolved) = crate::cli::health::resolve_windows_spawn_on_miss(
        command,
        process_path,
        pathext,
        refresh_path,
    ) {
        return ResolvedCommand {
            executable: resolved.executable,
            refreshed_path: Some(resolved.child_path),
        };
    }

    ResolvedCommand {
        executable: given,
        refreshed_path: None,
    }
}

pub(crate) fn resolve_command_for_spawn(command: &str) -> ResolvedCommand {
    #[cfg(windows)]
    {
        let process_path = std::env::var_os("PATH");
        let pathext = std::env::var_os("PATHEXT");
        resolve_command_with_refresher(
            command,
            process_path.as_deref(),
            pathext.as_deref(),
            crate::cli::health::refreshed_windows_path_blocking,
        )
    }
    #[cfg(not(windows))]
    {
        ResolvedCommand {
            executable: PathBuf::from(command),
            refreshed_path: None,
        }
    }
}

/// Resolve an npm shim without a shell when its native package is available.
/// Custom .cmd commands still work through std::process, and are tree-killed.
pub(crate) fn resolve_executable(command: &str) -> PathBuf {
    resolve_command_for_spawn(command).executable
}

pub(crate) struct RpcClient {
    child: Mutex<Option<Child>>,
    tree: Mutex<Option<crate::transport::process::ProcessTree>>,
    stdin: Mutex<Option<mpsc::SyncSender<Vec<u8>>>>,
    pending: Mutex<HashMap<u64, mpsc::SyncSender<Reply>>>,
    next: AtomicU64,
    pub alive: AtomicBool,
    cancelled: AtomicBool,
}

impl super::CodexTransport {
    pub(crate) fn telemetry_tree(&self) -> crate::telemetry::SeatTree {
        let client = Arc::downgrade(&self.core.client);
        crate::telemetry::SeatTree::new(move || {
            let client = client.upgrade()?;
            let query = client.tree.try_lock()?.as_ref()?.working_set_observer()?;
            query.working_set_bytes()
        })
    }
}

impl RpcClient {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            child: Mutex::new(None),
            tree: Mutex::new(None),
            stdin: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            alive: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
        })
    }
    pub fn spawn(
        self: &Arc<Self>,
        command: &str,
        args: &[String],
        cwd: &Path,
        env: &[(String, String)],
        removed_env: &[String],
        on_message: Arc<dyn Fn(Value) + Send + Sync>,
    ) -> Result<(), String> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err("Startup cancelled".into());
        }
        let resolved = resolve_command_for_spawn(command);
        let mut cmd = Command::new(resolved.executable);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let inherited: Vec<_> = std::env::vars_os().collect();
        for (name, _) in &inherited {
            if name
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("HIVE_")
            {
                cmd.env_remove(name);
            }
        }
        remove_parent_and_billing_env(&mut cmd, inherited);
        if let Some(refreshed_path) = resolved.refreshed_path {
            cmd.env("PATH", refreshed_path);
        }
        cmd.envs(env.iter().map(|(k, v)| (k, v)));
        remove_parent_and_billing_env(&mut cmd, env.iter().map(|(k, v)| (k.into(), v.into())));
        for name in removed_env {
            cmd.env_remove(name);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000 | 0x0000_0004);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        // Hold the process slot across spawn so stop cannot miss a newly created child.
        let mut slot = self.child.lock();
        if self.cancelled.load(Ordering::Acquire) {
            return Err("Startup cancelled".into());
        }
        let mut child = cmd.spawn().map_err(|e| {
            format!("Cannot start Codex app-server: {e}. Select PTY in launch settings.")
        })?;
        match crate::transport::process::ProcessTree::attach(&child) {
            Ok(tree) => *self.tree.lock() = Some(tree),
            Err(error) => {
                // Root is still suspended, so no descendant exists. Reap it
                // directly instead of depending on a second taskkill process.
                if let Err(cleanup) = child.kill().and_then(|_| child.wait().map(|_| ())) {
                    *slot = Some(child);
                    return Err(format!("{error}; suspended-root cleanup failed: {cleanup}"));
                }
                return Err(error);
            }
        }
        let stdout = child.stdout.take().ok_or("Codex stdout unavailable")?;
        let stderr = child.stderr.take().ok_or("Codex stderr unavailable")?;
        let mut pipe = child.stdin.take().ok_or("Codex stdin unavailable")?;
        let (writer_tx, writer_rx) = mpsc::sync_channel::<Vec<u8>>(16);
        *self.stdin.lock() = Some(writer_tx);
        *slot = Some(child);
        self.alive.store(true, Ordering::Release);
        drop(slot);
        let monitor = self.clone();
        std::thread::Builder::new()
            .name("codex-liveness".into())
            .spawn(move || {
                while monitor.alive.load(Ordering::Acquire) {
                    let exited = monitor
                        .child
                        .lock()
                        .as_mut()
                        .is_none_or(|child| crate::transport::process::child_has_exited(child).unwrap_or(false));
                    if exited {
                        monitor.alive.store(false, Ordering::Release);
                        monitor.fail_pending("Codex app-server exited");
                        if let Some(tree) = monitor.tree.lock().as_ref() {
                            let _ = tree.terminate();
                        }
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
            .map_err(|e| e.to_string())?;
        let writer_client = self.clone();
        std::thread::Builder::new()
            .name("codex-writer".into())
            .spawn(move || {
                for bytes in writer_rx {
                    if pipe.write_all(&bytes).and_then(|_| pipe.flush()).is_err() {
                        writer_client.alive.store(false, Ordering::Release);
                        writer_client.fail_pending("Codex input closed");
                        let _ = writer_client.stop();
                        break;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        std::thread::Builder::new()
            .name("codex-stderr".into())
            .spawn(move || {
                // Drain without retaining possibly sensitive stderr or unbounded lines.
                let _ = std::io::copy(&mut BufReader::new(stderr), &mut std::io::sink());
            })
            .map_err(|e| e.to_string())?;
        let client = self.clone();
        std::thread::Builder::new().name("codex-jsonl".into()).spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut bytes = Vec::new();
                let read = reader.by_ref().take(MAX_RPC_BYTES + 1).read_until(b'\n', &mut bytes);
                match read {
                    Ok(0) | Err(_) => break,
                    _ if bytes.len() as u64 > MAX_RPC_BYTES => break,
                    _ => {}
                }
                let Ok(message) = serde_json::from_slice::<Value>(&bytes) else { break; };
                if message.get("method").is_some() { on_message(message); }
                else if let Some(id) = message.get("id").and_then(Value::as_u64) {
                    if let Some(tx) = client.pending.lock().remove(&id) {
                        let reply = if message.get("error").is_some() { Err("Codex rejected the protocol request; inspect the raw event log or select PTY.".into()) }
                            else { message.get("result").cloned().ok_or_else(|| "Missing Codex response result".into()) };
                        let _ = tx.send(reply);
                    }
                }
            }
            client.alive.store(false, Ordering::Release);
            client.fail_pending("Codex app-server exited or sent invalid/oversized JSON. Select PTY to retry.");
            let _=client.stop();
        }).map_err(|e| e.to_string())?;
        Ok(())
    }
    fn fail_pending(&self, reason: &str) {
        for (_, tx) in self.pending.lock().drain() {
            let _ = tx.send(Err(reason.into()));
        }
    }
    pub fn write(&self, value: Value) -> Result<(), String> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err("Codex transport stopped".into());
        }
        let stdin = self.stdin.lock();
        let pipe = stdin.as_ref().ok_or("Codex transport has no stdin")?;
        let mut bytes = serde_json::to_vec(&value).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        pipe.try_send(bytes)
            .map_err(|_| "Codex input is blocked or closed; retry with PTY".into())
    }
    pub fn request(&self, method: &str, params: Value, deadline: Instant) -> Reply {
        if !self.alive.load(Ordering::Acquire) {
            return Err("Codex app-server is not alive".into());
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        self.pending.lock().insert(id, tx);
        if let Err(e) = self.write(json!({"id":id,"method":method,"params":params})) {
            self.pending.lock().remove(&id);
            return Err(e);
        }
        let result = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|_| Err(format!("Codex {method} exceeded its deadline. Select PTY in launch settings and retry.")));
        self.pending.lock().remove(&id);
        result
    }
    pub fn stop(&self) -> Result<(), String> {
        self.stop_with_cleanup(crate::transport::process::stop_child)
    }

    pub(super) fn stop_with_cleanup(&self, cleanup: impl FnOnce(&mut Child, Option<&crate::transport::process::ProcessTree>) -> Result<(), String>) -> Result<(), String> {
        self.cancelled.store(true, Ordering::Release);
        self.alive.store(false, Ordering::Release);
        self.fail_pending("Codex transport cancelled");
        let mut slot = self.child.lock();
        if let Some(child) = slot.as_mut() {
            let tree = self.tree.lock();
            cleanup(child, tree.as_ref())?;
            *slot = None;
        }
        self.tree.lock().take();
        self.stdin.lock().take();
        Ok(())
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn codex_resolution_keeps_existing_binary_without_refreshing_and_resolves_miss_from_fake_path() {
        let existing_dir = tempfile::tempdir().unwrap();
        let refreshed_dir = tempfile::tempdir().unwrap();
        let existing_cmd = existing_dir.path().join("codex.cmd");
        let refreshed_exe = refreshed_dir.path().join("codex.exe");
        std::fs::write(&existing_cmd, "@echo off\r\n").unwrap();
        std::fs::write(&refreshed_exe, b"MZ").unwrap();

        let pathext = Some(OsStr::new(".EXE;.CMD"));
        let calls = AtomicUsize::new(0);

        // Already resolvable on process PATH: must keep the process binary and never refresh.
        let hit = resolve_command_with_refresher(
            "codex",
            Some(existing_dir.path().as_os_str()),
            pathext,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                Some(refreshed_dir.path().as_os_str().to_os_string())
            },
        );
        assert_eq!(hit.executable, existing_cmd);
        assert!(hit.refreshed_path.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Missing on process PATH: runs fake PATH source once, resolves binary, and merges PATH.
        let empty_dir = tempfile::tempdir().unwrap();
        let miss = resolve_command_with_refresher(
            "codex",
            Some(empty_dir.path().as_os_str()),
            pathext,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                Some(refreshed_dir.path().as_os_str().to_os_string())
            },
        );
        assert_eq!(miss.executable, refreshed_exe);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let merged = miss.refreshed_path.expect("refreshed PATH should be returned");
        let dirs: Vec<PathBuf> = std::env::split_paths(&merged).collect();
        assert_eq!(dirs.first(), Some(&refreshed_dir.path().to_path_buf()));
        assert!(dirs.contains(&empty_dir.path().to_path_buf()));
    }

    #[test]
    fn codex_resolution_sanitizes_dot_and_unc_entries_before_probing_and_merging() {
        let empty_dir = tempfile::tempdir().unwrap();
        let safe_dir = tempfile::tempdir().unwrap();
        let safe_cmd = safe_dir.path().join("codex.cmd");
        std::fs::write(&safe_cmd, "@echo off\r\n").unwrap();

        let pathext = Some(OsStr::new(".EXE;.CMD"));
        let unsafe_entries = [
            ".",
            "",
            r"relative\bin",
            r"\\server\share\bin",
            r"\\?\UNC\server\share\bin",
        ];
        let unsafe_only = unsafe_entries.join(";");

        let rejected = resolve_command_with_refresher(
            "codex",
            Some(empty_dir.path().as_os_str()),
            pathext,
            || Some(std::ffi::OsString::from(&unsafe_only)),
        );
        assert_eq!(rejected.executable, PathBuf::from("codex"));
        assert!(rejected.refreshed_path.is_none());

        let poisoned = format!("{unsafe_only};{}", safe_dir.path().display());
        let resolved = resolve_command_with_refresher(
            "codex",
            Some(empty_dir.path().as_os_str()),
            pathext,
            || Some(std::ffi::OsString::from(&poisoned)),
        );
        assert_eq!(resolved.executable, safe_cmd);
        let merged = resolved
            .refreshed_path
            .expect("sanitized refreshed PATH should be returned");
        let dirs: Vec<PathBuf> = std::env::split_paths(&merged).collect();
        assert_eq!(
            dirs,
            vec![safe_dir.path().to_path_buf(), empty_dir.path().to_path_buf()]
        );
    }
}
