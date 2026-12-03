//! CLI Adapter module - normalizes different AI agent CLIs behind a common trait.
//!
//! This module provides the `CliAdapter` trait for abstracting CLI-specific
//! behavior such as command building, signal detection, and bootstrap prompts.

mod antigravity;
mod claude_code;
mod codex;
mod cursor;
pub mod wsl;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub use antigravity::{agy_spawn_env, AntigravityAdapter, AGY_DISABLE_AUTO_UPDATE_ENV};
pub use claude_code::ClaudeCodeAdapter;
pub use codex::CodexAdapter;
pub use cursor::CursorAdapter;

/// Valid CLI names allowed in the system.
pub const VALID_CLIS: &[&str] = &["claude", "codex", "cursor", "antigravity"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GuardVendor {
    Claude,
    Codex,
    Agy,
}

impl GuardVendor {
    fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }
}

/// Launch information resolved by the app before any managed child starts.
pub(crate) struct GuardSpawn<'a> {
    pub session: &'a str,
    pub seat: &'a str,
    pub state_dir: &'a Path,
    pub cwd: &'a Path,
    pub worktree: Option<&'a Path>,
    pub project_of: &'a dyn Fn(&str) -> Option<PathBuf>,
    pub store_dir: &'a Path,
    pub agy_settings_overlay: Option<&'a serde_json::Map<String, serde_json::Value>>,
    pub api_port: Option<u16>,
}

pub(crate) struct TrustedGuardArgs {
    vendor: GuardVendor,
    argv: Vec<String>,
}

impl TrustedGuardArgs {
    pub(crate) fn for_transport(&self, vendor: GuardVendor) -> Result<&[String], String> {
        if self.vendor != vendor {
            return Err("Tool guard attachment does not match the selected transport".into());
        }
        Ok(&self.argv)
    }
}

pub(crate) struct GuardAttachment<'a> {
    pub caller_args: Vec<&'a str>,
    pub trusted: Option<TrustedGuardArgs>,
}

impl GuardAttachment<'_> {
    pub(crate) fn pty_args(&self) -> Vec<&str> {
        self.trusted.iter().flat_map(|guard| guard.argv.iter().map(String::as_str))
            .chain(self.caller_args.iter().copied()).collect()
    }
}

struct GuardHook<'a> {
    executable: &'a str,
    args: [&'a str; 9],
}

impl GuardHook<'_> {
    fn words(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.executable).chain(self.args.iter().copied())
    }
}

/// Prepare the hook before spawning. Protocol transports consume the trusted arguments separately.
pub(crate) fn guard_attachment<'a>(
    cli: &str,
    args: &[&'a str],
    spec: &GuardSpawn<'_>,
) -> Result<GuardAttachment<'a>, String> {
    prepare_guard(cli, args, spec, crate::guard::launch_mode(), packaged_guard)
        .map_err(|error| format!("Cannot start managed seat {} with tool guard: {error}", spec.seat))
}

fn cli_stem(cli: &str) -> String {
    Path::new(cli)
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

pub(crate) fn validate_guard_cli(cli: &str, mode: crate::guard::GuardMode) -> Result<(), String> {
    guard_vendor(&cli_stem(cli), mode).map(|_| ())
}

fn guard_vendor(stem: &str, mode: crate::guard::GuardMode) -> Result<Option<GuardVendor>, String> {
    let vendor = match stem {
        "claude" => Some(GuardVendor::Claude),
        "codex" => Some(GuardVendor::Codex),
        "agy" | "antigravity" => Some(GuardVendor::Agy),
        _ => None,
    };
    if mode == crate::guard::GuardMode::Enabled && vendor.is_none() {
        return Err(match stem {
            "cursor" | "wsl" => "Cursor has no supported PreToolUse attachment while the tool guard is enabled",
            _ => "this CLI has no supported PreToolUse attachment",
        }.into());
    }
    Ok(vendor)
}

fn prepare_guard<'a>(
    cli: &str,
    args: &[&'a str],
    spec: &GuardSpawn<'_>,
    mode: crate::guard::GuardMode,
    locate: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<GuardAttachment<'a>, String> {
    let stem = cli_stem(cli);
    if !spec.state_dir.is_absolute() {
        return Err("the session state path must be absolute".into());
    }
    let vendor = guard_vendor(&stem, mode)?;
    if mode == crate::guard::GuardMode::Disabled {
        let vendor_name = match vendor {
            Some(vendor) => vendor.name(),
            None => stem.as_str(),
        };
        record_guard_spawn(spec, vendor_name, mode)?;
        return Ok(GuardAttachment { caller_args: args.to_vec(), trusted: None });
    }
    let vendor = vendor.expect("enabled guard has a supported vendor");
    let guard = locate()?;
    let executable = guard.to_str().ok_or("tool guard executable path is not UTF-8")?;
    let state = spec.state_dir.to_str().ok_or("session state path is not UTF-8")?;
    guard_self_test(&guard)?;
    crate::guard::provision_for_launch(
        spec.state_dir,
        spec.seat,
        spec.worktree,
        &guard,
        spec.api_port,
    )
    .map_err(|error| format!("could not provision tool guard state: {error}"))?;
    let hook = GuardHook {
        executable,
        args: ["hook", "--vendor", vendor.name(), "--session", spec.session,
            "--seat", spec.seat, "--state-dir", state],
    };
    let (caller_args, argv) = match vendor {
        GuardVendor::Claude => claude_code::guard_args(args, spec, &hook)?,
        GuardVendor::Codex => codex::guard_args(args, &hook)?,
        GuardVendor::Agy => antigravity::guard_args(args, spec, &hook)?,
    };
    record_guard_spawn(spec, vendor.name(), mode)?;
    Ok(GuardAttachment { caller_args, trusted: Some(TrustedGuardArgs { vendor, argv }) })
}

fn record_guard_spawn(
    spec: &GuardSpawn<'_>,
    vendor: &str,
    mode: crate::guard::GuardMode,
) -> Result<(), String> {
    use crate::guard::ledger::{self, DecisionClass, DecisionRow, GuardDecision};

    let (reason, summary) = match mode {
        crate::guard::GuardMode::Enabled => ("guard_enabled_at_launch", "managed guard attachment"),
        crate::guard::GuardMode::Disabled => ("guard_disabled_at_launch", "operator launch override"),
    };
    ledger::append(spec.state_dir, &DecisionRow {
        surface: ledger::SURFACE.into(),
        ts: ledger::timestamp(),
        session: spec.session.into(),
        seat: spec.seat.into(),
        vendor: vendor.into(),
        tool: "seat_spawn".into(),
        input_summary: summary.into(),
        decision: GuardDecision::Allow,
        reason_code: reason.into(),
        rule_id: "managed_spawn_v1".into(),
        class: DecisionClass::Routine,
        // For a seat_spawn record, call_id is the spawn incarnation, not a tool call.
        call_id: Some(uuid::Uuid::new_v4().to_string()),
        scope: None,
        write_scope: None,
        subagent_id: None,
        conversation_id: None,
        profile: None,
        tier: None,
    }).map_err(|error| format!("could not record the managed guard spawn: {error}"))
}

fn packaged_guard() -> Result<PathBuf, String> {
    let app = std::env::current_exe().map_err(|error| format!("could not locate the app: {error}"))?;
    let name = if cfg!(windows) { "hive-guard.exe" } else { "hive-guard" };
    Ok(app.with_file_name(name))
}

fn guard_self_test(executable: &Path) -> Result<(), String> {
    use std::process::{Command, Stdio};

    if !executable.is_absolute() || !executable.is_file() {
        return Err("packaged tool guard executable is missing".into());
    }
    let mut command = Command::new(executable);
    command.arg("self-test").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    crate::process::hide_std_console_window(&mut command);
    let mut child = command.spawn().map_err(|error| format!("could not run tool guard self-test: {error}"))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let status = child.try_wait();
        match status {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("tool guard self-test failed ({status})")),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            status => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(match status {
                    Err(error) => format!("could not wait for tool guard self-test: {error}"),
                    _ => "tool guard self-test timed out".into(),
                });
            }
        }
    }
}

type Settings = serde_json::Map<String, serde_json::Value>;

fn take_settings<'a>(args: &[&'a str], cwd: &Path) -> Result<(Vec<&'a str>, Settings), String> {
    let mut remaining = Vec::with_capacity(args.len());
    let mut setting = None;
    let mut args = args.iter().copied();
    while let Some(arg) = args.next() {
        if arg == "--" {
            remaining.push(arg);
            remaining.extend(args);
            break;
        }
        let value = if arg == "--settings" {
            Some(args.next().filter(|value| !value.starts_with("--"))
                .ok_or("--settings needs a value")?)
        } else {
            arg.strip_prefix("--settings=")
        };
        if let Some(value) = value {
            if value.is_empty() || setting.replace(value).is_some() {
                return Err("provide one nonempty --settings value for a guarded launch".into());
            }
        } else {
            remaining.push(arg);
        }
    }
    let Some(setting) = setting else { return Ok((remaining, Settings::new())); };
    let from_file;
    let raw = if setting.trim_start().starts_with('{') {
        setting
    } else {
        from_file = std::fs::read_to_string(cwd.join(setting))
            .map_err(|error| format!("could not read caller --settings ({:?})", error.kind()))?;
        from_file.trim_start_matches('\u{feff}')
    };
    let object = serde_json::from_str(raw).map_err(|_| "caller --settings must contain a JSON object")?;
    Ok((remaining, object))
}

fn write_settings(path: &Path, settings: &Settings) -> Result<(), String> {
    let parent = path.parent().ok_or("guard settings path has no parent directory")?;
    let write = || -> std::io::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&mut file, settings)?;
        file.persist(path).map_err(|error| error.error)?;
        Ok(())
    };
    write().map_err(|error| format!("could not write the per-seat guard settings: {error}"))
}

/// Unvalidated default spacing between a PTY payload and its discrete Enter write.
///
/// Under load, measured payload/Enter separations of 1.2-2.7 s failed twice,
/// while roughly 4-5 s succeeded twice and 65 s succeeded once. Agent busy
/// state was uncontrolled, so those observations do not justify replacing the
/// compiled 50 ms default with another guess.
pub const DEFAULT_PTY_SUBMIT_GAP: Duration = Duration::from_millis(50);

/// Submit timing selected for one PTY session.
///
/// Adapter identity stays explicit even while all adapters retain the same
/// unvalidated default, so later measured tuning remains adapter-local.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtySubmitPolicy {
    pub adapter: Option<&'static str>,
    pub default_gap: Duration,
}

/// Measured outcome of one PTY submit: what was actually written, not what was requested.
///
/// `payload_bytes_written` counts the sanitized payload bytes delivered inside the
/// bracketed-paste envelope (framing markers excluded); it is zero for a bare-Enter
/// submit. `submit_bytes_written` counts the discrete Enter write itself (#256 replaced
/// the constant-by-construction receipt values with these).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtySubmitResult {
    pub payload_bytes_written: usize,
    pub submit_bytes_written: usize,
}

/// Resolve the policy from the executable that is actually handed to the PTY.
/// Cursor launches through `wsl` and Antigravity through `agy`, so those
/// executables are normalized back to their adapters instead of silently using
/// the unknown-command fallback.
pub fn pty_submit_policy(command: &str) -> PtySubmitPolicy {
    let executable = command
        .rsplit(|character| character == '/' || character == '\\')
        .next()
        .unwrap_or(command)
        .to_ascii_lowercase();
    let executable = executable.strip_suffix(".exe").unwrap_or(&executable);
    let adapter_name = if executable == "wsl" {
        Some("cursor")
    } else if executable == "agy" {
        Some("antigravity")
    } else {
        VALID_CLIS
            .iter()
            .copied()
            .find(|candidate| *candidate == executable)
    };

    let Some(adapter_name) = adapter_name else {
        return PtySubmitPolicy {
            adapter: None,
            default_gap: DEFAULT_PTY_SUBMIT_GAP,
        };
    };
    let adapter = get_adapter(adapter_name)
        .expect("every VALID_CLIS entry must have a matching adapter implementation");
    PtySubmitPolicy {
        adapter: Some(adapter.cli_name()),
        default_gap: adapter.pty_submit_gap(),
    }
}

/// Validate a CLI name against the allowlist.
pub fn is_valid_cli(cli: &str) -> bool {
    VALID_CLIS.contains(&cli)
}

/// Specification for launching an agent process.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentLaunchSpec {
    /// CLI name (e.g., "claude", "codex")
    pub cli: String,
    /// Canonical model identifier (e.g., "opus", "gpt-6.2-sol"). Ignored by adapters whose
    /// CLI does not accept a model flag.
    pub model: Option<String>,
    /// Additional CLI flags
    pub flags: Vec<String>,
    /// Working directory for the process
    pub cwd: PathBuf,
    /// Environment variables to set
    pub env: HashMap<String, String>,
    /// Prompt file path (for file-based prompts)
    pub prompt_file: Option<PathBuf>,
    /// Inline task prompt (for solo mode)
    pub inline_task: Option<String>,
    /// Opaque extra settings for the managed agy seat's single trust overlay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_settings_overlay: Option<serde_json::Map<String, serde_json::Value>>,
    /// Agent role for context
    pub role: String,
    /// Agent label for display
    pub label: Option<String>,
}

/// Command ready for execution.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LaunchCommand {
    /// Binary to execute
    pub binary: String,
    /// Arguments to pass
    pub args: Vec<String>,
    /// Environment variables
    pub env: HashMap<String, String>,
    /// Working directory
    pub cwd: PathBuf,
}

impl LaunchCommand {
    /// Create a new launch command.
    pub fn new(binary: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            args: Vec::new(),
            env: HashMap::new(),
            cwd: cwd.into(),
        }
    }

    /// Add an argument.
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Add multiple arguments.
    pub fn args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Set an environment variable.
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    /// Add multiple environment variables.
    pub fn envs(
        mut self,
        envs: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Self {
        self.env
            .extend(envs.into_iter().map(|(k, v)| (k.into(), v.into())));
        self
    }
}

/// Signal detected from CLI output indicating agent status.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum AgentSignal {
    /// Agent completed its task successfully
    Completed,
    /// Agent encountered an error
    Failed { message: String },
    /// Agent is waiting for user input
    WaitingInput,
    /// Agent made a tool call (action taken)
    ToolCall { tool: String },
    /// Agent is processing/thinking
    Processing,
}

/// Context for building bootstrap prompts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootstrapContext {
    /// Session ID
    pub session_id: String,
    /// Agent ID
    pub agent_id: String,
    /// Agent role
    pub role: String,
    /// Task file path
    pub task_file: Option<PathBuf>,
    /// Project path
    pub project_path: PathBuf,
    /// Additional context variables
    pub variables: HashMap<String, String>,
}

/// Trait for CLI adapter implementations.
///
/// Each AI agent CLI (Claude, Codex, etc.) has different:
/// - Command-line flags for auto-approve and model selection
/// - Output formats and status signals
/// - Bootstrap prompt conventions
///
/// This trait normalizes these differences behind a common interface.
pub trait CliAdapter: Send + Sync {
    /// Returns the CLI name (e.g., "claude", "codex").
    fn cli_name(&self) -> &'static str;

    /// Builds the launch command for the agent.
    fn build_launch_command(&self, spec: &AgentLaunchSpec) -> LaunchCommand;

    /// Detects status signals from CLI output lines.
    /// Returns None if the line doesn't indicate a status change.
    fn detect_status_signal(&self, line: &str) -> Option<AgentSignal>;

    /// Builds a bootstrap prompt for the agent.
    fn build_bootstrap_prompt(&self, context: &BootstrapContext) -> String;

    /// Returns the auto-approve flag for this CLI, if any.
    fn auto_approve_flag(&self) -> Option<&'static str> {
        None
    }

    /// Returns the model flag for this CLI, if any.
    fn model_flag(&self) -> Option<&'static str> {
        None
    }

    /// Returns the prompt flag for this CLI, if any.
    fn prompt_flag(&self) -> Option<&'static str> {
        None
    }

    /// Default payload-to-Enter spacing for this adapter's interactive PTY.
    fn pty_submit_gap(&self) -> Duration {
        DEFAULT_PTY_SUBMIT_GAP
    }
}

/// Get the appropriate adapter for a CLI name.
pub fn get_adapter(cli: &str) -> Result<Box<dyn CliAdapter>, String> {
    match cli {
        "claude" => Ok(Box::new(ClaudeCodeAdapter)),
        "codex" => Ok(Box::new(CodexAdapter)),
        "cursor" => Ok(Box::new(CursorAdapter)),
        "antigravity" => Ok(Box::new(AntigravityAdapter)),
        _ => Err(format!("Unknown CLI adapter: {}", cli)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard_spec<'a>(root: &'a Path, project_of: &'a dyn Fn(&str) -> Option<PathBuf>) -> GuardSpawn<'a> {
        GuardSpawn {
            session: "00000000-0000-4000-8000-000000000484",
            seat: "00000000-0000-4000-8000-000000000484-worker-1",
            state_dir: root,
            cwd: root,
            worktree: None,
            project_of,
            store_dir: root,
            agy_settings_overlay: None,
            api_port: None,
        }
    }

    fn fixture_hook() -> GuardHook<'static> {
        GuardHook {
            executable: "tool dir/hive-guard",
            args: ["hook", "--vendor", "fixture", "--session", "fixture-session",
                "--seat", "fixture-seat", "--state-dir", "state dir"],
        }
    }

    #[test]
    fn guard_refuses_missing_or_unusable_binary_and_unsupported_cli() {
        use crate::guard::GuardMode;
        let temp = tempfile::tempdir().unwrap();
        let spec = guard_spec(temp.path(), &|_| None);
        let exe = temp.path().join("hive-guard.exe");
        let error = prepare_guard("claude", &[], &spec, GuardMode::Enabled, || Ok(exe.clone()))
            .err().unwrap();
        assert!(error.contains("executable is missing"));
        std::fs::write(&exe, b"not an executable").unwrap();
        let error = prepare_guard("claude", &[], &spec, GuardMode::Enabled, || Ok(exe))
            .err().unwrap();
        assert!(error.contains("could not run tool guard self-test"));
        let error = prepare_guard("cursor", &[], &spec, GuardMode::Enabled, || panic!("unsupported CLI"))
            .err().unwrap();
        assert!(error.contains("no supported PreToolUse attachment"));
        assert!(!temp.path().join(crate::guard::POLICY_FILE).exists());
    }

    #[test]
    fn cursor_guard_validation_matches_managed_spawn_preparation() {
        use crate::guard::GuardMode;
        let temp = tempfile::tempdir().unwrap();
        let spec = guard_spec(temp.path(), &|_| None);
        let validation = validate_guard_cli("cursor", GuardMode::Enabled).unwrap_err();
        let preparation = prepare_guard("wsl.exe", &[], &spec, GuardMode::Enabled, || {
            panic!("Cursor must be rejected before locating the executable")
        }).err().unwrap();
        assert_eq!(validation, preparation);
        assert!(validation.contains("Cursor"));
        assert!(validate_guard_cli("cursor", GuardMode::Disabled).is_ok());
        assert!(prepare_guard("wsl.exe", &[], &spec, GuardMode::Disabled, || {
            panic!("operator guard-off path does not locate the executable")
        }).is_ok());
    }

    #[test]
    fn guard_disabled_spawn_is_ledgered_without_a_self_test() {
        use crate::guard::GuardMode;
        let temp = tempfile::tempdir().unwrap();
        let spec = guard_spec(temp.path(), &|_| None);
        let args = ["--model", "opus"];
        let result = prepare_guard("claude", &args, &spec, GuardMode::Disabled, || panic!("operator override"))
            .unwrap();
        assert!(result.trusted.is_none());
        assert_eq!(result.pty_args(), args);
        let row = std::fs::read_to_string(temp.path().join("judgments").join(crate::guard::ledger::LEDGER_FILE)).unwrap();
        let row: serde_json::Value = serde_json::from_str(&row).unwrap();
        assert_eq!(row["tool"], "seat_spawn");
        assert_eq!(row["reason_code"], "guard_disabled_at_launch");
    }

    #[test]
    fn guard_claude_keeps_one_settings_flag_and_caller_hooks() {
        let temp = tempfile::tempdir().unwrap();
        let spec = guard_spec(temp.path(), &|_| None);
        let original = r#"{"model":"opus","hooks":{"PreToolUse":[{"matcher":"Read","hooks":[{"type":"command","command":"original"}]}]}}"#;
        let input = temp.path().join("caller.json");
        std::fs::write(&input, original).unwrap();
        let supplied = ["--settings", "caller.json", "prompt"];
        for (args, expected_hooks) in [(&["prompt"][..], 1), (&supplied[..], 2)] {
            let (caller_args, argv) = claude_code::guard_args(args, &spec, &fixture_hook()).unwrap();
            let attached = GuardAttachment { caller_args, trusted: Some(TrustedGuardArgs { argv, vendor: GuardVendor::Claude }) };
            let flags = attached.pty_args();
            assert_eq!([flags[0], flags[2]], ["--settings", "prompt"]);
            let merged: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(flags[1]).unwrap()).unwrap();
            let hooks = merged["hooks"]["PreToolUse"].as_array().unwrap();
            assert_eq!(hooks.len(), expected_hooks);
            assert_eq!(hooks.last().unwrap()["hooks"][0]["args"][0], "hook");
            if expected_hooks == 2 {
                assert_eq!(merged["model"], "opus");
                assert_eq!(hooks[0]["hooks"][0]["command"], "original");
            }
        }
        assert_eq!(std::fs::read_to_string(input).unwrap(), original);
        assert!(claude_code::guard_args(&["--bare"], &spec, &fixture_hook()).is_err());
    }

    #[test]
    fn guard_codex_config_is_valid_toml_and_preserves_unrelated_flags() {
        let args = ["-c", "model_reasoning_effort=\"high\"", "prompt"];
        let (caller, hook) = codex::guard_args(&args, &fixture_hook()).unwrap();
        assert_eq!(caller, args);
        assert_eq!(&hook[..2], &["--dangerously-bypass-hook-trust", "-c"]);
        assert_eq!(&hook[3..], &["-c", "features.hooks=true"]);
        let config: toml::Table = toml::from_str(&hook[2]).unwrap();
        let entry = &config["hooks"]["PreToolUse"][0];
        assert_eq!(entry["matcher"].as_str(), Some("*"));
        assert_eq!(entry["hooks"][0]["timeout"].as_integer(), Some(20));
        assert!(entry["hooks"][0]["command"].as_str().unwrap().contains("tool dir/hive-guard"));
        assert!(codex::guard_args(&["--config=hooks.PreToolUse=[]"], &fixture_hook()).is_err());
        assert!(codex::guard_args(&["--disable", "hooks"], &fixture_hook()).is_err());
    }

    #[test]
    fn guard_agy_keeps_one_overlay_and_checks_hook_file_on_restart() {
        use sha2::{Digest, Sha256};

        let temp = tempfile::tempdir().unwrap();
        let spec = guard_spec(temp.path(), &|_| None);
        let (project, cwd) = crate::cli::folder_trust::managed_worktree_fixture(
            temp.path(), "repo", spec.session, "worker-1",
        );
        let recorded = |id: &str| (id == spec.session).then(|| project.clone());
        let extra = serde_json::json!({"orchestrator": {"style": "planner"}});
        let spec = GuardSpawn { cwd: &cwd, worktree: Some(&cwd), project_of: &recorded, agy_settings_overlay: extra.as_object(), ..spec };
        let caller = ["--settings={\"verbosity\":\"normal\"}", "-i", "prompt"];
        let (args, attached) = antigravity::guard_args(&caller, &spec, &fixture_hook()).unwrap();
        assert_eq!(args, ["-i", "prompt"]);
        assert_eq!(
            [attached[0].as_str(), attached[2].as_str(), attached[4].as_str()],
            ["--settings", "--add-dir", "--add-dir"]
        );
        assert_eq!(Path::new(&attached[3]), cwd);
        let settings: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&attached[1]).unwrap()).unwrap();
        assert_eq!(settings["orchestrator"], extra["orchestrator"]);
        assert_eq!(settings["verbosity"], "normal");
        assert_eq!(settings["trustedWorkspaces"], serde_json::json!([cwd, attached[5]]));
        let hook_path = Path::new(&attached[5]).join(".agents").join("hooks.json");
        let ownership_path = hook_path.with_file_name("hooks.sha256");
        let metadata = hook_path.metadata().unwrap();
        assert!(metadata.permissions().readonly());
        let original_bytes = std::fs::read(&hook_path).unwrap();
        let original: serde_json::Value = serde_json::from_slice(&original_bytes).unwrap();
        assert_eq!(original["hive-tool-guard"]["PreToolUse"][0]["matcher"], "*");
        assert_eq!(
            std::fs::read_to_string(&ownership_path).unwrap(),
            format!("{:x}", Sha256::digest(&original_bytes))
        );
        let (_, without_caller_settings) = antigravity::guard_args(&["-i", "prompt"], &spec, &fixture_hook()).unwrap();
        assert_eq!(without_caller_settings, attached);
        let written: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&attached[1]).unwrap()).unwrap();
        assert_eq!(written["orchestrator"], extra["orchestrator"]);
        assert!(written.get("verbosity").is_none());
        let mut changed_hook = fixture_hook();
        changed_hook.executable = "different tool";
        let (restarted_args, restarted_attachment) =
            antigravity::guard_args(&caller, &spec, &changed_hook).unwrap();
        assert_eq!(restarted_args, args);
        assert_eq!(restarted_attachment, attached);
        let mut expected = original;
        let command = &mut expected["hive-tool-guard"]["PreToolUse"][0]["hooks"][0]["command"];
        *command = serde_json::json!(command
            .as_str()
            .unwrap()
            .replace(fixture_hook().executable, changed_hook.executable));
        let rotated = std::fs::read(&hook_path).unwrap();
        assert_ne!(rotated, original_bytes);
        assert_eq!(rotated, serde_json::to_vec(&expected).unwrap());
        assert!(hook_path.metadata().unwrap().permissions().readonly());
        let rotated_digest = format!("{:x}", Sha256::digest(&rotated));
        assert_eq!(std::fs::read_to_string(&ownership_path).unwrap(), rotated_digest);

        let inside_worktree = GuardSpawn { state_dir: &cwd, ..spec };
        assert!(antigravity::guard_args(&caller, &inside_worktree, &fixture_hook()).is_err());

        #[cfg(windows)]
        {
            let mut permissions = hook_path.metadata().unwrap().permissions();
            permissions.set_readonly(false);
            std::fs::set_permissions(&hook_path, permissions).unwrap();
        }
        std::fs::remove_file(&hook_path).unwrap();
        let foreign = br#"{"foreign-hook":{}}"#;
        std::fs::write(&hook_path, foreign).unwrap();
        assert!(antigravity::guard_args(&caller, &spec, &changed_hook).is_err());
        assert_eq!(std::fs::read(&hook_path).unwrap(), foreign);
        assert_eq!(std::fs::read_to_string(&ownership_path).unwrap(), rotated_digest);

        #[cfg(windows)]
        {
            let mut permissions = ownership_path.metadata().unwrap().permissions();
            permissions.set_readonly(false);
            std::fs::set_permissions(&ownership_path, permissions).unwrap();
        }
        std::fs::remove_file(&ownership_path).unwrap();
        std::fs::write(&hook_path, &original_bytes).unwrap();
        assert!(antigravity::guard_args(&caller, &spec, &changed_hook).is_err());
        assert_eq!(std::fs::read(&hook_path).unwrap(), original_bytes);
    }

    #[test]
    fn guard_codex_rejects_unsafe_hook_arguments() {
        for word in ["path\"part", "path%part", "path!part", "path'''part", "path\npart"] {
            let mut hook = fixture_hook();
            hook.executable = word;
            assert!(codex::guard_args(&[], &hook).is_err(), "{word:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn guard_codex_override_round_trips_through_a_windows_batch() {
        use std::process::{Command, Stdio};

        let mut hook = fixture_hook();
        hook.executable = r"C:\Code & Tools\O'Brien\hive-guard.exe";
        let (_, args) = codex::guard_args(&[], &hook).unwrap();
        let config = &args[2];
        assert!(!config.contains('"'));
        assert!(config.contains('&'));
        // Same wrapping rule as PtySession::create_batch_content. With no
        // internal quotes, every ampersand stays inside this one quoted arg.
        let wrapped = format!("\"{}\"", config.replace('"', "\\\""));
        assert_eq!(wrapped.matches('"').count(), 2);
        let parsed: toml::Table = toml::from_str(config).unwrap();
        assert!(parsed["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
            .as_str().unwrap().contains(r"O''Brien\hive-guard.exe"));
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("probe.cmd"), format!("@echo off\r\necho {wrapped}\r\n")).unwrap();
        let cmd = PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot"))
            .join("System32").join("cmd.exe");
        let mut process = Command::new(cmd);
        // Absolute script path: cmd.exe skips the current directory when
        // NoDefaultCurrentDirectoryInExePath is set (agent shells set it).
        let script = temp.path().join("probe.cmd");
        process.arg("/D").arg("/V:OFF").arg("/C").arg(&script)
            .current_dir(temp.path()).stdin(Stdio::null())
            .stdout(Stdio::piped()).stderr(Stdio::piped());
        crate::process::hide_std_console_window(&mut process);
        let output = process.output().unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim_end(), wrapped);
    }

    #[cfg(windows)]
    #[test]
    fn guard_agy_refuses_a_junctioned_session_worktrees_directory() {
        use std::os::windows::process::CommandExt;
        let temp = tempfile::tempdir().unwrap();
        let base = guard_spec(temp.path(), &|_| None);
        let (project, cwd) = crate::cli::folder_trust::managed_worktree_fixture(
            temp.path(), "repo", base.session, "worker-1",
        );
        let state_dir = project.join(".hive-manager").join(base.session);
        std::fs::create_dir_all(&state_dir).unwrap();
        // Move the session's worktrees elsewhere and leave a junction in their place.
        let session_worktrees = cwd.parent().unwrap().to_path_buf();
        let moved = temp.path().join("elsewhere");
        std::fs::rename(&session_worktrees, &moved).unwrap();
        let out = std::process::Command::new("cmd.exe")
            .args(["/c", "mklink", "/J", &session_worktrees.to_string_lossy(), &moved.to_string_lossy()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .creation_flags(0x0800_0000)
            .output()
            .unwrap();
        assert!(out.status.success(), "mklink /J: {}", String::from_utf8_lossy(&out.stderr));
        let recorded = |id: &str| (id == base.session).then(|| project.clone());
        let spec = GuardSpawn {
            cwd: &cwd, worktree: Some(&cwd), state_dir: &state_dir, project_of: &recorded, ..base
        };
        let error = antigravity::guard_args(&["-i", "prompt"], &spec, &fixture_hook()).unwrap_err();
        assert!(error.contains("redirected"), "{error}");
        assert!(!moved.join(crate::guard::AGY_HOOK_DIR).exists());
    }

    #[test]
    fn guard_agy_trusts_verified_shared_primary_and_keeps_project_root_consent() {
        let temp = tempfile::tempdir().unwrap();
        let base = guard_spec(temp.path(), &|_| None);
        let (project, primary) = crate::cli::folder_trust::managed_worktree_fixture(
            temp.path(), "repo", base.session, "primary",
        );
        let state_dir = project.join(".hive-manager").join(base.session);
        std::fs::create_dir_all(&state_dir).unwrap();
        let recorded = |id: &str| (id == base.session).then(|| project.clone());
        let extra = serde_json::json!({"orchestrator": {"style": "planner"}});
        let queen = format!("{}-queen", base.session);
        for (seat, cwd, worktree) in [
            (base.seat, primary.as_path(), Some(primary.as_path())),
            (queen.as_str(), project.as_path(), None),
        ] {
            let spec = GuardSpawn {
                seat, cwd, worktree, state_dir: &state_dir, project_of: &recorded,
                agy_settings_overlay: extra.as_object(), ..base
            };
            let (_, flags) = antigravity::guard_args(&["-i", "prompt"], &spec, &fixture_hook()).unwrap();
            assert_eq!(flags.iter().filter(|arg| *arg == "--settings").count(), 1);
            assert_eq!(flags[2], "--add-dir");
            assert_eq!(Path::new(&flags[3]), cwd);
            assert_eq!(flags[4], "--add-dir");
            let hook_dir = &flags[5];
            let settings: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&flags[1]).unwrap()).unwrap();
            assert_eq!(settings["orchestrator"], extra["orchestrator"]);
            let mut expected = Vec::new();
            if let Some(worktree) = worktree {
                expected.push(serde_json::json!(worktree));
            }
            expected.push(serde_json::json!(hook_dir));
            assert_eq!(settings["trustedWorkspaces"], serde_json::json!(expected));
            let hook = Path::new(hook_dir).join(".agents/hooks.json");
            assert!(hook.is_file());
            let expected_root = if worktree.is_some() {
                project.join(".hive-manager").join("worktrees").join(base.session)
                    .join(crate::guard::AGY_HOOK_DIR).join(seat)
            } else {
                state_dir.join(crate::guard::HOOK_DIR).join(seat)
            };
            assert_eq!(Path::new(hook_dir), expected_root);
            #[cfg(windows)]
            {
                let mut permissions = hook.metadata().unwrap().permissions();
                permissions.set_readonly(false);
                std::fs::set_permissions(hook, permissions).unwrap();
            }
        }
    }

    #[test]
    fn guard_claude_and_codex_attach_from_shared_primary() {
        let temp = tempfile::tempdir().unwrap();
        let base = guard_spec(temp.path(), &|_| None);
        let (project, primary) = crate::cli::folder_trust::managed_worktree_fixture(
            temp.path(), "repo", base.session, "primary",
        );
        let state_dir = project.join(".hive-manager").join(base.session);
        let recorded = |id: &str| (id == base.session).then(|| project.clone());
        let spec = GuardSpawn {
            cwd: &primary, worktree: Some(&primary), state_dir: &state_dir, project_of: &recorded, ..base
        };
        crate::guard::provision(spec.state_dir, spec.seat, spec.worktree).unwrap();
        let mut hook = fixture_hook();
        hook.args[8] = state_dir.to_str().unwrap();
        let (_, claude) = claude_code::guard_args(&[], &spec, &hook).unwrap();
        let settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&claude[1]).unwrap()).unwrap();
        assert_eq!(settings["hooks"]["PreToolUse"][0]["hooks"][0]["args"][8], hook.args[8]);
        let (_, codex) = codex::guard_args(&[], &hook).unwrap();
        let config: toml::Table = toml::from_str(&codex[2]).unwrap();
        assert!(config["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
            .as_str().unwrap().contains(hook.args[8]));
    }

    #[test]
    fn test_valid_clis() {
        assert!(is_valid_cli("claude"));
        assert!(is_valid_cli("codex"));
        assert!(!is_valid_cli("opencode"));
        assert!(is_valid_cli("cursor"));
        assert!(!is_valid_cli("droid"));
        assert!(!is_valid_cli("qwen"));
        assert!(!is_valid_cli("gemini"));
        assert!(is_valid_cli("antigravity"));
        assert!(!is_valid_cli("agy"));
        assert!(!is_valid_cli("unknown"));
    }

    #[test]
    fn test_launch_command_builder() {
        let cmd = LaunchCommand::new("claude", "/project")
            .arg("--dangerously-skip-permissions")
            .arg("--model")
            .arg("opus")
            .env("KEY", "value");

        assert_eq!(cmd.binary, "claude");
        assert_eq!(
            cmd.args,
            vec!["--dangerously-skip-permissions", "--model", "opus"]
        );
        assert_eq!(cmd.env.get("KEY"), Some(&"value".to_string()));
    }

    #[test]
    fn test_get_adapter() {
        let claude = get_adapter("claude").unwrap();
        assert_eq!(claude.cli_name(), "claude");

        let codex = get_adapter("codex").unwrap();
        assert_eq!(codex.cli_name(), "codex");

        let cursor = get_adapter("cursor").unwrap();
        assert_eq!(cursor.cli_name(), "cursor");

        let antigravity = get_adapter("antigravity").unwrap();
        assert_eq!(antigravity.cli_name(), "antigravity");
    }

    #[test]
    fn test_get_adapter_rejects_unknown_cli() {
        match get_adapter("unknown") {
            Ok(adapter) => panic!("Expected error, got adapter {}", adapter.cli_name()),
            Err(error) => assert_eq!(error, "Unknown CLI adapter: unknown"),
        }
    }

    #[test]
    fn test_get_adapter_rejects_removed_clis() {
        // The legacy Gemini CLI stays removed; Google models run through the
        // `antigravity` adapter, whose binary name `agy` is not a CLI id.
        for cli in ["gemini", "agy", "droid", "opencode", "qwen"] {
            assert!(!is_valid_cli(cli));
            assert!(get_adapter(cli).is_err(), "{cli} must have no adapter");
        }
    }

    #[test]
    fn pty_submit_policy_resolves_every_spawnable_adapter() {
        for cli in VALID_CLIS {
            let policy = pty_submit_policy(cli);
            assert_eq!(policy.adapter, Some(*cli), "policy mismatch for {cli}");
            assert_eq!(policy.default_gap, DEFAULT_PTY_SUBMIT_GAP);
        }

        assert_eq!(pty_submit_policy("wsl").adapter, Some("cursor"));
        assert_eq!(pty_submit_policy("WSL.EXE").adapter, Some("cursor"));
        assert_eq!(pty_submit_policy("agy").adapter, Some("antigravity"));
        assert_eq!(pty_submit_policy(r"C:\tools\agy.exe").adapter, Some("antigravity"));
        assert_eq!(
            pty_submit_policy(r"C:\\tools\\codex.exe").adapter,
            Some("codex")
        );
    }

    #[test]
    fn codex_and_claude_submit_policies_resolve_independently() {
        let codex = pty_submit_policy("codex");
        let claude = pty_submit_policy("claude");

        assert_eq!(codex.adapter, Some("codex"));
        assert_eq!(claude.adapter, Some("claude"));
        assert_ne!(codex.adapter, claude.adapter);
        assert_eq!(codex.default_gap, Duration::from_millis(50));
        assert_eq!(claude.default_gap, Duration::from_millis(50));

        let fallback = pty_submit_policy("test-shell");
        assert_eq!(fallback.adapter, None);
        assert_eq!(fallback.default_gap, DEFAULT_PTY_SUBMIT_GAP);
    }
}
