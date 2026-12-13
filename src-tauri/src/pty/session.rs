use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
#[cfg(windows)]
use std::thread;
use std::time::{Duration, Instant};
use parking_lot::Mutex;
use thiserror::Error;

use crate::adapters::{PtySubmitPolicy, PtySubmitResult};

use super::output_ring::{OutputRing, OutputSnapshot, RECENT_OUTPUT_VIEW_BYTES};

#[cfg(all(test, windows))]
pub(super) static WINDOWS_TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(all(test, windows))]
static PRE_ASSIGNMENT_HOOK: Mutex<Option<Box<dyn FnOnce(Option<std::os::windows::io::RawHandle>) + Send>>> = Mutex::new(None);

#[cfg(all(test, windows))]
pub(super) fn run_pre_assignment_hook(thread: Option<std::os::windows::io::RawHandle>) {
    let hook = PRE_ASSIGNMENT_HOOK.lock().take();
    if let Some(hook) = hook { hook(thread); }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AgentRole {
    MasterPlanner,  // Initial planning agent that generates plan.md
    Queen,
    Planner { index: u8 },
    Worker { index: u8, parent: Option<String> },
    Fusion { variant: String },
    Judge { session_id: String },
    Evaluator,
    QaWorker { index: u8, parent: Option<String> },
    /// Remediation authority — a peer to the Queen and Evaluator. Receives the QA
    /// team's findings and spawns its own fix team (regular `Worker`s parented to
    /// the Prince) to resolve them before the Queen pushes the PR.
    Prince,
    /// Operator-owned shell that is scoped to a session but is not a managed agent.
    ScratchShell,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum AgentStatus {
    Starting,
    Running,
    Idle,
    WaitingForInput(String),
    Completed,
    Error(String),
}

/// Worker role configuration
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RoleDefinitionRef {
    pub id: String,
    pub version: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkerRole {
    pub role_type: String,          // "backend", "frontend", "coherence", "simplify", or custom
    pub label: String,              // Display name
    pub default_cli: String,        // Default CLI for this role
    pub prompt_template: Option<String>, // Path to template or inline prompt
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_definition: Option<RoleDefinitionRef>,
}

impl WorkerRole {
    pub fn new(role_type: &str, label: &str, default_cli: &str) -> Self {
        Self {
            role_type: role_type.to_string(),
            label: label.to_string(),
            default_cli: default_cli.to_string(),
            prompt_template: None,
            resolved_definition: None,
        }
    }
}

impl Default for WorkerRole {
    fn default() -> Self {
        Self::new("general", "General", "claude")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentConfig {
    #[serde(default = "default_cli")]
    pub cli: String,              // "claude", "codex", "cursor", "antigravity"
    pub model: Option<String>,    // "opus", "gpt-6.2-sol", "gpt-6-luna", etc.
    #[serde(default)]
    pub flags: Vec<String>,       // Additional CLI flags
    pub label: Option<String>,    // Display name
    #[serde(default)]
    pub name: Option<String>,     // Stable agent name
    #[serde(default)]
    pub description: Option<String>, // One-line task summary
    pub role: Option<WorkerRole>, // Worker role assignment
    pub initial_prompt: Option<String>, // Prompt to inject on spawn
}

fn default_cli() -> String {
    "claude".to_string()
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            cli: "claude".to_string(),
            model: None,
            flags: vec![],
            label: None,
            name: None,
            description: None,
            role: None,
            initial_prompt: None,
        }
    }
}

#[derive(Debug, Error)]
pub enum PtyError {
    #[error("hive_frozen: review the tripwire in Hive Manager")]
    HiveFrozen,
    #[error("Failed to create PTY: {0}")]
    CreateError(String),
    #[error("Failed to spawn command: {0}")]
    SpawnError(String),
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),
    #[error("PTY session not found: {0}")]
    NotFound(String),
}

// Wrapper to make the reader/writer Send
pub(crate) struct SendReader(Box<dyn Read + Send>);
pub(crate) struct SendWriter(Box<dyn Write + Send>);

unsafe impl Send for SendReader {}
unsafe impl Sync for SendReader {}
unsafe impl Send for SendWriter {}
unsafe impl Sync for SendWriter {}

// Wrapper to keep the master PTY alive and allow resize
pub(crate) struct MasterPtyHandle(Box<dyn portable_pty::MasterPty + Send>);
unsafe impl Send for MasterPtyHandle {}
unsafe impl Sync for MasterPtyHandle {}

/// Resources from a failed constructor. The manager declares this before its
/// lifecycle guard, so even an early return releases that guard before closure.
pub(crate) struct ConstructionCleanup {
    #[cfg(test)]
    pub(crate) before_release: Option<Box<dyn FnOnce() + Send>>,
    pair: Option<portable_pty::PtyPair>,
    reader: Option<Box<dyn Read + Send>>,
    writer: Option<Box<dyn Write + Send>>,
    child: Option<Box<dyn portable_pty::Child + Send + Sync>>,
    #[cfg(windows)]
    process_tree: Option<Arc<crate::transport::process::ProcessTree>>,
}

impl Drop for ConstructionCleanup {
    fn drop(&mut self) {
        #[cfg(test)]
        if let Some(before_release) = self.before_release.take() { before_release(); }
        if let Some(mut child) = self.child.take() {
            #[cfg(windows)]
            if let Some(job) = &self.process_tree { let _ = job.terminate(); }
            #[cfg(windows)]
            if let Some(pid) = child.process_id() {
                if let Some(handle) = child.as_raw_handle() {
                    let tree = crate::transport::process::CapturedTree::capture(pid, handle).ok();
                    let _ = kill_windows_tree(pid, tree.as_ref(), Instant::now() + crate::transport::process::STOP_BUDGET);
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        // ClosePseudoConsole can wait for output. Its drain must already be
        // running, including on a constructor that never published a session.
        #[cfg(windows)]
        let drain = self.reader.take().map(|mut reader| thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        }));
        #[cfg(not(windows))]
        drop(self.reader.take());
        drop(self.writer.take());
        if let Some(pair) = self.pair.take() {
            // Both ends share the console; the last owner must go only after
            // the independent reader is ready to drain.
            drop(pair.slave);
            drop(pair.master);
        }
        #[cfg(windows)]
        if let Some(drain) = drain { let _ = drain.join(); }
    }
}

fn into_io_error<E: std::fmt::Display>(error: E) -> PtyError {
    PtyError::IoError(std::io::Error::other(error.to_string()))
}

#[cfg(windows)]
fn kill_windows_tree(pid: u32, tree: Option<&crate::transport::process::CapturedTree>, deadline: Instant) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let helper = Command::new("taskkill")
        .arg("/PID")
        .arg(pid.to_string())
        .args(["/T", "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Some(tree) = tree { let _ = tree.terminate(); }
    finish_windows_tree_stop(helper, tree, deadline, |helper| helper.try_wait())
}

#[cfg(windows)]
fn finish_windows_tree_stop(
    mut helper: std::io::Result<std::process::Child>,
    tree: Option<&crate::transport::process::CapturedTree>,
    deadline: Instant,
    mut probe_helper: impl FnMut(&mut std::process::Child) -> std::io::Result<Option<std::process::ExitStatus>>,
) -> std::io::Result<()> {
    let termination = helper.as_ref().map(|_| ()).map_err(|error| error.to_string());
    let result = match tree {
        Some(tree) => crate::transport::process::wait_for_exit_until(termination, deadline, || tree.is_empty()),
        None => {
            // No capture means verification will fail, but the best-effort
            // helper still gets the remaining bounded cleanup opportunity.
            let opportunity = match helper.as_mut() {
                Ok(helper) => crate::transport::process::wait_for_exit_until(Ok(()), deadline,
                    || probe_helper(helper).map(|status| status.is_some()).map_err(|error| error.to_string())),
                Err(error) => Err(error.to_string()),
            };
            Err(format!("Cannot verify captured PTY tree{}", opportunity.err().map(|error| format!(": {error}")).unwrap_or_default()))
        }
    };
    // The helper is ours, not an exit signal for the target. Stop/reap it even
    // when it stalls after the captured exact tree has already become empty.
    if let Ok(ref mut helper) = helper {
        if !matches!(probe_helper(helper), Ok(Some(_))) { let _ = helper.kill(); }
        let _ = helper.wait();
    }
    result.map(|_| ()).map_err(std::io::Error::other)
}

impl MasterPtyHandle {
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), PtyError> {
        use portable_pty::PtySize;
        self.0
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(into_io_error)
    }
}

/// Maximum chunk size for PTY writes (16KB) - respects Windows pipe buffer limits
const CHUNK_SIZE: usize = 16 * 1024;

// BEGIN SHARED SUBMIT GAP OVERRIDE POLICY
const SUBMIT_GAP_ENV: &str = "HIVE_PTY_SUBMIT_GAP_MS";
/// Safety ceiling for the operator override, not a submit-gap default.
///
/// Five minutes bounds how long `submit` can hold the per-session writer mutex while preserving
/// the known successful 65-second observation for the future U1 sweep.
const MAX_PTY_SUBMIT_GAP_OVERRIDE_MS: u64 = 300_000;
static RUNTIME_SUBMIT_GAP: OnceLock<Option<Duration>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubmitGapOverride {
    Unset,
    Valid(Duration),
    Invalid(SubmitGapInvalidReason),
    OverLimit { requested_ms: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubmitGapInvalidReason {
    NonUnicode,
    NotUnsignedInteger,
    Overflow,
}

fn parse_submit_gap_override(value: Option<&std::ffi::OsStr>) -> SubmitGapOverride {
    let Some(value) = value else {
        return SubmitGapOverride::Unset;
    };
    let Some(milliseconds) = value.to_str() else {
        return SubmitGapOverride::Invalid(SubmitGapInvalidReason::NonUnicode);
    };

    match milliseconds.trim().parse::<u64>() {
        Ok(requested_ms) if requested_ms <= MAX_PTY_SUBMIT_GAP_OVERRIDE_MS => {
            SubmitGapOverride::Valid(Duration::from_millis(requested_ms))
        }
        Ok(requested_ms) => SubmitGapOverride::OverLimit { requested_ms },
        Err(error)
            if matches!(
                error.kind(),
                &std::num::IntErrorKind::PosOverflow | &std::num::IntErrorKind::NegOverflow
            ) =>
        {
            SubmitGapOverride::Invalid(SubmitGapInvalidReason::Overflow)
        }
        Err(_) => SubmitGapOverride::Invalid(SubmitGapInvalidReason::NotUnsignedInteger),
    }
}

fn cached_submit_gap_override<F>(
    cache: &OnceLock<Option<Duration>>,
    value: Option<&std::ffi::OsStr>,
    warn: F,
) -> Option<Duration>
where
    F: FnOnce(SubmitGapOverride),
{
    *cache.get_or_init(|| match parse_submit_gap_override(value) {
        SubmitGapOverride::Unset => None,
        SubmitGapOverride::Valid(duration) => Some(duration),
        rejected @ (SubmitGapOverride::Invalid(_) | SubmitGapOverride::OverLimit { .. }) => {
            warn(rejected);
            None
        }
    })
}

fn warn_rejected_submit_gap_override(override_value: SubmitGapOverride) {
    match override_value {
        SubmitGapOverride::Invalid(reason) => tracing::warn!(
            ?reason,
            "Ignoring invalid {SUBMIT_GAP_ENV} override; using the adapter default"
        ),
        SubmitGapOverride::OverLimit { requested_ms } => tracing::warn!(
            requested_ms,
            safety_ceiling_ms = MAX_PTY_SUBMIT_GAP_OVERRIDE_MS,
            "Rejecting over-limit {SUBMIT_GAP_ENV} override; using the adapter default"
        ),
        SubmitGapOverride::Unset | SubmitGapOverride::Valid(_) => {}
    }
}

fn resolve_submit_gap(
    policy: PtySubmitPolicy,
    override_gap: Option<Duration>,
) -> Duration {
    override_gap.unwrap_or(policy.default_gap)
}

const CODEX_SUBMIT_GAP_BASE: Duration = Duration::from_millis(150);

fn resolve_payload_submit_gap(
    policy: PtySubmitPolicy,
    override_gap: Option<Duration>,
    payload_len: usize,
) -> Duration {
    if let Some(gap) = override_gap {
        return gap;
    }
    if policy.adapter == Some("codex") {
        crate::adapters::CodexAdapter::codex_scaled_submit_gap(CODEX_SUBMIT_GAP_BASE, payload_len)
    } else {
        resolve_submit_gap(policy, None)
    }
}

fn submit_gap(policy: PtySubmitPolicy, payload_len: usize) -> Duration {
    let override_value = std::env::var_os(SUBMIT_GAP_ENV);
    let override_gap = cached_submit_gap_override(
        &RUNTIME_SUBMIT_GAP,
        override_value.as_deref(),
        warn_rejected_submit_gap_override,
    );
    resolve_payload_submit_gap(policy, override_gap, payload_len)
}
// END SHARED SUBMIT GAP OVERRIDE POLICY

/// Bracketed paste mode escape sequences
const BRACKETED_PASTE_START: &[u8] = b"\x1b[200~";
const BRACKETED_PASTE_END: &[u8] = b"\x1b[201~";

fn find_subslice(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() || start >= haystack.len() {
        return None;
    }

    haystack[start..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| start + offset)
}

fn sanitize_bracketed_paste(data: &[u8]) -> Cow<'_, [u8]> {
    let Some(mut next_match) = find_subslice(data, BRACKETED_PASTE_END, 0) else {
        return Cow::Borrowed(data);
    };

    let mut sanitized = Vec::with_capacity(data.len());
    let mut cursor = 0;
    loop {
        sanitized.extend_from_slice(&data[cursor..next_match]);
        cursor = next_match + BRACKETED_PASTE_END.len();

        match find_subslice(data, BRACKETED_PASTE_END, cursor) {
            Some(found) => next_match = found,
            None => {
                sanitized.extend_from_slice(&data[cursor..]);
                break;
            }
        }
    }

    Cow::Owned(sanitized)
}

pub struct PtySession {
    pub role: AgentRole,
    pub status: Arc<parking_lot::RwLock<AgentStatus>>,
    submit_policy: PtySubmitPolicy,
    writer: Arc<Mutex<SendWriter>>,
    reader: Arc<Mutex<SendReader>>,
    child: Arc<Mutex<Option<Box<dyn portable_pty::Child + Send + Sync>>>>,
    #[cfg(windows)]
    child_pid: Option<u32>,
    /// Failed stops retain every captured identity, including descendants whose
    /// intermediate parent disappears before the operator retries.
    #[cfg(windows)]
    cleanup_tree: Mutex<Option<crate::transport::process::CapturedTree>>,
    #[cfg(windows)]
    process_tree: Arc<crate::transport::process::ProcessTree>,
    #[cfg(unix)]
    process_tree: crate::transport::process::ProcessTree,
    #[cfg(unix)]
    stop_verified: AtomicBool,
    master: Mutex<Option<Arc<MasterPtyHandle>>>,
    #[cfg(windows)]
    needs_drain: AtomicBool,
    /// Bounded, offset-addressed history of everything the child wrote to the PTY.
    ///
    /// A PTY merges stdout and stderr, and before #207 those bytes were forwarded to the
    /// UI and otherwise discarded — with no app handle (headless HTTP mode, and every
    /// test) no reader thread ran at all, so a CLI that died during startup left no trace
    /// in the process, on disk, or in the DB. Startup verification needs this text to say
    /// *why* a worker failed instead of just that it did. Since #287 the same ring also
    /// serves terminal replay, so a freshly mounted pane can show the agent's screen.
    output_ring: Arc<Mutex<OutputRing>>,
    spawned_at: Instant,
    /// Set before any deliberate kill, so that exit is never read as a crash.
    kill_requested: AtomicBool,
}

// Make PtySession Send + Sync
unsafe impl Send for PtySession {}
unsafe impl Sync for PtySession {}

impl PtySession {
    pub(crate) fn telemetry_tree(self: &Arc<Self>) -> crate::telemetry::SeatTree {
        let session = Arc::downgrade(self);
        crate::telemetry::SeatTree::new(move || {
            session.upgrade()?.process_tree.working_set_bytes()
        })
    }
}

impl PtySession {
    // Only the isolated G49 test child sets this variable. Validate the final
    // executable before openpty (which itself can start a console host), and
    // again immediately before handing the builder to the OS launch boundary.
    #[cfg(all(test, windows))]
    fn guard_g49_fixture_command(cmd: &portable_pty::CommandBuilder) -> Result<(), PtyError> {
        let Some(root) = std::env::var_os("HM_RESUME_PTY_CHILD") else { return Ok(()); };
        let expected = std::path::PathBuf::from(root).join("synthetic-resume-fixture.exe")
            .canonicalize().map_err(|error| PtyError::SpawnError(format!(
                "G49 launch guard refused missing synthetic executable before OS launch: {error}")))?;
        let selected = std::path::Path::new(&cmd.get_argv()[0]);
        if !selected.is_absolute() || selected != expected || selected.canonicalize().ok().as_ref() != Some(&expected) {
            return Err(PtyError::SpawnError(format!(
                "G49 launch guard refused non-fixture executable before OS launch: {selected:?}")));
        }
        Ok(())
    }

    #[cfg(all(test, windows))]
    fn verify_g49_fixture_image(child: &mut Box<dyn portable_pty::Child + Send + Sync>) -> Result<(), PtyError> {
        let Some(root) = std::env::var_os("HM_RESUME_PTY_CHILD") else { return Ok(()); };
        extern "system" {
            fn QueryFullProcessImageNameW(process: *mut std::ffi::c_void, flags: u32, name: *mut u16, size: *mut u32) -> i32;
        }
        let expected = std::path::PathBuf::from(root).join("synthetic-resume-fixture.exe").canonicalize();
        let mut name = vec![0u16; 32768];
        let mut size = name.len() as u32;
        let actual = child.as_raw_handle().and_then(|handle| {
            (unsafe { QueryFullProcessImageNameW(handle, 0, name.as_mut_ptr(), &mut size) } != 0)
                .then(|| std::path::PathBuf::from(String::from_utf16_lossy(&name[..size as usize])))
        }).and_then(|path| path.canonicalize().ok());
        if expected.ok().as_ref().is_none_or(|expected| actual.as_ref() != Some(expected)) {
            // Identity is checked before publishing or otherwise inspecting the
            // process. A mismatch must never leave an unowned child running.
            let _ = child.kill();
            let _ = child.wait();
            return Err(PtyError::SpawnError("G49 launched image is not the synthetic executable".into()));
        }
        Ok(())
    }

    fn write_locked(writer: &mut SendWriter, data: &[u8]) -> Result<(), PtyError> {
        // Write in chunks to respect Windows pipe buffer limits.
        for chunk in data.chunks(CHUNK_SIZE) {
            let result = writer.0.write_all(chunk);
            if let Err(ref e) = result {
                tracing::error!("PTY write_all failed: {}", e);
                return Err(into_io_error(e));
            }
            let flush_result = writer.0.flush();
            if let Err(ref e) = flush_result {
                tracing::error!("PTY flush failed: {}", e);
                return Err(into_io_error(e));
            }
        }

        Ok(())
    }

    #[cfg(test)]
    pub fn new(
        _id: String,
        role: AgentRole,
        command: &str,
        submit_policy: PtySubmitPolicy,
        identity_env: &[(String, String)],
        args: &[&str],
        cwd: Option<&str>,
        cols: u16,
        rows: u16,
        replay_capacity: usize,
    ) -> Result<Self, PtyError> {
        Self::new_deferred(_id, role, command, submit_policy, identity_env, args,
            cwd, cols, rows, replay_capacity, &mut None, &[])
    }

    pub(crate) fn new_deferred(
        _id: String,
        role: AgentRole,
        command: &str,
        submit_policy: PtySubmitPolicy,
        identity_env: &[(String, String)],
        args: &[&str],
        cwd: Option<&str>,
        cols: u16,
        rows: u16,
        replay_capacity: usize,
        cleanup: &mut Option<ConstructionCleanup>,
        removed_env: &[String],
    ) -> Result<Self, PtyError> {
        use portable_pty::{CommandBuilder, PtySize};
        #[cfg(not(windows))]
        use portable_pty::{NativePtySystem, PtySystem};

        #[cfg(all(test, windows))]
        let fixture_command = if let Some(root) = std::env::var_os("HM_RESUME_PTY_CHILD") {
            let root = std::path::PathBuf::from(root);
            // Preserve the semantic provider for argv construction, but bypass
            // PATH and the batch wrapper for this isolated synthetic fixture.
            let selected = std::env::var_os("HM_RESUME_PTY_SELECTED")
                .unwrap_or_else(|| root.join("synthetic-resume-fixture.exe")
                    .canonicalize().unwrap_or_else(|_| root.join("synthetic-resume-fixture.exe")).into_os_string());
            let mut cmd = CommandBuilder::new(selected);
            cmd.arg(command);
            cmd.arg(root.join(format!("{command}-result.json")));
            cmd.args(args);
            Self::guard_g49_fixture_command(&cmd)?;
            Some(cmd)
        } else { None };

        tracing::info!("Creating PTY session: command={} args={:?} cwd={:?}", command, args, cwd);

        let size = PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            };
        #[cfg(windows)]
        let (pty_pair, process_tree) = super::conpty_windows::openpty(size)
            .map_err(|e| PtyError::CreateError(e.to_string()))?;
        #[cfg(not(windows))]
        let pty_pair = NativePtySystem::default().openpty(size)
            .map_err(|e| PtyError::CreateError(e.to_string()))?;
        *cleanup = Some(ConstructionCleanup {
            #[cfg(test)]
            before_release: None,
            pair: Some(pty_pair), reader: None, writer: None, child: None,
            #[cfg(windows)]
            process_tree: Some(process_tree),
        });
        let pending = cleanup.as_mut().expect("construction cleanup owns the PTY");

        // Acquire the drain before any child can produce output. Errors retain
        // the pair in the caller's cleanup guard instead of closing under its lock.
        pending.reader = Some(pending.pair.as_ref().unwrap().master.try_clone_reader().map_err(into_io_error)?);
        pending.writer = Some(pending.pair.as_ref().unwrap().master.take_writer().map_err(into_io_error)?);

        #[cfg(test)]
        let launch_args: Vec<_> = args.iter().copied().filter(|arg| !["--real-pty-fail-after-spawn", "--real-pty-output-before-return"].contains(arg)).collect();
        #[cfg(test)]
        let command_args = launch_args.as_slice();
        #[cfg(not(test))]
        let command_args = args;

        // On Windows, create a batch file to avoid shell quoting issues
        // This is the same pattern used by /hive command
        #[cfg(all(test, windows))]
        let fixture_launch = fixture_command.is_some();
        #[cfg(all(test, windows))]
        let prepared_fixture = fixture_command;
        #[cfg(not(all(test, windows)))]
        let prepared_fixture: Option<CommandBuilder> = None;
        let mut cmd = if let Some(cmd) = prepared_fixture { cmd } else if cfg!(windows) {
            // Create temp batch file with the full command (quoting the resolved
            // absolute executable path on a Windows PATH-refresh hit so cmd.exe
            // cannot prefer a same-named binary in the seat cwd).
            #[cfg(windows)]
            let (batch_content, refreshed_path) = Self::prepare_windows_batch(command, command_args);
            #[cfg(not(windows))]
            let (batch_content, refreshed_path): (String, Option<std::ffi::OsString>) =
                (Self::create_batch_content(command, command_args), None);
            let batch_path = Self::write_temp_batch(&batch_content)?;

            tracing::info!("Created batch file: {} with content:\n{}", batch_path.display(), batch_content);

            let mut cmd = CommandBuilder::new("cmd.exe");
            cmd.args(&["/c", &batch_path.to_string_lossy()]);
            if let Some(child_path) = refreshed_path {
                cmd.env("PATH", child_path);
            }
            cmd
        } else {
            let mut cmd = CommandBuilder::new(command);
            cmd.args(command_args);
            cmd
        };

        crate::adapters::wsl::apply_launch_env(
            &mut cmd,
            command,
            cwd.map(std::path::Path::new),
            identity_env,
            &std::env::vars_os().collect::<Vec<_>>(),
        ).map_err(PtyError::SpawnError)?;
        for name in removed_env {
            cmd.env_remove(name);
        }

        if let Some(dir) = cwd {
            cmd.cwd(dir);
        }

        #[cfg(all(test, windows))]
        if fixture_launch { Self::guard_g49_fixture_command(&cmd)?; }
        let child = pending.pair.as_ref().unwrap()
            .slave
            .spawn_command(cmd)
            .map_err(|e| PtyError::SpawnError(e.to_string()))?;
        pending.child = Some(child);
        #[cfg(all(test, windows))]
        if fixture_launch { Self::verify_g49_fixture_image(pending.child.as_mut().unwrap())?; }
        #[cfg(unix)]
        let process_tree = crate::transport::process::ProcessTree::for_pty(
            pending.child.as_ref().unwrap().process_id()
                .ok_or_else(|| PtyError::CreateError("PTY root has no process-group identity".into()))?
        ).map_err(PtyError::CreateError)?;
        #[cfg(test)]
        if args.contains(&"--real-pty-fail-after-spawn") || args.contains(&"--real-pty-output-before-return") {
            let mut first_output = [0u8; 128];
            pending.reader.as_mut().unwrap().read(&mut first_output).map_err(into_io_error)?;
            if args.contains(&"--real-pty-fail-after-spawn") {
                return Err(PtyError::CreateError("injected failure after real PTY output".into()));
            }
        }

        let mut pending = cleanup.take().unwrap();
        let child = pending.child.take().unwrap();
        #[cfg(windows)]
        let child_pid = child.process_id();
        let reader = pending.reader.take().unwrap();
        let writer = pending.writer.take().unwrap();
        let pty_pair = pending.pair.take().unwrap();
        let master = pty_pair.master;
        drop(pty_pair.slave);

        Ok(Self {
            role,
            status: Arc::new(parking_lot::RwLock::new(AgentStatus::Starting)),
            submit_policy,
            writer: Arc::new(Mutex::new(SendWriter(writer))),
            reader: Arc::new(Mutex::new(SendReader(reader))),
            child: Arc::new(Mutex::new(Some(child))),
            #[cfg(windows)]
            child_pid,
            #[cfg(windows)]
            cleanup_tree: Mutex::new(None),
            #[cfg(windows)]
            process_tree: pending.process_tree.take().unwrap(),
            #[cfg(unix)]
            process_tree,
            #[cfg(unix)]
            stop_verified: AtomicBool::new(false),
            master: Mutex::new(Some(Arc::new(MasterPtyHandle(master)))),
            #[cfg(windows)]
            needs_drain: AtomicBool::new(false),
            output_ring: Arc::new(Mutex::new(OutputRing::new(replay_capacity))),
            spawned_at: Instant::now(),
            kill_requested: AtomicBool::new(false),
        })
    }

    /// Append `bytes` to the output ring, evicting the oldest bytes once the ring is
    /// full. Called by the reader thread for every chunk, whether or not the UI is
    /// attached. Returns the absolute byte offset at which `bytes` starts (#287).
    pub fn record_output(&self, bytes: &[u8]) -> u64 {
        self.output_ring.lock().record(bytes)
    }

    /// The retained tail of the child's output, lossily decoded. Fixed at the legacy
    /// 8 KB view so inject's before/after comparisons are unaffected by ring size.
    pub fn recent_output(&self) -> String {
        self.output_ring.lock().tail_lossy(RECENT_OUTPUT_VIEW_BYTES)
    }

    /// The whole retained history, aligned for a terminal to parse from its first byte.
    pub(crate) fn output_history(&self) -> Arc<Mutex<OutputRing>> {
        Arc::clone(&self.output_ring)
    }

    pub fn snapshot(&self) -> OutputSnapshot {
        self.output_ring.lock().snapshot()
    }

    pub fn write(&self, data: &[u8]) -> Result<(), PtyError> {
        tracing::debug!("PTY write: {} bytes: {:?}", data.len(), String::from_utf8_lossy(data));
        let mut writer = self.writer.lock();
        if data == Self::SUBMIT_KEYSTROKE {
            Self::write_submit_keystroke_locked(&mut writer)?;
        } else {
            Self::write_locked(&mut writer, data)?;
        }

        tracing::debug!("PTY write complete");
        Ok(())
    }

    // BEGIN SHARED SUBMIT KEYSTROKE PRIMITIVE
    const SUBMIT_KEYSTROKE: &'static [u8] = b"\r";

    fn write_submit_keystroke_locked(writer: &mut SendWriter) -> Result<usize, PtyError> {
        Self::write_locked(writer, Self::SUBMIT_KEYSTROKE)?;
        Ok(Self::SUBMIT_KEYSTROKE.len())
    }
    // END SHARED SUBMIT KEYSTROKE PRIMITIVE

    pub(super) fn retry_submit_if<T>(&self, admit: impl FnOnce() -> Option<T>) -> Result<bool, PtyError> {
        let mut writer = self.writer.lock();
        let Some(_admission) = admit() else { return Ok(false) };
        Self::write_submit_keystroke_locked(&mut writer)?;
        Ok(true)
    }

    /// Deliver a payload inside a bracketed-paste envelope, then Enter as a discrete
    /// bare carriage return outside the envelope.
    ///
    /// The envelope is what makes the Enter register: a raw fast byte burst trips TUI
    /// paste-coalescing (codex suppresses Enter for ~120 ms after a burst), which used to
    /// swallow the follow-up `\r` as a literal newline inside the paste (#256). The end
    /// marker tells the composer the paste is over, so the Enter is interpreted as a
    /// keystroke rather than payload. An empty payload writes only the Enter, preserving
    /// the documented bare-Enter flush for content already staged in a composer.
    pub fn submit(&self, data: &[u8]) -> Result<PtySubmitResult, PtyError> {
        let mut writer = self.writer.lock();
        let payload_bytes_written = if data.is_empty() {
            0
        } else {
            Self::write_bracketed_locked(&mut writer, data)?
        };
        // Keep the per-session writer locked so no concurrent write can be
        // interleaved and accidentally submitted by this Enter.
        std::thread::sleep(submit_gap(self.submit_policy, payload_bytes_written));
        let submit_bytes_written = Self::write_submit_keystroke_locked(&mut writer)?;
        Ok(PtySubmitResult {
            payload_bytes_written,
            submit_bytes_written,
        })
    }

    /// Write `data` as one bracketed-paste envelope while the caller already holds the
    /// writer lock. Returns the sanitized payload byte count (framing markers excluded).
    fn write_bracketed_locked(
        writer: &mut SendWriter,
        data: &[u8],
    ) -> Result<usize, PtyError> {
        let sanitized = sanitize_bracketed_paste(data);

        // Send bracketed paste start sequence
        writer.0.write_all(BRACKETED_PASTE_START)
            .map_err(into_io_error)?;
        writer.0.flush()
            .map_err(into_io_error)?;

        // Write data in chunks with flush between each
        for chunk in sanitized.as_ref().chunks(CHUNK_SIZE) {
            writer.0.write_all(chunk)
                .map_err(into_io_error)?;
            writer.0.flush()
                .map_err(into_io_error)?;
        }

        // Send bracketed paste end sequence
        writer.0.write_all(BRACKETED_PASTE_END)
            .map_err(into_io_error)?;
        writer.0.flush()
            .map_err(into_io_error)?;

        Ok(sanitized.as_ref().len())
    }

    /// Write with bracketed paste mode wrapping - used for paste operations
    pub fn write_bracketed(&self, data: &[u8]) -> Result<(), PtyError> {
        tracing::debug!("PTY write_bracketed: {} bytes", data.len());
        let mut writer = self.writer.lock();
        Self::write_bracketed_locked(&mut writer, data)?;
        tracing::debug!("PTY write_bracketed complete");
        Ok(())
    }

    pub fn kill(&self) -> Result<(), PtyError> {
        self.kill_requested.store(true, Ordering::SeqCst);
        #[cfg(windows)]
        return self.kill_with_tree_killer(kill_windows_tree);

        #[cfg(unix)]
        return self.kill_unix_with(|tree| tree.terminate(), crate::transport::process::STOP_BUDGET);
    }

    #[cfg(unix)]
    fn kill_unix_with(&self, killer: impl FnOnce(&crate::transport::process::ProcessTree) -> Result<(), String>, budget: Duration) -> Result<(), PtyError> {
        let deadline = Instant::now() + budget;
        let mut child = self.child.lock();
        // A verified-empty group's numeric ID can later be reused. Serialize
        // this check with verification so retries and Drop never signal it again.
        if self.stop_verified.load(Ordering::Acquire) { return Ok(()); }
        let termination = killer(&self.process_tree);
        let result = crate::transport::process::wait_for_exit_until(termination, deadline, || {
            let root_gone = match child.as_mut() {
                Some(child) => crate::transport::process::unix_child_exit_status(
                    child.process_id().ok_or("PTY root has no recorded PID")?)?.is_some(),
                None => false,
            };
            let gone = root_gone && self.process_tree.is_empty()?;
            if gone {
                child.as_mut().unwrap().wait().map_err(|error| error.to_string())?;
            }
            Ok(gone)
        });
        if result.is_ok() { self.stop_verified.store(true, Ordering::Release); }
        result.map(|_| ()).map_err(|error| PtyError::IoError(std::io::Error::other(error)))
    }

    #[cfg(windows)]
    fn kill_with_tree_killer(
        &self,
        tree_killer: impl FnOnce(u32, Option<&crate::transport::process::CapturedTree>, Instant) -> std::io::Result<()>,
    ) -> Result<(), PtyError> {
        if let Some(pid) = self.child_pid {
            let deadline = Instant::now() + crate::transport::process::STOP_BUDGET;
            // A reaped direct child says nothing about descendants. Always try the
            // recorded PID; /T can only enumerate children while that root exists.
            // Captured descendant handles remain authoritative after root exit.
            let mut held = self.cleanup_tree.lock();
            let captured = {
                let child = self.child.lock();
                let handle = child.as_ref().and_then(|child| child.as_raw_handle())
                    .ok_or_else(|| PtyError::CreateError("PTY root has no process handle".into()))?;
                crate::transport::process::CapturedTree::capture_retaining_owned(&mut held, pid, handle, Some(self.process_tree.clone()))
            };
            match captured {
                Ok(()) => {},
                Err(error) => {
                    // Still attempt the recorded PID; unknown identity state
                    // cannot turn that attempt into a successful stop.
                    let _ = tree_killer(pid, None, deadline);
                    return Err(PtyError::IoError(std::io::Error::other(error)));
                }
            }
            let tree = held.as_ref().unwrap();
            let termination = tree_killer(pid, Some(tree), deadline).map_err(|error| error.to_string());
            let result = crate::transport::process::wait_for_exit(termination, Duration::ZERO, || tree.is_empty());
            if result.is_ok() { held.take(); }
            return result.map(|_| ()).map_err(|error| PtyError::IoError(std::io::Error::other(error)));
        }
        Err(PtyError::CreateError("PTY root has no recorded PID; cannot verify tree exit".into()))
    }

    pub fn age(&self) -> Duration {
        self.spawned_at.elapsed()
    }

    /// Exit code of a child that died non-zero without anyone asking it to.
    ///
    /// Polled, because a ConPTY child's exit does not end the reader while the master
    /// is open. `try_lock` keeps a sweep from waiting on a tree kill holding the child.
    pub fn unexpected_exit(&self) -> Option<u32> {
        if self.kill_requested.load(Ordering::SeqCst) {
            return None;
        }
        let mut child = self.child.try_lock()?;
        #[cfg(windows)]
        {
            let status = child.as_mut()?.try_wait().ok()??;
            (!status.success()).then(|| status.exit_code())
        }
        #[cfg(unix)]
        {
            let status = crate::transport::process::unix_child_exit_status(child.as_mut()?.process_id()?).ok()??;
            (status != 0).then_some(status)
        }
    }

    /// Check if the process is still running
    #[allow(dead_code)]
    pub fn is_alive(&self) -> bool {
        let mut child = self.child.lock();
        #[cfg(unix)]
        if self.stop_verified.load(Ordering::Acquire) { return false; }
        if let Some(ref mut c) = *child {
            // Try to check if the process is still running
            #[cfg(windows)]
            return c.try_wait().ok().flatten().is_none();
            #[cfg(unix)]
            return c.process_id().and_then(|pid| crate::transport::process::unix_child_exit_status(pid).ok()).flatten().is_none();
        } else {
            false
        }
    }

    /// Gracefully terminate the process by sending Ctrl+C, waiting, then killing if needed
    #[allow(dead_code)]
    pub async fn graceful_terminate(&self) -> Result<(), PtyError> {
        // Send Ctrl+C for CLI tools
        self.write(b"\x03")?;

        // Wait up to 5 seconds for graceful exit
        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

        // Force kill if still running
        if self.is_alive() {
            self.kill()?;
        }

        Ok(())
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), PtyError> {
        let master = self.master.lock();
        master.as_ref().ok_or_else(|| PtyError::CreateError("PTY master already released".into()))?.resize(cols, rows)
    }

    pub fn get_reader(&self) -> Arc<Mutex<SendReader>> {
        Arc::clone(&self.reader)
    }

    #[cfg(test)]
    pub(super) fn master_weak_for_test(&self) -> std::sync::Weak<MasterPtyHandle> {
        Arc::downgrade(self.master.lock().as_ref().unwrap())
    }

    /// Take ownership under the short resize mutex, then close without a lock.
    /// The manager reader (or failed-construction drain) keeps consuming output.
    pub(crate) fn release_master(&self) {
        #[cfg(windows)]
        let drain = self.needs_drain.swap(false, Ordering::AcqRel).then(|| {
            let reader = self.get_reader();
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match read_from_reader(&reader, &mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            })
        });
        let master = self.master.lock().take();
        drop(master);
        #[cfg(windows)]
        if let Some(drain) = drain { let _ = drain.join(); }
    }

    pub(crate) fn mark_reader_spawn_failed(&self) {
        #[cfg(windows)]
        self.needs_drain.store(true, Ordering::Release);
    }

    #[cfg(windows)]
    fn prepare_windows_batch(command: &str, args: &[&str]) -> (String, Option<std::ffi::OsString>) {
        let process_path = std::env::var_os("PATH");
        let pathext = std::env::var_os("PATHEXT");
        Self::prepare_windows_batch_with(
            command,
            args,
            process_path.as_deref(),
            pathext.as_deref(),
            crate::cli::health::refreshed_windows_path_blocking,
        )
    }

    #[cfg(windows)]
    fn prepare_windows_batch_with<F>(
        command: &str,
        args: &[&str],
        process_path: Option<&std::ffi::OsStr>,
        pathext: Option<&std::ffi::OsStr>,
        refresh_path: F,
    ) -> (String, Option<std::ffi::OsString>)
    where
        F: FnOnce() -> Option<std::ffi::OsString>,
    {
        match crate::cli::health::resolve_windows_spawn_on_miss(
            command,
            process_path,
            pathext,
            refresh_path,
        ) {
            Some(resolved) => {
                let target = format!("\"{}\"", resolved.executable.to_string_lossy());
                (
                    Self::create_batch_content(&target, args),
                    Some(resolved.child_path),
                )
            }
            None => (Self::create_batch_content(command, args), None),
        }
    }

    /// Create batch file content for Windows command execution
    #[cfg(windows)]
    fn create_batch_content(command: &str, args: &[&str]) -> String {
        let mut lines = vec!["@echo off".to_string()];

        // Build the command line with proper quoting
        let mut cmd_line = command.to_string();
        for arg in args {
            // Quote args that contain spaces or special characters
            if arg.contains(' ') || arg.contains('"') || arg.contains('&') || arg.contains('|') {
                // Escape any existing quotes and wrap in quotes
                let escaped = arg.replace('"', "\\\"");
                cmd_line.push_str(&format!(" \"{}\"", escaped));
            } else {
                cmd_line.push_str(&format!(" {}", arg));
            }
        }

        lines.push(cmd_line);
        lines.join("\r\n")
    }

    #[cfg(not(windows))]
    fn create_batch_content(_command: &str, _args: &[&str]) -> String {
        String::new()
    }

    /// Write a temporary batch file and return its path
    #[cfg(windows)]
    fn write_temp_batch(content: &str) -> Result<std::path::PathBuf, PtyError> {
        use std::io::Write;

        let temp_dir = crate::cli::agent_store::batch_launcher_root();
        std::fs::create_dir_all(&temp_dir)
            .map_err(|e| PtyError::CreateError(format!("Failed to create temp dir: {}", e)))?;

        // Generate unique filename
        let filename = format!("agent-{}.bat", uuid::Uuid::new_v4());
        let path = temp_dir.join(filename);

        let mut file = std::fs::File::create(&path)
            .map_err(|e| PtyError::CreateError(format!("Failed to create batch file: {}", e)))?;

        file.write_all(content.as_bytes())
            .map_err(|e| PtyError::CreateError(format!("Failed to write batch file: {}", e)))?;

        Ok(path)
    }

    #[cfg(not(windows))]
    fn write_temp_batch(_content: &str) -> Result<std::path::PathBuf, PtyError> {
        Err(PtyError::CreateError("Batch files only supported on Windows".to_string()))
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        let _ = self.kill();
        #[cfg(unix)]
        if let Some(child) = self.child.lock().as_mut() {
            // Even a failed final cleanup must not leak an already-exited
            // waitable leader. No further group signal is possible after Drop.
            if child.process_id().is_some_and(|pid|
                crate::transport::process::unix_child_exit_status(pid).is_ok_and(|status| status.is_some())) {
                let _ = child.wait();
            }
        }
        #[cfg(windows)]
        if self.master.lock().is_some() {
            self.mark_reader_spawn_failed();
            self.release_master();
        }
    }
}

// Helper function to read from SendReader
pub fn read_from_reader(reader: &Arc<Mutex<SendReader>>, buf: &mut [u8]) -> Result<usize, std::io::Error> {
    let mut r = reader.lock();
    r.0.read(buf)
}

#[cfg(test)]
mod tests {
    use super::{sanitize_bracketed_paste, BRACKETED_PASTE_END};

    #[cfg(unix)]
    mod unix_tree {
        use super::super::{AgentRole, PtySession};
        use std::time::{Duration, Instant};

        fn session(script: &str) -> PtySession {
            PtySession::new("synthetic-unix-stop".into(), AgentRole::Worker { index: 1, parent: None },
                "/bin/sh", crate::adapters::pty_submit_policy("/bin/sh"), &[], &["-c", script], None, 80, 24, 8192).unwrap()
        }

        fn wait_root_exit(session: &PtySession) {
            let deadline = Instant::now() + Duration::from_secs(120);
            while session.is_alive() {
                assert!(Instant::now() < deadline, "fixture failsafe expired waiting for Unix root exit");
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn reap_then_observe_replacement(session: &PtySession) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
            wait_root_exit(session);
            // Explicit reuse seam: release the original PID reservation, then
            // intercept any attempted signal to its synthetic new generation.
            assert!(session.child.lock().as_mut().unwrap().try_wait().unwrap().is_some());
            let observer = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            session.process_tree.observe_reused_generation(observer.clone());
            observer
        }

        #[test]
        fn g53_unix_first_stop_after_natural_exit_never_signals_reused_group() {
            let session = session("exit 0");
            let signals = reap_then_observe_replacement(&session);
            assert!(session.kill().is_err(), "lost generation must fail closed");
            assert_eq!(signals.load(std::sync::atomic::Ordering::SeqCst), 0);
        }

        #[test]
        fn g53_unix_drop_after_natural_exit_never_signals_reused_group() {
            let session = session("exit 0");
            let signals = reap_then_observe_replacement(&session);
            drop(session);
            assert_eq!(signals.load(std::sync::atomic::Ordering::SeqCst), 0);
        }

        #[test]
        fn g53_unix_natural_exit_keeps_status_and_pid_until_verified_stop() {
            let session = session("exit 37");
            wait_root_exit(&session);
            assert!(!session.is_alive(), "naturally exited agents must report dead");
            assert_eq!(session.unexpected_exit(), Some(37));
            assert_eq!(session.unexpected_exit(), Some(37), "status polling must not reap the leader");
            let pid = session.child.lock().as_ref().unwrap().process_id().unwrap();
            assert_eq!(crate::transport::process::unix_child_exit_status(pid).unwrap(), Some(37));
            session.kill().unwrap();
            assert!(!session.is_alive(), "verified/reaped stop must remain dead");
            assert!(crate::transport::process::unix_child_exit_status(pid).is_err(), "verified stop must reap zombie leader");
        }

        #[test]
        fn g53_unix_drop_reaps_naturally_exited_leader() {
            let session = session("exit 23");
            wait_root_exit(&session);
            assert_eq!(session.unexpected_exit(), Some(23));
            let pid = session.child.lock().as_ref().unwrap().process_id().unwrap();
            drop(session);
            assert!(crate::transport::process::unix_child_exit_status(pid).is_err());
        }

        #[test]
        fn g53_unix_live_group_cannot_succeed_without_termination() {
            let session = session("while :; do sleep 1; done");
            assert!(session.kill_unix_with(|_| Ok(()), Duration::ZERO).is_err());
            assert!(session.is_alive());
            session.kill().unwrap();
            assert!(session.process_tree.is_empty().unwrap());
        }

        #[test]
        fn g53_unix_root_exit_does_not_hide_live_group_descendant() {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("child.pid");
            let escaped = path.to_string_lossy().replace('\'', "'\\''");
            let session = session(&format!("trap '' HUP; sleep 600 & child=$!; printf '%s' \"$child\" > '{escaped}'; exit 0"));
            wait_root_exit(&session);
            assert!(std::fs::read_to_string(&path).unwrap().parse::<u32>().is_ok(), "fixture must publish the real child");
            assert!(!session.process_tree.is_empty().unwrap());
            assert!(session.kill_unix_with(|_| Ok(()), Duration::ZERO).is_err(), "root-only exit cannot authorize success");
            session.kill().unwrap();
            session.kill().unwrap();
            assert!(session.process_tree.is_empty().unwrap());
        }

        #[test]
        fn g53_unix_second_verified_stop_never_signals_a_recycled_group() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            let session = session("while :; do sleep 1; done");
            let signals = AtomicUsize::new(0);
            session.kill_unix_with(|tree| {
                signals.fetch_add(1, Ordering::SeqCst);
                tree.terminate()
            }, crate::transport::process::STOP_BUDGET).unwrap();
            session.kill_unix_with(|_| {
                signals.fetch_add(1, Ordering::SeqCst);
                Err("a reused group must not be signalled".into())
            }, Duration::ZERO).unwrap();
            assert_eq!(signals.load(Ordering::SeqCst), 1);
        }

        #[test]
        fn g53_unix_verified_empty_group_is_idempotent_despite_late_error() {
            let session = session("exit 0");
            wait_root_exit(&session);
            session.kill_unix_with(|_| Err("synthetic late termination error".into()), Duration::ZERO).unwrap();
            session.kill().unwrap();
            session.kill().unwrap();
        }
    }

    #[cfg(windows)]
    mod windows_tree {
        use std::fs;
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use std::thread;
        use std::time::{Duration, Instant};

        use tempfile::TempDir;

        use super::super::{AgentRole, PtySession};
        use crate::adapters::pty_submit_policy;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        fn pid_is_live(pid: u32) -> bool {
            Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command"])
                .arg(format!(
                    "if (Get-Process -Id {pid} -ErrorAction SilentlyContinue) {{ exit 0 }} else {{ exit 1 }}"
                ))
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        }

        struct PingCleanup(Option<u32>);

        impl Drop for PingCleanup {
            fn drop(&mut self) {
                if let Some(pid) = self.0 {
                    let _ = Command::new("taskkill")
                        .arg("/PID")
                        .arg(pid.to_string())
                        .args(["/T", "/F"])
                        .creation_flags(CREATE_NO_WINDOW)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
        }

        #[test]
        fn killing_real_pty_session_reaps_ping_grandchild() {
            let _fixtures = super::super::WINDOWS_TEST_LOCK.lock();
            let temp = TempDir::new().unwrap();
            let pid_file = temp.path().join("ping.pid");
            let script_file = temp.path().join("spawn-ping.ps1");
            let escaped_pid_file = pid_file.to_string_lossy().replace('\'', "''");
            fs::write(
                &script_file,
                format!(
                    "$ErrorActionPreference = 'Stop'\n\
                     $child = Start-Process -FilePath ping.exe -ArgumentList '-n 600 127.0.0.1' -PassThru -NoNewWindow\n\
                     [IO.File]::WriteAllText('{escaped_pid_file}', [string]$child.Id)\n\
                     Wait-Process -Id $child.Id\n"
                ),
            ).unwrap();
            let script = script_file.to_string_lossy();
            let session = PtySession::new(
                "synthetic-tree-kill".to_string(),
                AgentRole::Worker { index: 1, parent: None },
                "powershell.exe",
                pty_submit_policy("powershell.exe"),
                &[],
                &["-NoProfile", "-NonInteractive", "-File", &script],
                temp.path().to_str(),
                80,
                24,
                8192,
            ).unwrap();
            const FIXTURE_WAIT_FAILSAFE: Duration = Duration::from_secs(120);
            let startup_wait = Instant::now();
            let pid = loop {
                if let Ok(value) = fs::read_to_string(&pid_file) {
                    if let Ok(pid) = value.trim().parse::<u32>() {
                        break pid;
                    }
                }
                assert!(session.is_alive(), "ping PID was not reported: fixture process exited");
                assert!(startup_wait.elapsed() < FIXTURE_WAIT_FAILSAFE, "fixture failsafe expired waiting for ping PID publication");
                thread::sleep(Duration::from_millis(50));
            };
            eprintln!("fixture_wait_ms name=ping PID publication elapsed={}", startup_wait.elapsed().as_millis());
            let mut cleanup = PingCleanup(Some(pid));
            assert!(pid_is_live(pid), "ping grandchild exited before kill");
            let kill_started = Instant::now();
            let killed = session.kill();
            eprintln!("fixture_kill_ms elapsed={} status={}", kill_started.elapsed().as_millis(), if killed.is_ok() { "ok" } else { "error" });
            killed.unwrap();
            let reap_wait = Instant::now();
            while pid_is_live(pid) && reap_wait.elapsed() < FIXTURE_WAIT_FAILSAFE {
                thread::sleep(Duration::from_millis(50));
            }
            eprintln!("fixture_wait_ms name=ping descendant exit elapsed={}", reap_wait.elapsed().as_millis());
            assert!(!pid_is_live(pid), "ping grandchild {pid} survived PTY kill");
            cleanup.0 = None;
        }

        #[test]
        fn killing_already_exited_real_pty_session_is_idempotent() {
            let _fixtures = super::super::WINDOWS_TEST_LOCK.lock();
            let temp = TempDir::new().unwrap();
            let session = PtySession::new(
                "synthetic-exited".to_string(),
                AgentRole::Worker { index: 1, parent: None },
                "cmd.exe",
                pty_submit_policy("cmd.exe"),
                &[],
                &["/c", "exit", "0"],
                temp.path().to_str(),
                80,
                24,
                8192,
            ).unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            while session.is_alive() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(25));
            }
            assert!(!session.is_alive(), "synthetic child did not exit");
            let mut attempted_pid = None;
            session.kill_with_tree_killer(|pid, _, _| {
                attempted_pid = Some(pid);
                Ok(())
            }).unwrap();
            assert_eq!(attempted_pid, session.child_pid);
            session.kill().unwrap();
            session.kill().unwrap();
        }

        fn exited_session(id: &str, args: &[&str]) -> (TempDir, PtySession) {
            let temp = TempDir::new().unwrap();
            let session = PtySession::new(
                id.to_string(),
                AgentRole::QaWorker { index: 1, parent: None },
                "cmd.exe",
                pty_submit_policy("cmd.exe"),
                &[],
                args,
                temp.path().to_str(),
                80,
                24,
                8192,
            ).unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            while session.is_alive() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(25));
            }
            assert!(!session.is_alive(), "synthetic child did not exit");
            (temp, session)
        }

        #[test]
        fn real_pty_reports_a_crash_code_through_the_batch_launcher_but_not_a_clean_exit() {
            let _fixtures = super::super::WINDOWS_TEST_LOCK.lock();
            let (_temp, crashed) = exited_session("synthetic-crash", &["/c", "exit", "101"]);
            assert_eq!(crashed.unexpected_exit(), Some(101));
            let (_temp, clean) = exited_session("synthetic-clean", &["/c", "exit", "0"]);
            assert_eq!(clean.unexpected_exit(), None);
        }

        #[test]
        fn a_deliberately_killed_real_pty_never_reads_as_a_crash() {
            let _fixtures = super::super::WINDOWS_TEST_LOCK.lock();
            let (_temp, session) = exited_session("synthetic-killed", &["/c", "exit", "101"]);
            session.kill().unwrap();
            assert_eq!(session.unexpected_exit(), None);
        }

        // TCP messages gate every tree transition; no scheduling delay creates
        // the capture/spawn/parent-exit interleaving.
        struct ChannelTree {
            session: PtySession,
            oracle: crate::transport::process::ProcessTree,
            peer: std::io::BufReader<std::net::TcpStream>,
            parent: u32,
            _temp: TempDir,
        }

        fn read_id(peer: &mut std::io::BufReader<std::net::TcpStream>) -> u32 {
            use std::io::BufRead;
            let mut line = String::new();
            peer.read_line(&mut line).unwrap();
            line.trim().parse().unwrap()
        }

        impl ChannelTree {
            fn new() -> Self {
                let temp = TempDir::new().unwrap();
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let script = temp.path().join("tree.ps1");
                fs::write(&script, format!(r#"
                    $ErrorActionPreference='Stop'
                    $c=[Net.Sockets.TcpClient]::new('127.0.0.1',{})
                    $s=$c.GetStream(); $w=[IO.StreamWriter]::new($s); $w.AutoFlush=$true
                    $w.WriteLine([string]$PID); $null=$s.ReadByte()
                    $i=[Diagnostics.ProcessStartInfo]::new('ping.exe','-n 600 127.0.0.1')
                    $i.UseShellExecute=$false; $i.CreateNoWindow=$true
                    $i.RedirectStandardOutput=$true; $i.RedirectStandardError=$true
                    $p=[Diagnostics.Process]::Start($i); $w.WriteLine([string]$p.Id)
                    $null=$s.ReadByte(); $c.Close()
                "#, listener.local_addr().unwrap().port())).unwrap();
                let session = PtySession::new("synthetic-channel-tree".into(),
                    AgentRole::Worker { index: 1, parent: None }, "powershell.exe",
                    pty_submit_policy("powershell.exe"), &[],
                    &["-NoProfile", "-NonInteractive", "-File", script.to_str().unwrap()],
                    temp.path().to_str(), 80, 24, 8192).unwrap();
                let (stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
                let mut peer = std::io::BufReader::new(stream);
                let parent = read_id(&mut peer);
                assert!(session.kill_with_tree_killer(|_, _, _|
                    Err(std::io::Error::other("fixture captures before oracle assignment"))).is_err());
                // Separate job handle is the oracle, independent of production
                // capture and (after the fix) the PTY's own lifetime job.
                extern "system" {
                    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
                    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
                }
                let handle = unsafe { OpenProcess(0x0010_1101, 0, parent) };
                assert!(!handle.is_null());
                let oracle = crate::transport::process::ProcessTree::attach_running(handle).unwrap();
                unsafe { CloseHandle(handle); }
                Self { session, oracle, peer, parent, _temp: temp }
            }

            fn spawn_child(&mut self) -> u32 {
                use std::io::Write;
                self.peer.get_mut().write_all(&[1]).unwrap();
                read_id(&mut self.peer)
            }

            fn exit_parent(&mut self) {
                use std::io::{Read, Write};
                self.peer.get_mut().write_all(&[1]).unwrap();
                assert_eq!(self.peer.read(&mut [0]).unwrap(), 0);
                self.session.child.lock().as_mut().unwrap().wait().unwrap();
            }
        }

        fn assert_no_visible_windows(pids: &[u32]) {
            use std::ffi::c_void;
            struct Check<'a> { pids: &'a [u32], visible: Vec<u32> }
            #[link(name = "user32")]
            extern "system" {
                fn EnumWindows(callback: unsafe extern "system" fn(*mut c_void, isize) -> i32, data: isize) -> i32;
                fn IsWindowVisible(window: *mut c_void) -> i32;
                fn GetWindowThreadProcessId(window: *mut c_void, pid: *mut u32) -> u32;
            }
            unsafe extern "system" fn visit(window: *mut c_void, data: isize) -> i32 {
                let check = &mut *(data as *mut Check<'_>);
                let mut pid = 0;
                GetWindowThreadProcessId(window, &mut pid);
                if check.pids.contains(&pid) && IsWindowVisible(window) != 0 { check.visible.push(pid); }
                1
            }
            let mut check = Check { pids, visible: Vec::new() };
            assert_ne!(unsafe { EnumWindows(visit, &mut check as *mut _ as isize) }, 0);
            assert!(check.visible.is_empty(), "fixture created visible windows: {:?}", check.visible);
        }

        #[test]
        fn g53_pty_stop_tracks_openable_late_child_after_parent_exit() {
            let _fixtures = super::super::WINDOWS_TEST_LOCK.lock();
            let mut fixture = ChannelTree::new();
            let session = &fixture.session;
            let result = session.kill_with_tree_killer(|_, tree, _| {
                use std::io::{Read, Write};
                assert!(tree.unwrap().fully_opened_for_test(), "empty-unresolved path is required");
                fixture.peer.get_mut().write_all(&[1]).unwrap();
                let late = read_id(&mut fixture.peer);
                assert_no_visible_windows(&[session.child_pid.unwrap(), fixture.parent, late]);
                fixture.peer.get_mut().write_all(&[1]).unwrap();
                assert_eq!(fixture.peer.read(&mut [0]).unwrap(), 0);
                session.child.lock().as_mut().unwrap().wait().unwrap();
                assert!(!fixture.oracle.is_empty().unwrap());
                Ok(()) // Simulate successful root-only enumeration after parent exit.
            });
            assert!(result.is_err() || fixture.oracle.is_empty().unwrap(),
                "stop succeeded while independent fixture job still contains a late child");
            fixture.session.kill().unwrap();
            assert!(fixture.oracle.is_empty().unwrap(), "successful stop must empty oracle job");
        }

        #[test]
        fn g53_retry_terminates_retained_orphan_without_manual_cleanup() {
            let _fixtures = super::super::WINDOWS_TEST_LOCK.lock();
            let mut fixture = ChannelTree::new();
            let orphan = fixture.spawn_child();
            assert!(fixture.session.kill_with_tree_killer(|_, _, _| Err(std::io::Error::other("partial stop"))).is_err());
            fixture.exit_parent();
            assert!(!fixture.oracle.is_empty().unwrap());
            assert_no_visible_windows(&[fixture.session.child_pid.unwrap(), fixture.parent, orphan]);
            fixture.session.kill().expect("real retry must terminate retained orphan before fixture cleanup");
            assert!(fixture.oracle.is_empty().unwrap());
        }

        #[test]
        fn g53_pty_job_assignment_does_not_claim_preexisting_children() {
            let _fixtures = super::super::WINDOWS_TEST_LOCK.lock();
            let mut fixture = ChannelTree::new();
            let orphan = fixture.spawn_child();
            extern "system" {
                fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
                fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
            }
            let handle = unsafe { OpenProcess(0x0010_1101, 0, fixture.parent) };
            assert!(!handle.is_null());
            let late_assignment = crate::transport::process::ProcessTree::attach_running(handle).unwrap();
            unsafe { CloseHandle(handle); }
            assert_no_visible_windows(&[fixture.session.child_pid.unwrap(), fixture.parent, orphan]);
            late_assignment.terminate().unwrap();
            crate::transport::process::wait_for_exit(Ok(()), crate::transport::process::STOP_BUDGET,
                || late_assignment.is_empty()).unwrap();
            assert!(!fixture.oracle.is_empty().unwrap(),
                "post-spawn assignment must not claim retroactive ownership of existing children");
            fixture.session.kill().unwrap();
            assert!(fixture.oracle.is_empty().unwrap());
        }

        #[test]
        fn g53_missing_capture_allows_best_effort_helper_to_finish_before_error() {
            use std::io::Write;
            let temp = TempDir::new().unwrap();
            let target = Command::new("ping.exe").args(["-n", "600", "127.0.0.1"])
                .creation_flags(CREATE_NO_WINDOW).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
            let mut target = target;
            let _target_cleanup = PingCleanup(Some(target.id()));
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let completed = temp.path().join("completed");
            let script = format!(r#"
                $c=[Net.Sockets.TcpClient]::new('127.0.0.1',{}); $s=$c.GetStream(); $s.WriteByte(1)
                $null=$s.ReadByte(); Stop-Process -Id {} -Force -ErrorAction Stop
                [IO.File]::WriteAllText('{}','completed'); $c.Close()
            "#, listener.local_addr().unwrap().port(), target.id(), completed.display());
            let helper = Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", &script])
                .creation_flags(CREATE_NO_WINDOW).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
            let mut invoked = [0];
            std::io::Read::read_exact(&mut peer, &mut invoked).unwrap();
            assert_eq!(invoked, [1], "explicit helper must actually run");
            let mut probes = 0;
            let error = super::super::finish_windows_tree_stop(Ok(helper), None,
                Instant::now() + Duration::from_secs(30), |helper| {
                    probes += 1;
                    // Only an actual bounded opportunity to poll allows work.
                    // The reviewed immediate-error path reaches cleanup once.
                    if probes == 2 { peer.write_all(&[1]).unwrap(); }
                    helper.try_wait()
                }).unwrap_err();
            assert!(error.to_string().contains("Cannot verify captured PTY tree"));
            assert!(completed.exists(), "best-effort helper was cancelled before completion");
            assert!(target.try_wait().unwrap().is_some(), "helper must terminate its target within budget");
        }

        #[test]
        fn g53_missing_capture_stalled_helper_is_killed_and_reaped_at_deadline() {
            let helper = Command::new("ping.exe").args(["-n", "600", "127.0.0.1"])
                .creation_flags(CREATE_NO_WINDOW).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
            let pid = helper.id();
            assert!(super::super::finish_windows_tree_stop(Ok(helper), None, Instant::now(), |helper| helper.try_wait()).is_err());
            assert!(!pid_is_live(pid), "expired helper must be killed and reaped");
        }

        #[test]
        fn g53_failed_stop_retains_orphaned_descendant_across_retry() {
            let _fixtures = super::super::WINDOWS_TEST_LOCK.lock();
            let temp = TempDir::new().unwrap();
            let ready = temp.path().join("tree.pid");
            let script = temp.path().join("tree.ps1");
            fs::write(&script, format!(
                "$p=Start-Process ping.exe -ArgumentList '-n 600 127.0.0.1' -PassThru -NoNewWindow; \
                 [IO.File]::WriteAllText('{}',([string]$PID+','+[string]$p.Id)); Start-Sleep -Seconds 600",
                ready.display())).unwrap();
            let session = PtySession::new("synthetic-orphan".into(), AgentRole::Worker { index: 1, parent: None },
                "powershell.exe", pty_submit_policy("powershell.exe"), &[],
                &["-NoProfile", "-NonInteractive", "-File", script.to_str().unwrap()], temp.path().to_str(), 80, 24, 8192).unwrap();
            let deadline = Instant::now() + Duration::from_secs(120);
            let ids: Vec<u32> = loop {
                if let Ok(text) = fs::read_to_string(&ready) {
                    let values = text.split(',').map(str::parse::<u32>).collect::<Result<Vec<_>, _>>();
                    if let Ok(values) = values { if values.len() == 2 { break values; } }
                }
                assert!(Instant::now() < deadline, "fixture failsafe expired waiting for descendant identities");
                thread::sleep(Duration::from_millis(20));
            };
            let mut cleanup = PingCleanup(Some(ids[1]));
            assert!(session.kill_with_tree_killer(|_, _, _| Err(std::io::Error::other("synthetic partial stop"))).is_err());
            // Exact captured handles keep these fixture PIDs from aliasing.
            assert!(Command::new("taskkill").args(["/PID", &ids[0].to_string(), "/F"])
                .creation_flags(CREATE_NO_WINDOW).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success());
            {
                let mut child = session.child.lock();
                let _ = child.as_mut().unwrap().kill();
            }
            while session.is_alive() || pid_is_live(ids[0]) {
                assert!(Instant::now() < deadline, "fixture failsafe expired waiting for intermediate exit");
                thread::sleep(Duration::from_millis(20));
            }
            assert!(pid_is_live(ids[1]));
            assert!(session.kill_with_tree_killer(|_, _, _| Ok(())).is_err(),
                "a retry snapshot must not forget the earlier captured orphan");
            drop(cleanup.0.take().map(|pid| PingCleanup(Some(pid))));
            session.kill().unwrap();
        }

        #[test]
        fn g53_live_pty_tree_is_retained_when_killer_claims_success() {
            let _fixtures = super::super::WINDOWS_TEST_LOCK.lock();
            let temp = TempDir::new().unwrap();
            let session = PtySession::new("synthetic-live".into(),
                AgentRole::Worker { index: 1, parent: None }, "cmd.exe", pty_submit_policy("cmd.exe"),
                &[], &["/c", "ping -n 600 127.0.0.1 >nul"], temp.path().to_str(), 80, 24, 8192).unwrap();
            assert!(session.kill_with_tree_killer(|_, _, _| Ok(())).is_err(),
                "helper success cannot replace exact process-tree liveness proof");
            assert!(session.is_alive(), "failed verification must retain the live cleanup target");
            session.kill().unwrap();
        }

        #[test]
        fn g53_failed_tree_kill_of_verified_empty_tree_succeeds() {
            let _fixtures = super::super::WINDOWS_TEST_LOCK.lock();
            let temp = TempDir::new().unwrap();
            let session = PtySession::new(
                "synthetic-exited-failure".to_string(),
                AgentRole::Worker { index: 1, parent: None },
                "cmd.exe",
                pty_submit_policy("cmd.exe"),
                &[],
                &["/c", "exit", "0"],
                temp.path().to_str(),
                80,
                24,
                8192,
            ).unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            while session.is_alive() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(25));
            }
            assert!(!session.is_alive());
            session.kill_with_tree_killer(|_, _, _| Err(std::io::Error::other("partial failure"))).unwrap();
            let mut retried = false;
            session.kill_with_tree_killer(|_, _, _| {
                retried = true;
                Ok(())
            }).unwrap();
            assert!(retried);
        }
    }

    #[test]
    fn sanitize_bracketed_paste_removes_end_sequence_from_payload() {
        let payload = b"hello\x1b[201~world\x1b[201~!";
        let sanitized = sanitize_bracketed_paste(payload);

        assert_eq!(sanitized.as_ref(), b"helloworld!");
        assert!(!sanitized.as_ref().windows(BRACKETED_PASTE_END.len()).any(|w| w == BRACKETED_PASTE_END));
    }
}


#[cfg(all(test, windows))]
mod g62_tests {
    use super::{AgentRole, PtySession, PRE_ASSIGNMENT_HOOK, WINDOWS_TEST_LOCK};
    use std::{
        ffi::c_void,
        fs,
        mem::size_of,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        thread,
        time::{Duration, Instant},
    };

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn TerminateProcess(process: *mut c_void, code: u32) -> i32;
        fn WaitForSingleObject(handle: *mut c_void, timeout: u32) -> u32;
        fn QueryFullProcessImageNameW(
            process: *mut c_void,
            flags: u32,
            name: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> *mut c_void;
        fn Process32FirstW(snapshot: *mut c_void, entry: *mut Entry) -> i32;
        fn Process32NextW(snapshot: *mut c_void, entry: *mut Entry) -> i32;
        fn SuspendThread(thread: *mut c_void) -> u32;
        fn ResumeThread(thread: *mut c_void) -> u32;
    }
    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(
            callback: unsafe extern "system" fn(*mut c_void, isize) -> i32,
            data: isize,
        ) -> i32;
        fn IsWindowVisible(window: *mut c_void) -> i32;
        fn GetWindowThreadProcessId(window: *mut c_void, pid: *mut u32) -> u32;
    }
    #[repr(C)]
    struct Entry {
        size: u32,
        usage: u32,
        pid: u32,
        heap: usize,
        module: u32,
        threads: u32,
        parent: u32,
        priority: i32,
        flags: u32,
        exe: [u16; 260],
    }

    fn image(handle: &OwnedHandle) -> PathBuf {
        let mut name = vec![0u16; 32768];
        let mut size = name.len() as u32;
        assert_ne!(
            unsafe {
                QueryFullProcessImageNameW(handle.as_raw_handle(), 0, name.as_mut_ptr(), &mut size)
            },
            0
        );
        PathBuf::from(String::from_utf16_lossy(&name[..size as usize]))
            .canonicalize()
            .unwrap()
    }
    struct Leaf(OwnedHandle);
    impl Leaf {
        fn cleanup(&self) -> std::io::Result<()> {
            unsafe {
                if WaitForSingleObject(self.0.as_raw_handle(), 0) == 0 {
                    return Ok(());
                }
                let terminated = TerminateProcess(self.0.as_raw_handle(), 1);
                let error = std::io::Error::last_os_error();
                if WaitForSingleObject(self.0.as_raw_handle(), 5000) == 0 {
                    Ok(())
                } else if terminated == 0 {
                    Err(error)
                } else {
                    Err(std::io::Error::other(
                        "exact leaf did not exit after termination",
                    ))
                }
            }
        }
    }
    impl Drop for Leaf {
        fn drop(&mut self) {
            if let Err(error) = self.cleanup() {
                eprintln!("G62 exact leaf cleanup failed: {error}");
            }
        }
    }
    struct ClearHook;
    impl Drop for ClearHook {
        fn drop(&mut self) {
            PRE_ASSIGNMENT_HOOK.lock().take();
        }
    }
    fn literal(path: &Path) -> String {
        path.to_string_lossy().replace('\'', "''")
    }
    fn no_visible_descendants(known: &[u32]) {
        let raw = unsafe { CreateToolhelp32Snapshot(2, 0) };
        assert_ne!(raw as isize, -1);
        let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut entry: Entry = unsafe { std::mem::zeroed() };
        entry.size = size_of::<Entry>() as u32;
        let mut links = Vec::new();
        let mut found = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } != 0;
        while found {
            links.push((entry.pid, entry.parent));
            found = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) } != 0;
        }
        let mut state = (vec![std::process::id()], Vec::<u32>::new());
        state.0.extend_from_slice(known);
        loop {
            let n = state.0.len();
            for &(pid, parent) in &links {
                if state.0.contains(&parent) && !state.0.contains(&pid) {
                    state.0.push(pid)
                }
            }
            if n == state.0.len() {
                break;
            }
        }
        unsafe extern "system" fn visit(hwnd: *mut c_void, data: isize) -> i32 {
            let state = &mut *(data as *mut (Vec<u32>, Vec<u32>));
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if state.0.contains(&pid) && IsWindowVisible(hwnd) != 0 {
                state.1.push(pid)
            }
            1
        }
        assert_ne!(
            unsafe { EnumWindows(visit, &mut state as *mut _ as isize) },
            0
        );
        assert!(
            state.1.is_empty(),
            "visible descendant windows: {:?}",
            state.1
        );
    }

    #[test]
    fn g62_vanished_intermediate_cannot_escape_pre_execution_job() {
        let _fixtures = WINDOWS_TEST_LOCK.lock();
        let _clear = ClearHook;
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path();
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        let ps = system.join("WindowsPowerShell/v1.0/powershell.exe");
        let ping = system.join("ping.exe");
        assert!(ps.is_absolute() && ping.is_absolute());
        let leaf_pid = root.join("leaf.pid");
        let ready = root.join("intermediate-exited");
        let intermediate = root.join("intermediate.ps1");
        let parent = root.join("parent.ps1");
        fs::write(&intermediate,format!("$ErrorActionPreference='Stop'\n$p=Start-Process -FilePath '{}' -ArgumentList '-n 120 127.0.0.1' -WindowStyle Hidden -PassThru\n[IO.File]::WriteAllText('{}',[string]$p.Id)\n",literal(&ping),literal(&leaf_pid))).unwrap();
        fs::write(&parent,format!("$ErrorActionPreference='Stop'\n$p=Start-Process -FilePath '{}' -ArgumentList '-NoProfile -NonInteractive -File \"{}\"' -WindowStyle Hidden -PassThru\n$p.WaitForExit()\n[IO.File]::WriteAllText('{}',[string]$p.Id)\nStart-Sleep -Seconds 120\n",literal(&ps),literal(&intermediate),literal(&ready))).unwrap();
        let held = Arc::new(parking_lot::Mutex::new(None::<Leaf>));
        let hook_held = held.clone();
        let hook_ready = ready.clone();
        let hook_pid = leaf_pid.clone();
        let expected_ping = ping.canonicalize().unwrap();
        let observed = Arc::new(AtomicBool::new(false));
        let mark = observed.clone();
        *PRE_ASSIGNMENT_HOOK.lock() = Some(Box::new(move |thread| {
            // Query and restore the primary thread's suspend count without
            // allowing a newly created suspended root to execute.
            let suspended = thread.is_some_and(|thread| unsafe {
                let previous = SuspendThread(thread);
                assert_ne!(previous, u32::MAX, "query primary suspend count");
                assert_eq!(
                    ResumeThread(thread),
                    previous + 1,
                    "restore primary suspend count"
                );
                previous > 0
            });
            if suspended {
                assert!(
                    !hook_ready.exists() && !hook_pid.exists(),
                    "suspended fixture executed"
                );
                return;
            }
            // Base and resume-before-assign mutation must establish the real
            // startup gap. A slow fixture is invalid evidence, never a pass.
            let deadline = Instant::now() + Duration::from_secs(120);
            loop {
                if hook_held.lock().is_none() {
                    if let Ok(value) = fs::read_to_string(&hook_pid) {
                        if let Ok(pid) = value.parse::<u32>() {
                            let raw = unsafe { OpenProcess(0x0010_1001, 0, pid) };
                            assert!(!raw.is_null());
                            let leaf = Leaf(unsafe { OwnedHandle::from_raw_handle(raw) });
                            assert_eq!(image(&leaf.0), expected_ping);
                            *hook_held.lock() = Some(leaf);
                        }
                    }
                }
                if hook_ready.exists() && hook_held.lock().is_some() {
                    assert_eq!(
                        unsafe {
                            WaitForSingleObject(
                                hook_held.lock().as_ref().unwrap().0.as_raw_handle(),
                                0,
                            )
                        },
                        258,
                        "running-hook leaf already exited"
                    );
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "invalid G62 proof: running root never established startup gap"
                );
                thread::sleep(Duration::from_millis(10));
            }
            mark.store(true, Ordering::SeqCst);
        }));
        let session = PtySession::new(
            "synthetic-g62".into(),
            AgentRole::Worker {
                index: 1,
                parent: None,
            },
            ps.to_str().unwrap(),
            crate::adapters::pty_submit_policy("powershell.exe"),
            &[],
            &[
                "-NoProfile",
                "-NonInteractive",
                "-File",
                parent.to_str().unwrap(),
            ],
            Some(root.to_str().unwrap()),
            80,
            24,
            8192,
        )
        .unwrap();
        // Bind the fixture's root image before trusting any PID publication.
        let root_image = {
            extern "system" {
                fn DuplicateHandle(
                    source_process: *mut c_void,
                    source: *mut c_void,
                    target_process: *mut c_void,
                    target: *mut *mut c_void,
                    access: u32,
                    inherit: i32,
                    options: u32,
                ) -> i32;
                fn GetCurrentProcess() -> *mut c_void;
            }
            let child = session.child.lock();
            let raw = child.as_ref().unwrap().as_raw_handle().unwrap();
            let mut copied = std::ptr::null_mut();
            let current = unsafe { GetCurrentProcess() };
            assert_ne!(
                unsafe { DuplicateHandle(current, raw, current, &mut copied, 0, 0, 2) },
                0
            );
            image(&unsafe { OwnedHandle::from_raw_handle(copied) })
        };
        assert_eq!(root_image, system.join("cmd.exe").canonicalize().unwrap());
        let deadline = Instant::now() + Duration::from_secs(20);
        let pid = loop {
            if let Ok(value) = fs::read_to_string(&leaf_pid) {
                if let Ok(pid) = value.parse::<u32>() {
                    break pid;
                }
            }
            assert!(
                session.is_alive(),
                "fixture root exited before leaf publication"
            );
            assert!(Instant::now() < deadline, "leaf PID timeout");
            thread::sleep(Duration::from_millis(20));
        };
        if held.lock().is_none() {
            let raw = unsafe { OpenProcess(0x0010_1001, 0, pid) };
            assert!(!raw.is_null());
            *held.lock() = Some(Leaf(unsafe { OwnedHandle::from_raw_handle(raw) }));
        }
        let held_leaf = held.lock();
        let leaf = held_leaf.as_ref().unwrap();
        assert_eq!(image(&leaf.0), ping.canonicalize().unwrap());
        while !ready.exists() {
            assert!(
                Instant::now() < deadline,
                "intermediate exit marker timeout"
            );
            thread::sleep(Duration::from_millis(20));
        }
        let intermediate_pid: u32 = fs::read_to_string(&ready).unwrap().parse().unwrap();
        let raw = unsafe { OpenProcess(0x0010_0000, 0, intermediate_pid) };
        if !raw.is_null() {
            let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
            assert_eq!(
                unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) },
                0,
                "intermediate still running"
            );
        }
        no_visible_descendants(&[session.child_pid.unwrap(), pid, intermediate_pid]);
        assert_eq!(
            unsafe { WaitForSingleObject(leaf.0.as_raw_handle(), 0) },
            258,
            "fixture leaf exited before stop"
        );
        let stopped = session.kill();
        let surviving = unsafe { WaitForSingleObject(leaf.0.as_raw_handle(), 5000) } != 0;
        eprintln!(
            "startup_gap={} stop={stopped:?} surviving_descendant={surviving} visible_windows=0",
            observed.load(Ordering::SeqCst)
        );
        drop(session);
        leaf.cleanup().expect("exact leaf cleanup");
        assert!(stopped.is_ok(), "PTY stop failed: {stopped:?}");
        assert!(!surviving, "surviving_descendant=true");
    }
    #[test]
    fn g62_real_conpty_echo_resize_ctrl_c_exit_and_close_drain() {
        let _fixtures = WINDOWS_TEST_LOCK.lock();
        let temp = tempfile::TempDir::new().unwrap();
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        let shell = system.join("WindowsPowerShell\\v1.0\\powershell.exe");
        let pid_file = temp.path().join("synthetic-terminal.pid");
        let script = temp.path().join("synthetic-terminal.ps1");
        let body = r#"
$ErrorActionPreference='Stop'
[Console]::TreatControlCAsInput=$true
[IO.File]::WriteAllText('__SYNTHETIC_PID_PATH__',[string]$PID)
[Console]::WriteLine('SYNTHETIC_READY')
$line=[Text.StringBuilder]::new()
while($true){
 $key=[Console]::ReadKey($true)
 if(($key.KeyChar -eq [char]3) -or (($key.Key -eq [ConsoleKey]::C) -and (($key.Modifiers -band [ConsoleModifiers]::Control) -ne 0))){
  [Console]::WriteLine('SYNTHETIC_CTRL_C_OK');continue
 }
 if($key.Key -ne [ConsoleKey]::Enter){$null=$line.Append($key.KeyChar);continue}
 $text=$line.ToString();$null=$line.Clear()
 switch($text){
  'size' {[Console]::WriteLine(('SYNTHETIC_SIZE_{0}x{1}' -f [Console]::WindowWidth,[Console]::WindowHeight))}
  'exit' {
   for($i=0;$i -lt 2000;$i++){[Console]::WriteLine(('synthetic-drain-{0}-abcdefghijklmnopqrstuvwxyz' -f $i))}
   [Console]::WriteLine('SYNTHETIC_DRAIN_END');exit 37
  }
  default {[Console]::WriteLine(('SYNTHETIC_ECHO:{0}' -f $text))}
 }
}
"#;
        fs::write(
            &script,
            body.replace("__SYNTHETIC_PID_PATH__", &literal(&pid_file)),
        )
        .unwrap();
        let mut cleanup = None;
        let session = Arc::new(
            PtySession::new_deferred(
                "synthetic-terminal-contract".into(),
                AgentRole::Worker {
                    index: 1,
                    parent: None,
                },
                shell.to_str().unwrap(),
                crate::adapters::pty_submit_policy("powershell.exe"),
                &[],
                &[
                    "-NoProfile",
                    "-NonInteractive",
                    "-File",
                    script.to_str().unwrap(),
                ],
                Some(temp.path().to_str().unwrap()),
                80,
                24,
                8192,
                &mut cleanup,
                &[],
            )
            .expect("real new_deferred constructs the synthetic terminal"),
        );
        assert!(
            cleanup.is_none(),
            "constructor transfers its cleanup resources"
        );
        let reader = session.get_reader();
        let output = Arc::new(parking_lot::Mutex::new(Vec::<u8>::new()));
        let received = output.clone();
        let (ended, eof) = std::sync::mpsc::channel::<Result<(), String>>();
        let drain = thread::spawn(move || {
            let mut bytes = [0u8; 4096];
            loop {
                match super::read_from_reader(&reader, &mut bytes) {
                    Ok(0) => {
                        let _ = ended.send(Ok(()));
                        break;
                    }
                    Ok(n) => received.lock().extend_from_slice(&bytes[..n]),
                    Err(error) => {
                        let _ = ended.send(Err(error.to_string()));
                        break;
                    }
                }
            }
        });
        let await_marker = |marker: &str, assertion: &str| {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                if String::from_utf8_lossy(&output.lock()).contains(marker) {
                    break;
                }
                assert!(
                    session.is_alive(),
                    "{assertion}: child exited; output={:?}",
                    String::from_utf8_lossy(&output.lock())
                );
                assert!(
                    Instant::now() < deadline,
                    "{assertion}: marker={marker}; output={:?}",
                    String::from_utf8_lossy(&output.lock())
                );
                thread::sleep(Duration::from_millis(10));
            }
        };
        await_marker("SYNTHETIC_READY", "synthetic child is ready for input");
        let child_pid: u32 = fs::read_to_string(&pid_file).unwrap().parse().unwrap();
        let raw = unsafe { OpenProcess(0x0010_1001, 0, child_pid) };
        assert!(!raw.is_null(), "synthetic child image handle exists");
        let child = unsafe { OwnedHandle::from_raw_handle(raw) };
        assert_eq!(
            image(&child),
            shell.canonicalize().unwrap(),
            "absolute synthetic shell image is selected"
        );
        let raw = unsafe { OpenProcess(0x0010_1001, 0, session.child_pid.unwrap()) };
        assert!(!raw.is_null(), "root image handle exists");
        let root = unsafe { OwnedHandle::from_raw_handle(raw) };
        assert_eq!(
            image(&root),
            system.join("cmd.exe").canonicalize().unwrap(),
            "batch launcher image is selected"
        );
        session
            .write(b"hello synthetic\r")
            .expect("input write succeeds");
        await_marker(
            "SYNTHETIC_ECHO:hello synthetic",
            "written input is echoed through the real reader",
        );
        session.resize(103, 31).expect("resize request succeeds");
        let resize_deadline = Instant::now() + Duration::from_secs(15);
        loop {
            session.write(b"size\r").unwrap();
            if String::from_utf8_lossy(&output.lock()).contains("SYNTHETIC_SIZE_103x31") {
                break;
            }
            assert!(
                Instant::now() < resize_deadline,
                "resize reaches the synthetic child; output={:?}",
                String::from_utf8_lossy(&output.lock())
            );
            thread::sleep(Duration::from_millis(20));
        }
        no_visible_descendants(&[session.child_pid.unwrap(), child_pid]);
        session.write(&[3]).expect("Ctrl+C write succeeds");
        await_marker("SYNTHETIC_CTRL_C_OK", "Ctrl+C reaches the synthetic child");
        let before_exit = output.lock().len();
        session.write(b"exit\r").unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while session.is_alive() {
            assert!(
                Instant::now() < deadline,
                "synthetic child exits after command"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            session.unexpected_exit(),
            Some(37),
            "synthetic exit code is reported"
        );
        assert!(
            matches!(eof.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)),
            "reader waits for master close"
        );
        let closing = session.clone();
        let (closed, close_done) = std::sync::mpsc::channel();
        let close = thread::spawn(move || {
            closing.release_master();
            let _ = closed.send(());
        });
        close_done
            .recv_timeout(Duration::from_secs(10))
            .expect("master close completes while reader drains");
        close.join().expect("master close worker joins");
        eof.recv_timeout(Duration::from_secs(10))
            .expect("reader reaches EOF after master close")
            .expect("reader closes without an IO error");
        drain.join().expect("output drain worker joins");
        let output = output.lock();
        assert!(
            String::from_utf8_lossy(&output).contains("SYNTHETIC_DRAIN_END"),
            "final child output drains before EOF"
        );
        assert!(
            output.len().saturating_sub(before_exit) > 8192,
            "final drain exceeds one pipe buffer"
        );
        eprintln!("terminal_contract input=true resize=103x31 ctrl_c=true exit_code=37 eof_after_close=true drained_bytes={} visible_windows=0", output.len());
    }

    #[cfg(windows)]
    #[test]
    fn windows_pty_command_env_gets_refreshed_path_only_on_miss() {
        use std::ffi::OsStr;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let existing_dir = tempfile::tempdir().unwrap();
        let refreshed_dir = tempfile::tempdir().unwrap();
        let existing_cli = existing_dir.path().join("claude.CMD");
        let new_cli = refreshed_dir.path().join("agy.CMD");
        std::fs::write(&existing_cli, "@echo off\r\n").unwrap();
        std::fs::write(&new_cli, "@echo off\r\n").unwrap();

        let pathext = Some(OsStr::new(".EXE;.CMD"));
        let refresh_calls = AtomicUsize::new(0);

        let (hit_batch, hit_path) = super::PtySession::prepare_windows_batch_with(
            "claude",
            &["--version"],
            Some(existing_dir.path().as_os_str()),
            pathext,
            || {
                refresh_calls.fetch_add(1, Ordering::SeqCst);
                Some(refreshed_dir.path().as_os_str().to_os_string())
            },
        );
        assert!(hit_path.is_none());
        assert_eq!(hit_batch, "@echo off\r\nclaude --version");
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 0);

        let (miss_batch, miss_path) = super::PtySession::prepare_windows_batch_with(
            "agy",
            &["--version"],
            Some(existing_dir.path().as_os_str()),
            pathext,
            || {
                refresh_calls.fetch_add(1, Ordering::SeqCst);
                Some(refreshed_dir.path().as_os_str().to_os_string())
            },
        );
        assert_eq!(
            miss_batch,
            format!("@echo off\r\n\"{}\" --version", new_cli.display())
        );
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
        let child_paths: Vec<_> =
            std::env::split_paths(&miss_path.expect("child PATH set")).collect();
        assert_eq!(child_paths.first(), Some(&refreshed_dir.path().to_path_buf()));
        assert!(child_paths.contains(&existing_dir.path().to_path_buf()));
    }

    #[cfg(windows)]
    #[test]
    fn windows_pty_batch_uses_quoted_resolved_path_on_refresh_hit() {
        use std::ffi::OsStr;

        let empty_dir = tempfile::tempdir().unwrap();
        let refreshed_root = tempfile::tempdir().unwrap();
        let refreshed_dir = refreshed_root.path().join("refreshed bin");
        std::fs::create_dir_all(&refreshed_dir).unwrap();
        let resolved_cli = refreshed_dir.join("agy.CMD");
        std::fs::write(&resolved_cli, "@echo off\r\n").unwrap();

        let (batch_content, refreshed_path) = super::PtySession::prepare_windows_batch_with(
            "agy",
            &["--model", "hello world"],
            Some(empty_dir.path().as_os_str()),
            Some(OsStr::new(".EXE;.CMD")),
            || Some(refreshed_dir.as_os_str().to_os_string()),
        );

        assert!(resolved_cli.is_absolute());
        assert_eq!(
            batch_content,
            format!(
                "@echo off\r\n\"{}\" --model \"hello world\"",
                resolved_cli.display()
            )
        );
        assert!(refreshed_path.is_some());
    }

}
