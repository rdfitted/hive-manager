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
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub use antigravity::{agy_spawn_env, AntigravityAdapter, AGY_DISABLE_AUTO_UPDATE_ENV};
pub use claude_code::ClaudeCodeAdapter;
pub use codex::CodexAdapter;
pub use cursor::CursorAdapter;

/// Valid CLI names allowed in the system.
pub const VALID_CLIS: &[&str] = &["claude", "codex", "cursor", "antigravity"];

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
