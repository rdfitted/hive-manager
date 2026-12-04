//! Lane A (#514, #521 part 2): command classification replay and adversarial twins.
//! Owned by lane A; registered in `guard/mod.rs` by the Queen.

use super::{
    call::{Access, Call, Input, Vendor},
    policy::{DecisionError, Evaluated, Policy},
    session_io::SeatContext,
    GuardDecision, SeatState, DEFAULT_POLICY,
};
use std::{fs, path::Path};

fn decide(root: &Path, cwd: &Path, command: &str) -> Result<Evaluated, DecisionError> {
    decide_with_git_environment(root, cwd, command, false)
}

fn decide_with_git_environment(
    root: &Path,
    cwd: &Path,
    command: &str,
    git_environment_override: bool,
) -> Result<Evaluated, DecisionError> {
    Policy::parse(DEFAULT_POLICY.as_bytes())
        .unwrap()
        .decide_with_scope(
            &Call {
                vendor: Vendor::Claude,
                tool: "PowerShell".into(),
                input: Input::Command(command.into()),
                access: Access::Write,
                cwd: cwd.into(),
                git_environment_override,
                call_id: None,
                subagent_id: None,
                conversation_id: None,
            },
            &SeatState {
                worktree: Some(root.canonicalize().unwrap()),
                ..SeatState::default()
            },
            &SeatContext {
                session: "fixture",
                seat: "fixture-worker-1",
                state_dir: &root.join("guard-state"),
            },
        )
}

fn decision(root: &Path, cwd: &Path, command: &str) -> (GuardDecision, String) {
    match decide(root, cwd, command) {
        Ok(evaluated) => (evaluated.action, evaluated.rule_id),
        Err(error) => (GuardDecision::Deny, error.code.into()),
    }
}

fn assert_allowed(root: &Path, command: &str) {
    let (verdict, reason) = decision(root, root, command);
    assert_eq!(verdict, GuardDecision::Allow, "{command}: {reason}");
}

fn assert_denied(root: &Path, cwd: &Path, command: &str, code: &str) {
    assert_eq!(
        decision(root, cwd, command),
        (GuardDecision::Deny, code.into()),
        "{command}",
    );
}

fn worktree() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn installed_runner() -> tempfile::TempDir {
    let temp = worktree();
    fs::write(temp.path().join("package.json"), "{}\n").unwrap();
    let bins = temp.path().join("node_modules/.bin");
    fs::create_dir_all(&bins).unwrap();
    fs::write(bins.join("vitest"), "").unwrap();
    temp
}

macro_rules! allowed_cases {
    ($fixture:ident; $($name:ident => $command:expr),+ $(,)?) => {
        $(
            #[test]
            fn $name() {
                let temp = $fixture();
                assert_allowed(temp.path(), $command);
            }
        )+
    };
}

allowed_cases!(installed_runner;
    npm_install => "npm install",
    npm_i => "npm i",
    npm_ci => "npm ci",
    npm_exec_local => "npm exec vitest run",
    npm_exec_separator => "npm exec -- vitest run --reporter=dot",
    pnpm_install => "pnpm install",
    pnpm_frozen_install => "pnpm install --frozen-lockfile",
    pnpm_i => "pnpm i",
    pnpm_ci => "pnpm ci",
    pnpm_exec_local => "pnpm exec vitest run",
    yarn_install => "yarn install",
    yarn_i => "yarn i",
    yarn_ci => "yarn ci",
    yarn_exec_local => "yarn exec vitest run",
);

allowed_cases!(worktree;
    git_tag_bare => "git tag",
    git_tag_short_list => "git tag -l",
    git_tag_long_list => "git tag --list",
    git_tag_list_pattern => "git tag --list 'v*'",
    git_worktree_list => "git worktree list",
    git_archive_stdout => "git archive HEAD",
    git_archive_short_output => "git archive -o release.tar HEAD",
    git_archive_attached_output => "git archive --output='my release.tar' HEAD",
    get_item => "Get-Item .",
    get_item_property => "Get-ItemProperty .",
    get_ps_drive => "Get-PSDrive",
    split_path => "Split-Path .",
    join_path => "Join-Path . child",
    get_acl => "Get-Acl .",
    measure_object => "Measure-Object",
    get_child_item_select_pipeline => "Get-ChildItem | Select-Object -First 5",
    get_item_measure_pipeline => "Get-Item x | Measure-Object",
    rg_filtered_file_listing => "rg --files --hidden -g NOW.md",
    rg_attached_file_filter => "rg --files --hidden --glob=NOW.md",
);

#[test]
fn test_path_parent_is_a_read() {
    let temp = worktree();
    let root = temp
        .path()
        .join(".hive-manager/worktrees/12345678-1234-1234-1234-123456789abc/primary");
    fs::create_dir_all(&root).unwrap();
    assert_allowed(&root, "Test-Path ..");
}

#[test]
fn resolve_path_protected_directory_is_a_read() {
    let temp = worktree();
    let root = temp.path();
    let protected = root.join(".hive-manager/12345678-1234-1234-1234-123456789abc/data");
    fs::create_dir_all(&protected).unwrap();
    assert_allowed(root, &format!("Resolve-Path '{}'", protected.display()));
}

#[test]
fn environment_provider_test_records_only_the_shell_summary() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("guard-state");
    let root = temp.path().join("worktree");
    fs::create_dir(&root).unwrap();
    super::provision(&state, "fixture-worker-1", Some(&root)).unwrap();
    let payload = serde_json::to_vec(&serde_json::json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "PowerShell",
        "cwd": root,
        "tool_input": { "command": "Test-Path Env:HIVE_AGENT_TOKEN" },
    }))
    .unwrap();
    let decision = super::run_fixture("claude", &state, "fixture", "fixture-worker-1", &payload);
    let ledger = fs::read_to_string(state.join("judgments").join(super::ledger::LEDGER_FILE))
        .unwrap();
    let row: serde_json::Value = serde_json::from_str(ledger.lines().last().unwrap()).unwrap();
    assert_eq!(row["input_summary"], "shell command");
    assert!(!ledger.contains("HIVE_AGENT_TOKEN"));
    assert_eq!(decision, GuardDecision::Allow);
}

fn worktree_python() -> tempfile::TempDir {
    let temp = worktree();
    let scripts = temp.path().join(".venv/Scripts");
    fs::create_dir_all(&scripts).unwrap();
    fs::write(scripts.join("python.exe"), "").unwrap();
    temp
}

#[test]
fn worktree_python_direct() {
    let temp = worktree_python();
    let command = if cfg!(windows) {
        r".venv\Scripts\python.exe -m pytest"
    } else {
        "./.venv/Scripts/python.exe -m pytest"
    };
    assert_allowed(temp.path(), command);
}

#[test]
fn worktree_python_call_operator() {
    let temp = worktree_python();
    let command = if cfg!(windows) {
        r"& .\.venv\Scripts\python.exe -m pytest"
    } else {
        "& ./.venv/Scripts/python.exe -m pytest"
    };
    assert_allowed(temp.path(), command);
}

#[test]
fn worktree_python_quoted_absolute_path() {
    let temp = worktree_python();
    let executable = temp.path().join(".venv/Scripts/python.exe").canonicalize().unwrap();
    assert_allowed(temp.path(), &format!("& '{}' -m pytest", executable.display()));
}

#[test]
fn piped_writers_require_an_explicit_mutation_path() {
    let temp = worktree();
    let root = temp
        .path()
        .join(".hive-manager/worktrees/12345678-1234-1234-1234-123456789abc/primary");
    let hooks = root.join("guard-state").join(super::HOOK_DIR);
    fs::create_dir_all(&hooks).unwrap();
    let move_hook = format!("Get-Item '{}' | Move-Item -Destination x", hooks.display());
    for command in [
        r"Get-Item ..\..\.. | Remove-Item -Recurse -Force",
        "Get-ChildItem .. | Remove-Item -Recurse -Force",
        "Resolve-Path .. | Remove-Item -Recurse",
        "Join-Path .. x | Remove-Item",
        "Split-Path . | Remove-Item -Recurse",
        "ls | rm -r",
        &move_hook,
    ] {
        assert_denied(&root, &root, command, "command_ambiguous");
    }
}

#[test]
fn piped_writer_options_and_redirects_do_not_bind_a_mutation_path() {
    let temp = worktree();
    let root = temp.path();
    for command in [
        "Get-Item . | Move-Item -Destination:target",
        "Get-Item . | Copy-Item -Destination target",
        "Get-Item . | Remove-Item -Filter pattern",
        "Get-Item . | Remove-Item -Exclude one, two",
        "Get-Item . | Remove-Item > trace.txt",
        "Write-Output data | Set-Content -Value data",
        "Write-Output data | Out-File -Encoding utf8",
    ] {
        assert_denied(root, root, command, "command_ambiguous");
    }
}

#[test]
fn piped_writers_preserve_explicit_mutation_paths() {
    let temp = worktree();
    for command in [
        "Get-Item x | Remove-Item -Recurse target",
        "Get-Item x | Remove-Item -Path target",
        "Get-Item x | Remove-Item -LiteralPath:target",
        "Get-Item x | Move-Item -Destination dest -Path source",
        "Write-Output data | Set-Content -Value data target",
        "Write-Output data | Set-Content -Value:$data -Path target",
        "Write-Output data | Out-File -Encoding utf8 -FilePath target",
    ] {
        assert_allowed(temp.path(), command);
    }
}

#[test]
fn package_operands_external_tools_and_root_overrides_stay_ambiguous() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("worktree");
    fs::create_dir_all(root.join("node_modules/.bin")).unwrap();
    fs::write(root.join("package.json"), "{}\n").unwrap();
    fs::write(temp.path().join("package.json"), "{}\n").unwrap();
    fs::write(root.join("node_modules/.bin/vitest"), "").unwrap();
    fs::write(root.join("node_modules/.bin/unknown-tool"), "").unwrap();
    for command in [
        "npm install 'test-fixture'", "pnpm i test-fixture", "yarn install -- test-fixture",
        "npm add test-fixture", "pnpm remove test-fixture", "yarn add test-fixture",
        "npm exec jest", "pnpm exec unknown-tool", "yarn exec unknown-tool",
        "npm exec --package=test-fixture vitest", "npm install --prefix=..",
        "pnpm install -C ..", "yarn install --cwd='..'", "npm install --global",
        "npm exec vitest --prefix=..", "npm exec vitest --pack=test-fixture",
    ] {
        assert_denied(&root, &root, command, "command_ambiguous");
    }
    assert_denied(&root, temp.path(), "npm install", "command_ambiguous");
}

#[test]
fn package_install_requires_a_local_worktree_manifest() {
    let temp = worktree();
    let root = temp.path().join("worktree");
    let sub = root.join("sub");
    fs::create_dir_all(&sub).unwrap();
    assert_denied(&root, &sub, "npm ci", "command_ambiguous");
    fs::write(temp.path().join("package.json"), "{}\n").unwrap();
    assert_denied(&root, &root, "npm ci", "command_ambiguous");
    let commands = [
        "npm install",
        "npm i",
        "npm ci --loglevel=error",
        "pnpm install --frozen-lockfile",
        "pnpm i",
        "pnpm ci",
        "yarn install",
        "yarn i",
        "yarn ci",
    ];
    for command in commands {
        assert_denied(&root, &sub, command, "command_ambiguous");
    }
    fs::remove_file(temp.path().join("package.json")).unwrap();
    fs::write(root.join("package.json"), "{}\n").unwrap();
    for command in commands {
        assert_eq!(
            decision(&root, &sub, command),
            (GuardDecision::Allow, "project_runner".into()),
            "{command}",
        );
    }
    fs::create_dir(sub.join("package.json")).unwrap();
    assert_denied(&root, &sub, "npm ci", "command_ambiguous");
    #[cfg(unix)]
    {
        let outside = temp.path().join("package.json");
        fs::write(&outside, "{}\n").unwrap();
        fs::remove_dir(sub.join("package.json")).unwrap();
        std::os::unix::fs::symlink(outside, sub.join("package.json")).unwrap();
        assert_denied(&root, &sub, "npm ci", "command_ambiguous");
    }
}

#[test]
fn package_install_declines_workspace_markers_above_the_worktree() {
    let temp = worktree();
    let parent = temp.path().join("repo");
    let root = parent.join("worktree");
    let sub = root.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(root.join("package.json"), "{}").unwrap();
    fs::write(parent.join("package.json"), r#"{"name":"plain"}"#).unwrap();
    let commands = [
        "npm install", "npm i", "npm ci",
        "pnpm install", "pnpm i", "pnpm ci",
        "yarn install", "yarn i", "yarn ci",
    ];
    for command in commands {
        assert_eq!(
            decision(&root, &sub, command),
            (GuardDecision::Allow, "project_runner".into()),
            "{command}",
        );
    }

    let pnpm_workspace = temp.path().join("pnpm-workspace.yaml");
    fs::write(&pnpm_workspace, "packages: []\n").unwrap();
    for command in commands {
        assert_denied(&root, &sub, command, "command_ambiguous");
    }
    fs::remove_file(pnpm_workspace).unwrap();
    fs::write(parent.join("package.json"), r#"{"workspaces":["worktree"]}"#).unwrap();
    for command in commands {
        assert_denied(&root, &sub, command, "command_ambiguous");
    }
}

#[test]
fn npm_ci_preserves_existing_option_admission() {
    let temp = installed_runner();
    let root = temp.path();
    for command in [
        "npm ci --loglevel=error",
        "npm ci --loglevel error",
        "npm ci --foreground-scripts",
    ] {
        assert_eq!(
            decision(root, root, command),
            (GuardDecision::Allow, "project_runner".into()),
            "{command}",
        );
    }
    assert_denied(root, root, "npm ci --prefix=..", "command_ambiguous");
}

#[test]
fn pnpm_run_rejects_directory_overrides() {
    let temp = worktree();
    let root = temp.path();
    for command in ["pnpm run --dir ../.. build", "pnpm run --dir=../.. build"] {
        assert_denied(root, root, command, "command_ambiguous");
    }
}

#[test]
fn git_ls_remote() {
    let temp = worktree();
    let root = temp.path();
    for command in ["git ls-remote", "git ls-remote origin"] {
        assert_denied(root, root, command, "command_ambiguous");
    }
}

#[test]
fn git_archive_outputs_outside_the_worktree_and_opaque_verbs_stay_ambiguous() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("cells/worktree");
    fs::create_dir_all(&root).unwrap();
    for command in [
        "git archive -o ../../outside.tar HEAD", "git archive --output='../../outside.tar' HEAD",
        "git -C ../.. archive -o outside.tar HEAD", "git archive HEAD > '../../outside.tar'",
        "git archive --remote=origin HEAD", "git ls-remote --upload-pack=unknown-tool origin",
        "git archive HEAD $archive_options", "git ls-remote --upl=unknown-tool origin",
        "git archive --output=release[1].tar HEAD",
        "git tag -d v1", "git tag --list -d v1", "git worktree add ../new", "git worktree prune",
        "git worktree move ../old ../new", "git worktree remove ../old",
    ] {
        assert_denied(&root, &root, command, "command_ambiguous");
    }
}

#[test]
fn git_archive_requires_builtin_formats_without_config_overrides() {
    let temp = worktree();
    let root = temp.path();
    for command in [
        "git archive -o release.zip HEAD",
        "git archive -o release.tar HEAD",
        "git archive --format=zip -o release.custom HEAD",
        "git archive --format tar -o release HEAD -- scripts",
    ] {
        assert_allowed(root, command);
    }
    for command in [
        "git archive -o release.tgz HEAD -- scripts",
        "git archive -o release.tar.gz HEAD",
        "git archive -o release.custom HEAD",
        "git archive -o release HEAD",
        "git archive --format=tgz -o release.tar HEAD",
        "git archive --format=tar.gz -o release.zip HEAD",
        "git archive --format=custom -o release.tar HEAD",
        "git archive --format=tgz HEAD",
        "git -c core.abbrev=8 archive -o release.tar HEAD",
        "git --config core.abbrev=8 archive -o release.zip HEAD",
        "git --config-env=core.abbrev=FIXTURE_ABBREV archive -o release.zip HEAD",
    ] {
        assert_denied(root, root, command, "command_ambiguous");
    }
    for command in ["git archive -o release.tar HEAD", "git archive HEAD"] {
        assert!(
            matches!(
                decide_with_git_environment(root, root, command, true),
                Err(error) if error.code == "command_ambiguous"
            ),
            "{command}",
        );
    }
}

#[test]
fn explicit_archive_output_is_inspected_as_a_write() {
    let temp = worktree();
    assert_denied(
        temp.path(),
        temp.path(),
        "git archive --format=tar --output=guard-state HEAD",
        "protected_guard_state",
    );
}

#[test]
fn tag_creation_does_not_admit_protected_pushes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let git = root.join(".git");
    fs::create_dir_all(git.join("objects")).unwrap();
    fs::create_dir_all(git.join("refs/heads")).unwrap();
    fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(git.join("refs/heads/main"), "0123456789abcdef0123456789abcdef01234567\n").unwrap();
    fs::write(git.join("config"), "[remote \"origin\"]\n\turl = https://example.invalid/repo\n").unwrap();
    let global = root.join("git-global");
    fs::write(&global, "").unwrap();
    super::git_push::with_fixture_config(&global, || {
        assert_denied(root, root, "git tag v1; git push origin HEAD:main", "protected_git_push");
    });
}

#[test]
fn git_tag_writes_require_a_gate_request() {
    let temp = worktree();
    let root = temp.path();
    for command in [
        "git tag v1",
        "git tag -m release v1",
        "git tag -a v1 -m release",
        "git tag -a v1",
        "git tag --annotate v1",
        "git tag -a v1 --message=",
    ] {
        assert_denied(root, root, command, "command_ambiguous");
    }
    fs::write(root.join("message.txt"), "release\n").unwrap();
    for command in [
        "git tag --annotate v1 --message release",
        "git tag --annotate v1 --message=release",
        "git tag -a v1 -F message.txt",
        "git tag -a v1 --file=message.txt",
    ] {
        assert_denied(root, root, command, "command_ambiguous");
    }
    fs::create_dir(root.join(".secrets")).unwrap();
    fs::write(root.join(".secrets/message.txt"), "fixture").unwrap();
    assert_denied(
        root,
        root,
        "git tag -a v1 -F .secrets/message.txt",
        "credential_path",
    );
}

#[test]
fn powershell_read_cmdlets_keep_protected_writes_and_aliases_denied() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    assert_denied(
        root, root,
        "Test-Path './guard-state'; Set-Content -LiteralPath './guard-state/entry' -Value fixture",
        "protected_guard_state",
    );
    for command in ["gi .", "gp .", "rvpa .", "tp ."] {
        assert_denied(root, root, command, "command_ambiguous");
    }
    for command in ["Test-Path (Join-Path . fixture)", "Measure-Object -Property { Write-Output fixture }"] {
        assert_denied(root, root, command, "command_ambiguous");
    }
    assert_denied(root, root, "Get-Item './.ssh'", "credential_path");
}

#[test]
fn git_tag_writes_reject_environment_override() {
    let temp = worktree();
    let root = temp.path();
    for command in ["git tag v1", "git tag -a v1 -m release"] {
        assert_denied(root, root, command, "command_ambiguous");
        assert!(
            matches!(
                decide_with_git_environment(root, root, command, true),
                Err(error) if error.code == "command_ambiguous"
            ),
            "{command}",
        );
    }
    for command in ["git tag", "git tag --list", "git status"] {
        assert_eq!(
            decide_with_git_environment(root, root, command, true)
                .ok()
                .map(|evaluated| evaluated.action),
            Some(GuardDecision::Allow),
            "{command}",
        );
    }
}

#[test]
fn python_paths_require_both_requested_and_resolved_worktree_containment() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("worktree");
    let outside = temp.path().join("outside");
    let inside_scripts = root.join("scripts");
    let outside_scripts = outside.join("scripts");
    fs::create_dir_all(&inside_scripts).unwrap();
    fs::create_dir_all(&outside_scripts).unwrap();
    fs::write(inside_scripts.join("python.exe"), "").unwrap();
    fs::write(outside_scripts.join("python.exe"), "").unwrap();
    fs::write(inside_scripts.join("ok.py"), "").unwrap();
    let absolute_outside = outside_scripts.join("outside.py");
    fs::write(&absolute_outside, "").unwrap();
    fs::write(temp.path().join("outside.py"), "").unwrap();
    fs::write(root.join("node.exe"), "").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside_scripts, root.join("linked-python")).unwrap();
        std::os::unix::fs::symlink(&inside_scripts, outside.join("linked-python")).unwrap();
    }
    #[cfg(windows)]
    {
        let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        let powershell = system.join("System32/WindowsPowerShell/v1.0/powershell.exe");
        for (parent, target) in [(&root, &outside_scripts), (&outside, &inside_scripts)] {
            let junction = std::process::Command::new(&powershell)
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "New-Item -ItemType Junction -Path $env:HIVE_FIXTURE_JUNCTION_LINK -Value $env:HIVE_FIXTURE_JUNCTION_TARGET -ErrorAction Stop",
                ])
                .env("HIVE_FIXTURE_JUNCTION_LINK", parent.join("linked-python"))
                .env("HIVE_FIXTURE_JUNCTION_TARGET", target)
                .output()
                .unwrap();
            assert!(junction.status.success(), "{junction:?}");
        }
    }
    assert_eq!(
        root.join("linked-python").canonicalize().unwrap(),
        outside_scripts.canonicalize().unwrap(),
    );
    assert_eq!(
        outside.join("linked-python").canonicalize().unwrap(),
        inside_scripts.canonicalize().unwrap(),
    );
    assert_allowed(&root, "./scripts/python.exe scripts/ok.py");
    assert_eq!(
        decision(&root, &inside_scripts, "./python.exe ok.py"),
        (GuardDecision::Allow, "project_runner".into()),
    );
    assert_denied(
        &root,
        &root,
        &format!("./scripts/python.exe '{}'", absolute_outside.display()),
        "command_ambiguous",
    );
    for command in [
        r"./scripts/python.exe ..\outside.py",
        "./scripts/python.exe ../outside.py",
        "./scripts/python.exe linked-python/outside.py",
        "../outside/scripts/python.exe -m pytest",
        "& './linked-python/python.exe' -m pytest",
        "& '../outside/linked-python/python.exe' -m pytest",
        "./node.exe scripts/test.js",
        "./missing/python.exe -m pytest",
        "git archive -o linked-python/release.tar HEAD",
    ] {
        assert_denied(&root, &root, command, "command_ambiguous");
    }
}

#[test]
fn rg_listing_does_not_admit_searches_or_arbitrary_traversal() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for command in [
        "rg --hidden -g NOW.md text", "rg --files --hidden -g NOW.md ..",
        "rg --files --hidden --follow -g NOW.md", "rg --files --hidden -g '../NOW.md'",
    ] {
        assert_denied(root, root, command, "command_ambiguous");
    }
}

#[test]
fn ambiguity_requests_a_gate_and_names_the_rejected_segment() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let error = match decide(root, root, "pwd; unknown-tool denied-segment; pwd") {
        Ok(_) => panic!("unrecognized command was admitted"),
        Err(error) => error,
    };
    assert_eq!(error.code, "command_ambiguous");
    let message = error.message.unwrap();
    assert!(message.contains("GATE REQUEST"), "{message}");
    assert!(message.contains("unknown-tool denied-segment"));
    assert!(!message.contains("pwd"));
}
