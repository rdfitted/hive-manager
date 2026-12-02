//! Google Antigravity CLI (`agy`) adapter.
//!
//! Antigravity CLI-specific behavior (verified against `agy 1.5.12`):
//! - Binary: `agy`
//! - Auto-approve: `--dangerously-skip-permissions`
//! - Model flag: `--model`, taking catalogue IDs such as `gemini-4-neon-high`
//!   (`agy models` lists them; the effort level is part of the ID). Print mode
//!   hard-fails on an unknown model instead of silently falling back.
//! - Initial interactive prompt: `-i` (alias for `--prompt-interactive`)
//! - Non-interactive single-shot: `-p` (alias for `--print`). agy 1.5.18+
//!   writes stdout to a pipe.
//!
//! The adapter was removed in July 2026 when `agy` had no per-invocation model
//! flag; it returned once `--model` became reliable for interactive and
//! headless runs.

use crate::cli::CliRegistry;
use sha2::{Digest, Sha256};
use std::{fs, io, path::Path};

use super::{AgentLaunchSpec, AgentSignal, BootstrapContext, CliAdapter, LaunchCommand};

pub(super) fn guard_args<'a>(
    args: &[&'a str],
    spec: &super::GuardSpawn<'_>,
    hook: &super::GuardHook<'_>,
) -> Result<(Vec<&'a str>, Vec<String>), String> {
    let (caller, settings) = super::take_settings(args, spec.cwd)?;
    let mut overlay = spec.agy_settings_overlay.cloned().unwrap_or_default();
    overlay.extend(settings);
    if overlay.contains_key("hooks") {
        return Err("agy --settings does not accept a hooks key".into());
    }
    let location = hook_location(spec);
    let root = location.base.join(location.name).join(spec.seat);
    let root_arg = root.to_str().ok_or("agy guard hook directory is not UTF-8")?;
    let mut trust = crate::cli::folder_trust::guarded_agy_trust_args(
        spec.seat, spec.cwd, spec.project_of, spec.store_dir, &overlay, &root,
    );
    if trust.is_empty() {
        return Err("agy requires a trusted hook directory".into());
    }
    provision_hook_file(spec, hook, &location)?;
    // Pass the seat's own working directory as the first --add-dir before the
    // hook directory so agy sees the worktree/cwd as an explicit workspace
    // ahead of the hook directory (#522).
    if let Some(cwd_arg) = spec.cwd.to_str().filter(|cwd| *cwd != root_arg) {
        trust.extend(["--add-dir".to_string(), cwd_arg.to_string()]);
    }
    trust.extend(["--add-dir".to_string(), root_arg.to_string()]);
    Ok((caller, trust))
}

/// Where a seat's hook directory goes: beside the session's worktrees when the seat
/// runs in one of them, so agy picks the worktree as its command directory (see
/// [`crate::guard::AGY_HOOK_DIR`]); otherwise under the session state dir, where
/// the cwd (the project root, or a fusion or debate cell) already sorts first.
fn hook_location(spec: &super::GuardSpawn<'_>) -> HookLocation {
    let same = |left: &Path, right: &Path| {
        left.canonicalize().ok().zip(right.canonicalize().ok()).is_some_and(|(left, right)| left == right)
    };
    let sorted = crate::guard::sorted_hook_parent(spec.state_dir).zip(spec.cwd.parent());
    match (sorted, spec.state_dir.parent(), spec.state_dir.file_name()) {
        (Some((parent, cwd_parent)), Some(manager), Some(session)) if same(cwd_parent, &parent) => {
            HookLocation {
                // Spelled like the cwd, so the two workspaces share a prefix and sort
                // on the components that differ.
                base: cwd_parent.to_path_buf(),
                anchor: manager.to_path_buf(),
                between: vec!["worktrees".into(), session.to_os_string()],
                name: crate::guard::AGY_HOOK_DIR,
            }
        }
        _ => HookLocation {
            base: spec.state_dir.to_path_buf(),
            anchor: spec.state_dir.to_path_buf(),
            between: Vec::new(),
            name: crate::guard::HOOK_DIR,
        },
    }
}

/// A seat's hook directory is `base/name/<seat>`. Provisioning resolves `anchor`
/// once and then requires every component of `between`, `name`, the seat and
/// `.agents` to be a real directory, so no junction on the way is followed.
struct HookLocation {
    base: std::path::PathBuf,
    anchor: std::path::PathBuf,
    between: Vec<std::ffi::OsString>,
    name: &'static str,
}

fn provision_hook_file(
    spec: &super::GuardSpawn<'_>,
    hook: &super::GuardHook<'_>,
    location: &HookLocation,
) -> Result<(), String> {
    let mut parent = location.anchor.canonicalize()
        .map_err(|error| format!("could not verify agy hook state directory: {error}"))?;
    for part in &location.between {
        parent.push(part);
        if parent.canonicalize().ok().as_ref() != Some(&parent) {
            return Err("could not verify agy hook state directory: redirected or missing".into());
        }
    }
    if let Some(worktree) = spec.worktree {
        let worktree = worktree.canonicalize()
            .map_err(|error| format!("could not verify the agy worktree: {error}"))?;
        if parent.starts_with(&worktree) {
            return Err("agy guard hook directory must be outside the seat worktree".into());
        }
    }
    let command = agy_hook_command(hook)?;
    let contents = serde_json::json!({
        "hive-tool-guard": {"PreToolUse": [{"matcher": "*", "hooks": [
            {"type": "command", "command": command, "timeout": 20}
        ]}]}
    });
    let setup = || -> std::io::Result<()> {
        let mut expected = parent;
        for part in [location.name, spec.seat, ".agents"] {
            expected.push(part);
            std::fs::create_dir_all(&expected)?;
            if expected.canonicalize()? != expected {
                return Err(std::io::Error::other("redirected agy hook directory"));
            }
        }
        write_guard_hook(&expected, &serde_json::to_vec(&contents)?)
    };
    setup().map_err(|error| format!("could not preflight agy hooks.json: {error}"))
}

fn read_hook_file(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || path.canonicalize()? != path || metadata.len() > 256 * 1024 {
        return Err(io::Error::other("redirected or invalid agy hook file"));
    }
    Ok(Some(fs::read(path)?))
}

fn write_guard_hook(dir: &Path, contents: &[u8]) -> io::Result<()> {
    let path = dir.join("hooks.json");
    let ownership = dir.join("hooks.sha256");
    let expected_hash = format!("{:x}", Sha256::digest(contents));
    let existing = read_hook_file(&path)?;
    let ownership_bytes = read_hook_file(&ownership)?;
    let recorded = std::str::from_utf8(ownership_bytes.as_deref().unwrap_or_default())
        .map_err(io::Error::other)?;
    if existing.as_deref() == Some(contents) {
        if recorded != expected_hash {
            replace_hook_file(&ownership, expected_hash.as_bytes(), ownership_bytes.is_some())?;
        }
        return protect_hook(&path);
    }

    let prior_hash = existing.as_ref().map(|bytes| format!("{:x}", Sha256::digest(bytes)));
    if prior_hash.as_ref().is_some_and(|hash| !recorded.lines().any(|entry| entry == hash)) {
        return Err(io::Error::other("unexpected content in agy hook file"));
    }
    // Write both digests before the replacement so a restart can recover on either side.
    let transition = prior_hash.map_or_else(|| expected_hash.clone(), |prior| format!("{prior}\n{expected_hash}"));
    replace_hook_file(&ownership, transition.as_bytes(), ownership_bytes.is_some())?;
    replace_hook_file(&path, contents, existing.is_some())?;
    if transition != expected_hash {
        replace_hook_file(&ownership, expected_hash.as_bytes(), true)?;
    }
    Ok(())
}

fn protect_hook(path: &Path) -> io::Result<()> {
    let mut permissions = fs::symlink_metadata(path)?.permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions)
}

fn replace_hook_file(path: &Path, contents: &[u8], existing: bool) -> io::Result<()> {
    use std::io::Write as _;

    let mut file = tempfile::NamedTempFile::new_in(path.parent().expect("guard hook parent"))?;
    file.write_all(contents)?;
    file.as_file().sync_all()?;
    #[cfg(windows)]
    if existing {
        let mut permissions = fs::symlink_metadata(path)?.permissions();
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)?;
    }
    let result = if existing { file.persist(path) } else { file.persist_noclobber(path) };
    if let Err(failure) = result {
        if existing {
            if let Err(error) = protect_hook(path) {
                tracing::warn!(%error, "Could not restore agy hook file permissions");
            }
        }
        return Err(failure.error);
    }
    protect_hook(path)
}

fn agy_hook_command(hook: &super::GuardHook<'_>) -> Result<String, String> {
    if cfg!(windows) {
        if hook.words().any(|word| word.contains(['"', '%', '!', '^']) || word.chars().any(char::is_control)) {
            return Err("agy tool guard path cannot be quoted safely by cmd.exe".into());
        }
        // agy runs hook commands through cmd.exe. Whether that cmd strips one
        // outer pair of quotes depends on how it is invoked (`/c` vs `/s /c`;
        // agy 1.5.20 keeps them, so an outer wrap broke every path with a
        // space). A command that starts with `call` reads the same either way:
        // cmd only strips quotes when the text begins with one. `%` and `!`
        // are refused above, so call's second expansion pass changes nothing, and
        // so is `^`, which call doubles even inside quotes.
        let words: Vec<_> = hook.words().map(|word| format!("\"{word}\"")).collect();
        Ok(format!("call {}", words.join(" ")))
    } else {
        let words: Vec<_> = hook.words().map(|word| format!("'{}'", word.replace('\'', "'\\''"))).collect();
        Ok(words.join(" "))
    }
}

/// Environment variable that stops agy's background auto-updater.
pub const AGY_DISABLE_AUTO_UPDATE_ENV: &str = "AGY_CLI_DISABLE_AUTO_UPDATE";

/// Environment every agy process gets, whatever builds its command line. The PTY spawn
/// choke point applies this; `build_launch_command` sets it too.
pub fn agy_spawn_env(command: &str) -> Vec<(String, String)> {
    let is_agy = std::path::Path::new(command)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("agy") || stem.eq_ignore_ascii_case("antigravity"));
    if is_agy {
        vec![(AGY_DISABLE_AUTO_UPDATE_ENV.to_string(), "true".to_string())]
    } else {
        Vec::new()
    }
}

/// Antigravity CLI (`agy`) adapter.
pub struct AntigravityAdapter;

impl AntigravityAdapter {
    /// The idle footer is explicit. Unrecognized or incomplete frames remain unknown.
    pub(crate) fn composer_is_idle(bytes: &[u8], size: (u16, u16)) -> bool {
        let lines = agy_screen_lines(bytes, size);
        agy_composer(&lines).is_some_and(|(_, footer)| {
            footer.starts_with("? for shortcuts") && !footer.contains("esc to cancel")
        })
    }

    pub(crate) fn composer_has_staged_text(bytes: &[u8], size: (u16, u16), nonce: &str) -> bool {
        if nonce.is_empty() {
            return false;
        }
        let lines = agy_screen_lines(bytes, size);
        agy_composer(&lines)
            .and_then(|(composer, _)| composer.iter().rev().find(|line| !line.trim().is_empty()))
            .is_some_and(|line| line.trim_end().ends_with(nonce))
    }

    /// Build a managed seat's argv using its private settings directory and roster.
    pub fn build_managed_launch_command(
        &self,
        spec: &AgentLaunchSpec,
        agent_id: &str,
        project_of: &dyn Fn(&str) -> Option<std::path::PathBuf>,
        store_dir: &std::path::Path,
    ) -> LaunchCommand {
        let mut command = self.build_launch_command(spec);
        let args: Vec<_> = command.args.iter().map(String::as_str).collect();
        let trust = crate::cli::folder_trust::spawn_trust_args_with_overlay(
            &command.binary, agent_id, Some(&command.cwd), project_of, store_dir,
            &args, spec.agy_settings_overlay.as_ref(),
        );
        command.args.splice(..0, trust);
        command
    }
}

impl CliAdapter for AntigravityAdapter {
    fn cli_name(&self) -> &'static str {
        "antigravity"
    }

    fn build_launch_command(&self, spec: &AgentLaunchSpec) -> LaunchCommand {
        let mut cmd = LaunchCommand::new("agy", spec.cwd.clone()).arg("--dangerously-skip-permissions");

        let (model, flags) = CliRegistry::resolve_model_and_flags(
            "antigravity",
            spec.model.as_deref(),
            CliRegistry::default_model("antigravity"),
            &spec.flags,
        );
        if let Some(model) = model {
            cmd = cmd.arg("--model").arg(model);
        }
        cmd = cmd.args(flags);
        cmd = cmd.envs(spec.env.iter().map(|(k, v)| (k.clone(), v.clone())));
        // agy's background auto-updater runs whenever its last update check is over 15
        // minutes old, and it opens a visible PseudoConsoleWindow. Only `true` disables
        // it; `1` is ignored (rdfitted/review-gate#4). Set last so a spec cannot undo it.
        cmd = cmd.env(AGY_DISABLE_AUTO_UPDATE_ENV, "true");

        // inline_task is solo/single-shot mode: `-p` runs one prompt and exits.
        // prompt_file is worker mode where the agent stays alive: `-i` starts
        // the interactive session with the initial prompt.
        if let Some(ref task) = spec.inline_task {
            cmd = cmd.arg("-p").arg(task);
        } else if let Some(ref prompt_file) = spec.prompt_file {
            let prompt_path = prompt_file.to_string_lossy();
            cmd = cmd.arg("-i").arg(format!("Read {} and execute.", prompt_path));
        }

        cmd
    }

    fn detect_status_signal(&self, line: &str) -> Option<AgentSignal> {
        let line_lower = line.to_lowercase();
        let trimmed = line.trim_end();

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

        if is_explicit_prompt_marker(&line_lower, trimmed) {
            return Some(AgentSignal::WaitingInput);
        }

        if line_lower.contains("calling function:") || line_lower.contains("using tool:") {
            let tool = extract_tool_name(line).unwrap_or_else(|| "unknown".to_string());
            return Some(AgentSignal::ToolCall { tool });
        }

        if line_lower.contains("generating") || line_lower.contains("thinking") {
            return Some(AgentSignal::Processing);
        }

        None
    }

    fn build_bootstrap_prompt(&self, context: &BootstrapContext) -> String {
        let mut prompt = format!(
            "You are a {} agent (Antigravity CLI) in session {}.\n",
            context.role, context.session_id
        );

        if let Some(ref task_file) = context.task_file {
            prompt.push_str(&format!("Task file: {}\n", task_file.display()));
        }

        prompt.push_str(&format!(
            "Project directory: {}\n",
            context.project_path.display()
        ));
        prompt.push_str(&format!(
            "Always pass Cwd explicitly set to {} on every run_command call.\n",
            context.project_path.display()
        ));

        for (key, value) in &context.variables {
            prompt.push_str(&format!("{}: {}\n", key, value));
        }

        prompt
    }

    fn auto_approve_flag(&self) -> Option<&'static str> {
        Some("--dangerously-skip-permissions")
    }

    fn model_flag(&self) -> Option<&'static str> {
        Some("--model")
    }

    fn prompt_flag(&self) -> Option<&'static str> {
        Some("-i")
    }
}

fn agy_screen_lines(bytes: &[u8], (cols, rows): (u16, u16)) -> Vec<String> {
    let mut screen = crate::pty::screen::Screen::new(cols, rows);
    screen.feed(bytes);
    screen.lines()
}

/// The first divider below the composer separates staged text from the footer.
fn agy_composer(lines: &[String]) -> Option<(&[String], &str)> {
    let prompt = lines.iter().rposition(|line| {
        let line = line.trim_start();
        line == ">" || line.starts_with("> ")
    })?;
    let separator = lines.iter().enumerate().skip(prompt + 1).find(|(_, line)| {
        let line = line.trim();
        line.starts_with('─') && line.chars().all(|character| character == '─')
    })?.0;
    let footer = lines[separator + 1..].iter().find(|line| !line.trim().is_empty())?;
    Some((&lines[prompt..separator], footer.trim_start()))
}

fn extract_tool_name(line: &str) -> Option<String> {
    let patterns = ["calling function:", "using tool:", "function:"];
    let line_lower = line.to_lowercase();

    for pattern in patterns.iter() {
        if let Some(pos) = line_lower.find(pattern) {
            let rest = &line_lower[pos + pattern.len()..];
            let tool = rest.split_whitespace().next()?.trim_matches(':').to_string();
            if !tool.is_empty() {
                return Some(tool);
            }
        }
    }
    None
}

fn is_explicit_prompt_marker(line_lower: &str, trimmed: &str) -> bool {
    line_lower.starts_with("input:")
        || line_lower.starts_with("prompt:")
        || trimmed == ">"
        || trimmed == ">>>"
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn agy_hook_command_runs_through_cmd_from_paths_with_spaces() {
        use std::io::Write as _;
        use std::os::windows::process::CommandExt as _;
        use std::process::{Command, Stdio};

        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("Hive Manager");
        std::fs::create_dir_all(&bin).unwrap();
        let probe = bin.join("hive guard.cmd");
        // Echo the arguments and stdin, then exit 3 so the exit code is checked too.
        std::fs::write(&probe, "@echo off\r\necho args=[%*]\r\nmore\r\nexit /b 3\r\n").unwrap();
        let probe = probe.to_str().unwrap().to_string();
        let state = temp.path().join("state dir");
        let state = state.to_str().unwrap().to_string();
        let hook = super::super::GuardHook {
            executable: &probe,
            args: ["hook", "--vendor", "agy", "--session", "s", "--seat", "s-worker-1", "--state-dir", &state],
        };
        let command = super::agy_hook_command(&hook).unwrap();
        assert!(command.starts_with("call \""), "{command}");
        // `call` doubles carets even inside quotes, so a path with one is refused.
        let caret = super::super::GuardHook { executable: r"C:/caret^dir/hive-guard.exe", ..hook };
        assert!(super::agy_hook_command(&caret).is_err());
        let cmd = std::path::PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot"))
            .join("System32").join("cmd.exe");
        // Both ways cmd.exe can receive a hook command line.
        for line in [format!("/d /s /c \"{command}\""), format!("/d /c {command}")] {
            let mut process = Command::new(&cmd);
            process.raw_arg(&line).current_dir(temp.path())
                .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
            crate::process::hide_std_console_window(&mut process);
            let mut child = process.spawn().unwrap();
            child.stdin.take().unwrap().write_all(b"{\"tool\":\"read\"}\r\n").unwrap();
            let output = child.wait_with_output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.stderr.is_empty(), "{line}: {}", String::from_utf8_lossy(&output.stderr));
            assert_eq!(output.status.code(), Some(3), "{line}: {stdout}");
            assert!(stdout.contains(&format!("\"--state-dir\" \"{state}\"")), "{line}: {stdout}");
            assert!(stdout.contains("{\"tool\":\"read\"}"), "{line}: {stdout}");
        }
        // The shipped 0.76.1 form fails under `/s /c`, which is how agy 1.5.20 runs it.
        let old = format!("\"\"{probe}\" \"hook\"\"");
        let mut process = Command::new(&cmd);
        process.raw_arg(format!("/d /s /c \"{old}\"")).current_dir(temp.path())
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        crate::process::hide_std_console_window(&mut process);
        assert!(!process.output().unwrap().status.success());
    }

    use super::*;
    use std::path::PathBuf;

    #[test]
    fn review_round_two_agy_refreshes_its_previous_hook_but_refuses_foreign_content() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let path = dir.join("hooks.json");
        let old = br#"{"command":"original-guard"}"#;
        let new = br#"{"command":"relocated-guard"}"#;
        // A legacy install can adopt the generated bytes when they match.
        replace_hook_file(&path, old, false).unwrap();
        write_guard_hook(&dir, old).unwrap();
        write_guard_hook(&dir, new).unwrap();
        assert_eq!(fs::read(&path).unwrap(), new);
        assert!(fs::metadata(&path).unwrap().permissions().readonly());

        let foreign = br#"{"command":"foreign-hook"}"#;
        replace_hook_file(&path, foreign, true).unwrap();
        assert!(write_guard_hook(&dir, new).is_err());
        assert_eq!(fs::read(&path).unwrap(), foreign);
    }

    #[test]
    fn completion_signal_defers_to_failure() {
        let line = "Error: task failed; cleanup finished";
        assert_eq!(
            AntigravityAdapter.detect_status_signal(line),
            Some(AgentSignal::Failed { message: line.to_owned() })
        );
    }

    #[test]
    fn completion_signal_requires_a_whole_finished_or_done_phrase() {
        assert_ne!(
            AntigravityAdapter.detect_status_signal("Finished reading task.md"),
            Some(AgentSignal::Completed)
        );
        assert_ne!(
            AntigravityAdapter.detect_status_signal("Reading is done."),
            Some(AgentSignal::Completed)
        );
        for line in ["Finished", "Task finished.", "Done!", "Task done."] {
            assert_eq!(AntigravityAdapter.detect_status_signal(line), Some(AgentSignal::Completed));
        }
    }

    const EMPTY_COMPOSER: &[u8] = include_bytes!("../delivery/fixtures/agy-pty-composer-empty.bin");
    const STAGED_COMPOSER: &[u8] = include_bytes!("../delivery/fixtures/agy-pty-composer-staged.bin");
    const FIXTURE_SIZE: (u16, u16) = (120, 40);
    const FIXTURE_NONCE: &str = "[hive-msg:a1b2c3d4]";

    #[test]
    fn agy_staged_text_is_visible_with_its_footer_present() {
        assert!(AntigravityAdapter::composer_has_staged_text(
            STAGED_COMPOSER, FIXTURE_SIZE, FIXTURE_NONCE,
        ), "{:?}", agy_screen_lines(STAGED_COMPOSER, FIXTURE_SIZE));
    }

    #[test]
    fn agy_empty_composer_marks_idle_and_hides_staged_text() {
        assert!(AntigravityAdapter::composer_is_idle(EMPTY_COMPOSER, FIXTURE_SIZE),
            "{:?}", agy_screen_lines(EMPTY_COMPOSER, FIXTURE_SIZE));
        assert!(!AntigravityAdapter::composer_has_staged_text(
            EMPTY_COMPOSER, FIXTURE_SIZE, FIXTURE_NONCE,
        ));
        let start = EMPTY_COMPOSER.windows(b"? for shortcuts".len())
            .rposition(|window| window == b"? for shortcuts").unwrap();
        let mut busy = EMPTY_COMPOSER.to_vec();
        busy.splice(start..start + b"? for shortcuts".len(), b"esc to cancel".iter().copied());
        assert!(!AntigravityAdapter::composer_is_idle(&busy, FIXTURE_SIZE));
        assert!(!AntigravityAdapter::composer_is_idle(b"no composer evidence", FIXTURE_SIZE));
    }

    fn make_spec() -> AgentLaunchSpec {
        AgentLaunchSpec {
            cli: "antigravity".to_string(),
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

    #[test]
    fn worker_launch_uses_agy_with_default_model_and_interactive_prompt() {
        let cmd = AntigravityAdapter.build_launch_command(&make_spec());

        assert_eq!(cmd.binary, "agy");
        assert_eq!(cmd.args[0], "--dangerously-skip-permissions");
        assert!(cmd.args.windows(2).any(|pair| pair == ["--model", "gemini-4-neon-high"]));
        let prompt_at = cmd.args.iter().position(|arg| arg == "-i").unwrap();
        assert_eq!(cmd.args[prompt_at + 1], "Read /project/task.md and execute.");
        assert!(!cmd.args.contains(&"-p".to_string()));
    }

    #[test]
    fn every_agy_spawn_disables_the_windowed_auto_updater() {
        let mut spec = make_spec();
        let worker = AntigravityAdapter.build_launch_command(&spec);
        assert_eq!(worker.env.get("AGY_CLI_DISABLE_AUTO_UPDATE").map(String::as_str), Some("true"));

        spec.prompt_file = None;
        spec.inline_task = Some("Fix the bug".to_string());
        spec.env.insert("AGY_CLI_DISABLE_AUTO_UPDATE".to_string(), "1".to_string());
        let solo = AntigravityAdapter.build_launch_command(&spec);
        assert_eq!(solo.env.get("AGY_CLI_DISABLE_AUTO_UPDATE").map(String::as_str), Some("true"),
            "`1` is ignored by agy, so a spec value never replaces `true`");
    }

    #[cfg(windows)]
    #[test]
    fn every_agy_manager_spawn_disables_the_windowed_auto_updater() {
        use crate::pty::{AgentRole, PtyManager};

        let manager = PtyManager::new();
        for (index, command) in ["agy", r"C:\bin\Antigravity.exe"].iter().enumerate() {
            let id = format!("00000000-0000-4000-8000-000000000475-worker-{}", index + 1);
            let role = AgentRole::Worker { index: (index + 1) as u8, parent: None };
            manager.create_session(id.clone(), role, command, &[], None, 80, 24).unwrap();
            let env = manager.spawn_env_for_test(&id).unwrap();
            assert_eq!(
                env.iter().find(|(name, _)| name == AGY_DISABLE_AUTO_UPDATE_ENV)
                    .map(|(_, value)| value.as_str()),
                Some("true"),
                "{command}",
            );
            manager.kill(&id).unwrap();
        }
    }

    #[test]
    fn configured_model_is_forwarded_once() {
        let mut spec = make_spec();
        spec.model = Some("gemini-4-hydrogen-xhigh".to_string());
        let cmd = AntigravityAdapter.build_launch_command(&spec);

        assert!(cmd.args.windows(2).any(|pair| pair == ["--model", "gemini-4-hydrogen-xhigh"]));
        assert_eq!(cmd.args.iter().filter(|arg| *arg == "--model").count(), 1);
    }

    #[test]
    fn inline_task_uses_print_mode() {
        let mut spec = make_spec();
        spec.prompt_file = None;
        spec.inline_task = Some("Fix the bug".to_string());
        let cmd = AntigravityAdapter.build_launch_command(&spec);

        let print_at = cmd.args.iter().position(|arg| arg == "-p").unwrap();
        assert_eq!(cmd.args[print_at + 1], "Fix the bug");
        assert!(!cmd.args.contains(&"-i".to_string()));
    }

    #[test]
    fn detects_status_signals() {
        let adapter = AntigravityAdapter;
        assert_eq!(adapter.detect_status_signal("Task completed"), Some(AgentSignal::Completed));
        assert!(matches!(adapter.detect_status_signal("Error: boom"), Some(AgentSignal::Failed { .. })));
        assert_eq!(adapter.detect_status_signal(">"), Some(AgentSignal::WaitingInput));
        assert_eq!(
            adapter.detect_status_signal("Calling function: read_file"),
            Some(AgentSignal::ToolCall { tool: "read_file".to_string() })
        );
        assert_eq!(adapter.detect_status_signal("Thinking..."), Some(AgentSignal::Processing));
        assert_eq!(adapter.detect_status_signal("plain output"), None);
    }

    #[test]
    fn exposes_flags() {
        let adapter = AntigravityAdapter;
        assert_eq!(adapter.cli_name(), "antigravity");
        assert_eq!(adapter.auto_approve_flag(), Some("--dangerously-skip-permissions"));
        assert_eq!(adapter.model_flag(), Some("--model"));
        assert_eq!(adapter.prompt_flag(), Some("-i"));
    }
}
