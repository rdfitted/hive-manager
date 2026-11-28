//! Cursor CLI adapter implementation.

use crate::cli::CliRegistry;

use super::{AgentLaunchSpec, AgentSignal, BootstrapContext, CliAdapter, LaunchCommand};

/// Cursor Agent adapter.
///
/// Cursor-specific behavior:
/// - Binary: `wsl`
/// - Base args: `-d Ubuntu /root/.local/bin/agent --force --trust`
/// - Model flag: `--model`
/// - Prompts: positional argument after the WSL agent command
pub struct CursorAdapter;

impl CursorAdapter {
    pub(crate) fn cursor_unsupported_reason() -> Option<&'static str> {
        if cfg!(windows) {
            None
        } else {
            Some("Cursor launches through WSL; macOS is not supported yet")
        }
    }

    #[cfg(not(windows))]
    #[allow(dead_code)] // The controller guard is the production launch path.
    pub(crate) fn checked_launch_command(
        &self,
        spec: &AgentLaunchSpec,
    ) -> Result<LaunchCommand, &'static str> {
        if let Some(reason) = Self::cursor_unsupported_reason() {
            return Err(reason);
        }
        Ok(self.build_launch_command(spec))
    }
}

impl CliAdapter for CursorAdapter {
    fn cli_name(&self) -> &'static str {
        "cursor"
    }

    fn build_launch_command(&self, spec: &AgentLaunchSpec) -> LaunchCommand {
        let mut cmd = LaunchCommand::new("wsl", spec.cwd.clone())
            .arg("-d")
            .arg("Ubuntu")
            .arg("/root/.local/bin/agent")
            .arg("--force")
            .arg("--trust");

        let (model, flags) = CliRegistry::resolve_model_and_flags(
            "cursor",
            spec.model.as_deref(),
            CliRegistry::default_model("cursor"),
            &spec.flags,
        );
        if let Some(model) = model {
            cmd = cmd.arg("--model").arg(model);
        }
        cmd = cmd.args(flags);
        cmd = cmd.envs(spec.env.iter().map(|(k, v)| (k.clone(), v.clone())));

        if let Some(ref task) = spec.inline_task {
            cmd = cmd.arg(task);
        } else if let Some(ref prompt_file) = spec.prompt_file {
            let prompt_path = prompt_file.to_string_lossy();
            cmd = cmd.arg(format!("Read {} and execute.", prompt_path));
        }

        cmd
    }

    fn model_flag(&self) -> Option<&'static str> {
        Some("--model")
    }

    fn detect_status_signal(&self, line: &str) -> Option<AgentSignal> {
        let line_lower = line.to_lowercase();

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

        if line.contains('?') && (line.contains("[Y/n]") || line.contains("[y/N]") || line.contains("(y/n)")) {
            return Some(AgentSignal::WaitingInput);
        }

        if line_lower.contains("running:") || line_lower.contains("executing:") || line_lower.contains("using tool:") {
            let tool = line
                .split(':')
                .nth(1)
                .map(|value| value.trim().to_string())
                .unwrap_or_else(|| "unknown".to_string());
            return Some(AgentSignal::ToolCall { tool });
        }

        if line_lower.contains("thinking") || line_lower.contains("processing") {
            return Some(AgentSignal::Processing);
        }

        None
    }

    fn build_bootstrap_prompt(&self, context: &BootstrapContext) -> String {
        let mut prompt = format!(
            "You are a {} agent (Cursor) in session {}.\n",
            context.role, context.session_id
        );

        if let Some(ref task_file) = context.task_file {
            prompt.push_str(&format!("Task file: {}\n", task_file.display()));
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn completion_signal_defers_to_failure() {
        let line = "Error: task failed; cleanup finished";
        assert_eq!(
            CursorAdapter.detect_status_signal(line),
            Some(AgentSignal::Failed { message: line.to_owned() })
        );
    }

    #[test]
    fn completion_signal_requires_a_whole_finished_or_done_phrase() {
        assert_ne!(
            CursorAdapter.detect_status_signal("Finished reading task.md"),
            Some(AgentSignal::Completed)
        );
        assert_ne!(
            CursorAdapter.detect_status_signal("Reading is done."),
            Some(AgentSignal::Completed)
        );
        for line in ["Finished", "Task finished.", "Done!", "Task done."] {
            assert_eq!(CursorAdapter.detect_status_signal(line), Some(AgentSignal::Completed));
        }
    }

    fn make_spec() -> AgentLaunchSpec {
        AgentLaunchSpec {
            cli: "cursor".to_string(),
            model: None,
            flags: vec![],
            cwd: PathBuf::from("/project"),
            env: std::collections::HashMap::new(),
            prompt_file: Some(PathBuf::from("/project/task.md")),
            inline_task: None,
            agy_settings_overlay: None,
            role: "worker".to_string(),
            label: Some("Worker 1".to_string()),
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_build_launch_command() {
        let adapter = CursorAdapter;
        let spec = make_spec();
        let cmd = adapter.build_launch_command(&spec);

        assert_eq!(cmd.binary, "wsl");
        assert_eq!(cmd.args[0..4], ["-d", "Ubuntu", "/root/.local/bin/agent", "--force"]);
        assert!(cmd.args.iter().any(|arg| arg.contains("Read /project/task.md and execute.")));
    }

    #[cfg(not(windows))]
    #[test]
    fn cursor_adapter_refuses_non_windows_launch() {
        let reason = CursorAdapter::cursor_unsupported_reason().unwrap();
        assert_eq!(
            reason,
            "Cursor launches through WSL; macOS is not supported yet"
        );
        assert_eq!(CursorAdapter.checked_launch_command(&make_spec()).unwrap_err(), reason);
    }

    #[test]
    fn test_cli_name() {
        let adapter = CursorAdapter;
        assert_eq!(adapter.cli_name(), "cursor");
    }

    #[test]
    fn cursor_adapter_forwards_model_and_keeps_prompt_last() {
        let mut spec = make_spec();
        spec.model = Some("gemini-4-argon-high".to_string());
        spec.flags = vec!["--custom-flag".to_string()];
        let cmd = CursorAdapter.build_launch_command(&spec);
        assert_eq!(CursorAdapter.model_flag(), Some("--model"));
        assert_eq!(&cmd.args[..4], ["-d", "Ubuntu", "/root/.local/bin/agent", "--force"]);
        assert!(cmd.args.iter().any(|arg| arg == "--trust"));
        assert!(cmd.args.windows(2).any(|pair| pair == ["--model", "gemini-4-argon-high"]));
        assert_eq!(cmd.args.last().unwrap(), "Read /project/task.md and execute.");
    }
}
