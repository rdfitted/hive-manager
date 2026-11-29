//! Codex CLI adapter implementation.

use super::{AgentLaunchSpec, AgentSignal, BootstrapContext, CliAdapter, LaunchCommand};
use crate::cli::CliRegistry;
use std::time::Duration;

pub(super) fn guard_args<'a>(
    args: &[&'a str],
    hook: &super::GuardHook<'_>,
) -> Result<(Vec<&'a str>, Vec<String>), String> {
    const TRUST: &str = "--dangerously-bypass-hook-trust";
    let mut before_delimiter = true;
    let mut caller = Vec::with_capacity(args.len());
    let mut iter = args.iter().copied().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            before_delimiter = false;
        }
        if before_delimiter {
            let value = iter.peek().copied().unwrap_or_default();
            if overrides_guard(arg, value) {
                return Err("caller Codex options override the tool guard's hook configuration".into());
            }
            if arg == TRUST {
                continue;
            }
        }
        caller.push(arg);
    }
    // PTY launches put this override inside one cmd.exe batch argument. TOML
    // literal strings keep the whole override free of embedded double quotes.
    if hook.words().any(|word| {
        word.contains(['"', '%', '!']) || word.contains("'''")
            || word.chars().any(char::is_control)
    }) {
        return Err("Codex tool guard arguments cannot be quoted safely".into());
    }
    let command = if cfg!(windows) {
        let words: Vec<_> = hook.words()
            .map(|word| format!("'{}'", word.replace('\'', "''")))
            .collect();
        format!("& {}", words.join(" "))
    } else {
        let words: Vec<_> = hook.words()
            .map(|word| format!("'{}'", word.replace('\'', "'\\''")))
            .collect();
        words.join(" ")
    };
    if command.contains("'''") {
        return Err("Codex tool guard arguments cannot be quoted safely".into());
    }
    let config = format!(
        "hooks.PreToolUse=[{{ matcher = '*', hooks = [{{ type = 'command', command = '''{command}''', timeout = 20 }}] }}]"
    );
    Ok((caller, vec![TRUST.into(), "-c".into(), config, "-c".into(), "features.hooks=true".into()]))
}

fn overrides_guard(arg: &str, following: &str) -> bool {
    if let Some(feature) = (arg == "--disable").then_some(following)
        .or_else(|| arg.strip_prefix("--disable="))
    {
        return matches!(feature, "hooks" | "codex_hooks");
    }
    let value = matches!(arg, "-c" | "--config").then_some(following)
        .or_else(|| arg.strip_prefix("--config="))
        .or_else(|| arg.strip_prefix("-c=").or_else(|| arg.strip_prefix("-c")));
    value.and_then(|value| value.split_once('=')).is_some_and(|(key, _)| {
        let key = key.replace(['\'', '"', ' ', '\t'], "");
        key == "hooks" || key.starts_with("hooks.")
            || matches!(key.as_str(), "features" | "features.hooks" | "features.codex_hooks")
    })
}

/// Add Codex's payload-size allowance without overflowing on large inputs.
pub fn codex_scaled_submit_gap(base: Duration, payload_len: usize) -> Duration {
    base.saturating_add(Duration::from_millis((payload_len / 200) as u64))
        .min(Duration::from_millis(600))
}

/// Codex CLI adapter.
///
/// Codex CLI-specific behavior:
/// - Auto-approve: `--dangerously-bypass-approvals-and-sandbox`
/// - Model flag: `-m`
/// - Prompts: positional argument
pub struct CodexAdapter;

impl CodexAdapter {
    /// Bridge through the existing public adapter export; adapters/mod.rs stays unchanged.
    /// policy.default_gap stays the shared default; Codex scaling applies at submit time.
    pub fn codex_scaled_submit_gap(base: Duration, payload_len: usize) -> Duration {
        codex_scaled_submit_gap(base, payload_len)
    }

    /// Codex's queue key: plain Tab (`queue_keys` in codex-rs `bottom_pane/chat_composer.rs`,
    /// 0.165). While a turn runs, Tab queues the draft for the end of that turn and skips the
    /// paste-burst check that turns an Enter processed shortly after a paste into a newline.
    /// When idle it submits like Enter; on an empty composer it does nothing, so pressing it
    /// after a submit that already landed cannot submit twice.
    pub const QUEUE_KEY: &'static [u8] = b"\t";

    /// Whether the last terminal title in `output` carries Codex's running-turn spinner.
    ///
    /// Codex prefixes its OSC title with a braille spinner frame while a turn runs and drops
    /// it when the turn ends. `None` means no title survives in the retained PTY tail.
    pub fn turn_running(output: &str) -> Option<bool> {
        let start = [output.rfind("\x1b]0;"), output.rfind("\x1b]2;")].into_iter().flatten().max()?;
        let title = &output[start + 4..];
        let end = title.find(['\x07', '\x1b']).unwrap_or(title.len());
        Some(title[..end].chars().next().is_some_and(|first| ('\u{2800}'..='\u{28ff}').contains(&first)))
    }
}

impl CliAdapter for CodexAdapter {
    fn cli_name(&self) -> &'static str {
        "codex"
    }

    fn build_launch_command(&self, spec: &AgentLaunchSpec) -> LaunchCommand {
        let mut cmd = LaunchCommand::new("codex", spec.cwd.clone());
        let (model, extra_flags) = CliRegistry::resolve_model_and_flags(
            "codex",
            spec.model.as_deref(),
            None,
            &spec.flags,
        );

        // Add auto-approve flag (Codex uses a very long flag)
        cmd = cmd.arg("--dangerously-bypass-approvals-and-sandbox");

        // Add model if specified
        if let Some(model) = model {
            cmd = cmd.arg("-m").arg(model);
        }

        // Add extra flags from spec
        cmd = cmd.args(extra_flags);

        // Add environment variables
        cmd = cmd.envs(spec.env.iter().map(|(k, v)| (k.clone(), v.clone())));

        // Add prompt (positional for Codex)
        if let Some(ref task) = spec.inline_task {
            cmd = cmd.arg(task);
        } else if let Some(ref prompt_file) = spec.prompt_file {
            let prompt_path = prompt_file.to_string_lossy();
            cmd = cmd.arg(format!("Read {} and execute.", prompt_path));
        }

        cmd
    }

    fn detect_status_signal(&self, line: &str) -> Option<AgentSignal> {
        let line_lower = line.to_lowercase();
        let trimmed = line.trim_end();

        // Error patterns
        if line_lower.contains("error:") || line_lower.contains("failed") || line_lower.contains("exception") {
            return Some(AgentSignal::Failed {
                message: line.to_string(),
            });
        }

        let completion = line_lower.trim().trim_end_matches(['.', '!']);
        if line_lower.contains("task completed")
            || matches!(completion, "finished" | "task finished" | "done" | "task done")
        {
            return Some(AgentSignal::Completed);
        }

        // Waiting for input patterns
        if is_explicit_prompt_marker(&line_lower, trimmed) {
            return Some(AgentSignal::WaitingInput);
        }

        // Tool call detection (Codex format)
        if line_lower.contains("running:") || line_lower.contains("executing:") {
            let tool = line.split(':').nth(1).map(|s| s.trim().to_string()).unwrap_or_else(|| "unknown".to_string());
            return Some(AgentSignal::ToolCall { tool });
        }

        // Processing indicator
        if line_lower.contains("thinking") || line_lower.contains("processing") {
            return Some(AgentSignal::Processing);
        }

        None
    }

    fn build_bootstrap_prompt(&self, context: &BootstrapContext) -> String {
        let mut prompt = format!(
            "You are a {} agent (Codex) in session {}.\n",
            context.role, context.session_id
        );

        if let Some(ref task_file) = context.task_file {
            prompt.push_str(&format!(
                "Task file: {}\n",
                task_file.display()
            ));
        }

        prompt.push_str(&format!(
            "Working directory: {}\n",
            context.project_path.display()
        ));

        for (key, value) in &context.variables {
            prompt.push_str(&format!("{}: {}\n", key, value));
        }

        prompt
    }

    fn auto_approve_flag(&self) -> Option<&'static str> {
        Some("--dangerously-bypass-approvals-and-sandbox")
    }

    fn model_flag(&self) -> Option<&'static str> {
        Some("-m")
    }
}

fn is_explicit_prompt_marker(line_lower: &str, trimmed: &str) -> bool {
    line_lower.starts_with("input:")
        || line_lower.starts_with("prompt:")
        || trimmed == ">"
        || trimmed == ">>>"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn turn_running_reads_the_last_spinner_title() {
        // Shape captured from a live codex 0.165 PTY tail: spinner frames, then turn end.
        let busy = "\x1b]0;\u{2839} Execute worker prompt | primary\x07\x1b[?2026h\x1b[7;1H\u{2022}";
        assert_eq!(CodexAdapter::turn_running(busy), Some(true));
        let idle = format!("{busy}\x1b]0;Execute worker prompt | primary\x07\x1b[?2026l");
        assert_eq!(CodexAdapter::turn_running(&idle), Some(false));
        assert_eq!(CodexAdapter::turn_running("\x1b]2;\u{280b} Working\x1b\\"), Some(true));
        assert_eq!(CodexAdapter::turn_running("plain output, no title"), None);
        assert_eq!(CodexAdapter::QUEUE_KEY, b"\t");
    }

    #[test]
    fn codex_payload_gap_table_is_bounded() {
        for (bytes, millis) in [(0, 150), (20_000, 250), (1_000_000, 600), (usize::MAX, 600)] {
            assert_eq!(codex_scaled_submit_gap(Duration::from_millis(150), bytes), Duration::from_millis(millis));
        }
    }

    #[test]
    fn completion_signal_defers_to_failure() {
        let line = "Error: task failed; cleanup finished";
        assert_eq!(
            CodexAdapter.detect_status_signal(line),
            Some(AgentSignal::Failed { message: line.to_owned() })
        );
    }

    #[test]
    fn completion_signal_requires_a_whole_finished_or_done_phrase() {
        assert_ne!(
            CodexAdapter.detect_status_signal("Finished reading task.md"),
            Some(AgentSignal::Completed)
        );
        assert_ne!(
            CodexAdapter.detect_status_signal("Reading is done."),
            Some(AgentSignal::Completed)
        );
        for line in ["Finished", "Task finished.", "Done!", "Task done."] {
            assert_eq!(CodexAdapter.detect_status_signal(line), Some(AgentSignal::Completed));
        }
    }

    fn make_spec() -> AgentLaunchSpec {
        AgentLaunchSpec {
            cli: "codex".to_string(),
            model: Some("o4-mini".to_string()),
            flags: vec![],
            cwd: PathBuf::from("/project"),
            env: std::collections::HashMap::new(),
            prompt_file: None,
            inline_task: Some("Fix the bug".to_string()),
            agy_settings_overlay: None,
            role: "worker".to_string(),
            label: Some("Worker 1".to_string()),
        }
    }

    #[test]
    fn test_build_launch_command() {
        let adapter = CodexAdapter;
        let spec = make_spec();
        let cmd = adapter.build_launch_command(&spec);

        assert_eq!(cmd.binary, "codex");
        assert!(cmd.args.contains(&"--dangerously-bypass-approvals-and-sandbox".to_string()));
        assert!(cmd.args.contains(&"-m".to_string()));
        assert!(cmd.args.contains(&"o4-mini".to_string()));
        assert!(cmd.args.contains(&"Fix the bug".to_string()));
    }

    #[test]
    fn test_legacy_sol_alias_is_normalized() {
        let adapter = CodexAdapter;
        let mut spec = make_spec();
        spec.model = None;
        spec.flags = vec!["-m".to_string(), "gpt-5.6".to_string()];

        let cmd = adapter.build_launch_command(&spec);
        assert_eq!(cmd.args.iter().filter(|arg| *arg == "-m").count(), 1);
        assert!(cmd
            .args
            .windows(2)
            .any(|pair| pair == ["-m".to_string(), "gpt-5.6-sol".to_string()]));
        assert!(!cmd.args.iter().any(|arg| arg == "gpt-5.6"));
    }

    #[test]
    fn test_detect_completed() {
        let adapter = CodexAdapter;

        assert_eq!(
            adapter.detect_status_signal("Task completed successfully"),
            Some(AgentSignal::Completed)
        );

        assert_eq!(
            adapter.detect_status_signal("Done."),
            Some(AgentSignal::Completed)
        );
    }

    #[test]
    fn test_detect_failed() {
        let adapter = CodexAdapter;

        match adapter.detect_status_signal("Error: Build failed") {
            Some(AgentSignal::Failed { message }) => {
                assert!(message.contains("Error"));
            }
            _ => panic!("Expected Failed signal"),
        }
    }

    #[test]
    fn test_cli_name() {
        let adapter = CodexAdapter;
        assert_eq!(adapter.cli_name(), "codex");
    }

    #[test]
    fn test_detect_waiting_input_requires_explicit_prompt_marker() {
        let adapter = CodexAdapter;

        assert_eq!(
            adapter.detect_status_signal("Should we continue with the refactor?"),
            None
        );
        assert_eq!(
            adapter.detect_status_signal("Prompt:"),
            Some(AgentSignal::WaitingInput)
        );
    }
}
