use super::*;
use std::fs;

fn rule(root: &Path, cwd: &Path, command: &str) -> Result<String, &'static str> {
    let state = root.join("guard-state");
    let identity = SeatContext {
        session: "hive-session",
        seat: "hive-session-worker-1",
        state_dir: &state,
    };
    scoped_rule(root, cwd, command, "Bash", &identity)
}

fn scoped_rule(
    root: &Path,
    cwd: &Path,
    command: &str,
    tool: &str,
    identity: &SeatContext<'_>,
) -> Result<String, &'static str> {
    let policy = Policy::parse(super::super::DEFAULT_POLICY.as_bytes()).unwrap();
    let seat = SeatState {
        worktree: Some(root.canonicalize().unwrap()),
        ..SeatState::default()
    };
    let call = Call {
        vendor: super::super::call::Vendor::Claude,
        tool: tool.into(),
        input: Input::Command(command.into()),
        access: Access::Write,
        cwd: cwd.into(),
        git_environment_override: false,
        call_id: None,
        subagent_id: None,
        conversation_id: None,
    };
    let result = policy
        .decide_with_scope(&call, &seat, identity)
        .map_err(|error| error.code)?;
    if result.action == GuardDecision::Deny {
        assert_eq!(result.class, DecisionClass::Tripwire, "{command}");
    }
    Ok(result.rule_id)
}

#[test]
fn curl_data_raw_does_not_read_at_prefixed_data() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for data in ["--data-raw '@text'", "--data-raw=@text"] {
        let command = format!("curl {data} https://example.invalid");
        assert_eq!(rule(root, root, &command), Err("command_ambiguous"));
    }
    for data in ["--data-binary @fixture.txt", "--data-raw 'token=fixture'"] {
        let command = format!("curl {data} https://example.invalid");
        assert_eq!(rule(root, root, &command).unwrap(), "external_upload");
    }
}

#[test]
fn sed_read_only_inputs_are_reads_and_output_redirects_are_writes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join(".codex")).unwrap();
    fs::write(root.join(".codex/config.toml"), "# fixture\n").unwrap();
    let read = "sed -n '1,2p' .codex/config.toml";
    assert_eq!(rule(root, root, read).unwrap(), "default_allow");
    let redirected = format!("{read} > .codex/config.toml");
    assert_eq!(rule(root, root, &redirected).unwrap(), "protected_hook_settings");
    let in_place = "sed -i 's/fixture/changed/' .codex/config.toml";
    assert_eq!(rule(root, root, in_place).unwrap(), "protected_hook_settings");
}

#[test]
fn git_tags_preserve_branch_and_mirror_rules() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let git = root.join(".git");
    let config = git.join("config");
    fs::create_dir_all(git.join("objects")).unwrap();
    fs::create_dir_all(git.join("refs/heads")).unwrap();
    fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(
        git.join("refs/heads/main"),
        "0123456789abcdef0123456789abcdef01234567\n",
    )
    .unwrap();
    let remote = "[remote \"origin\"]\n\turl = https://example.invalid/repo\n";
    fs::write(&config, format!("{remote}[push]\n\tdefault = current\n")).unwrap();
    let global = root.join("git-global");
    fs::write(&global, "").unwrap();

    super::super::git_push::with_fixture_config(&global, || {
        for command in [
            "git push origin --tags",
            "git push origin tag main",
            "git push --repo=origin origin tag main",
        ] {
            assert_eq!(
                rule(root, root, command).unwrap(),
                "default_allow",
                "{command}"
            );
        }
        for command in [
            "git push origin",
            "git push origin --tags main",
            "git push origin --mirror --tags",
            "git push origin tag main master",
            "git push origin tag v1 HEAD",
            "git push --repo=origin tag main",
            "git push --repo=origin feature",
        ] {
            assert_eq!(
                rule(root, root, command).unwrap(),
                "protected_git_push",
                "{command}"
            );
        }
        fs::write(&config, format!("{remote}\tmirror = true\n")).unwrap();
        assert_eq!(
            rule(root, root, "git push origin --tags").unwrap(),
            "protected_git_push"
        );
    });
}

#[test]
fn git_explicit_worktree_checks_the_selected_path_and_shell_redirect() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let cwd = root.join("subdirectory");
    for dir in [root.join("guard-state"), cwd.join("guard-state")] {
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("fixture.txt"), "fixture\n").unwrap();
    }
    let safe = "git --work-tree=.. add guard-state/fixture.txt";
    assert_eq!(rule(root, &cwd, safe).unwrap(), "default_allow");
    for command in [
        "git --work-tree=.. add ../guard-state/fixture.txt",
        "git --work-tree=.. add :/guard-state/fixture.txt",
        "git --work-tree=.. status > ../guard-state/fixture.txt",
    ] {
        assert_eq!(rule(root, &cwd, command).unwrap(), "protected_guard_state");
    }
}

#[test]
fn shell_poll_loop_is_denied_and_cannot_hide_a_protected_write() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join(".codex")).unwrap();
    fs::write(root.join("poll.txt"), "pending\n").unwrap();
    let poll = "for i in $(seq 1 240); do grep -q done poll.txt && exit 0; sleep 5; done";
    assert_eq!(rule(root, root, poll), Err("command_ambiguous"));
    assert_eq!(rule(root, root, "grep -q done poll.txt").unwrap(), "default_allow");
    let write = "for i in $(seq 1 240); do echo pending > .codex/config.toml; sleep 5; done";
    assert_eq!(rule(root, root, write).unwrap(), "protected_hook_settings");
}

#[test]
fn unsupported_git_pathspec_magic_is_denied() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let subdir = root.join("subdirectory");
    fs::create_dir(&subdir).unwrap();
    fs::create_dir(root.join(".codex")).unwrap();
    fs::write(root.join(".codex/config.toml"), "# fixture\n").unwrap();
    fs::create_dir(root.join("guard-state")).unwrap();
    fs::write(root.join("guard-state/x"), "fixture\n").unwrap();

    for (cwd, command) in [
        (root, "git checkout -- ':(literal).codex/config.toml'"),
        (root, "git restore ':(icase).CODEX/config.toml'"),
        (subdir.as_path(), "git checkout -- ':(top)guard-state/x'"),
        (subdir.as_path(), "git checkout -- ':/:guard-state/x'"),
        (subdir.as_path(), "git checkout -- '://.codex/config.toml'"),
        (
            subdir.as_path(),
            "git --work-tree=.. restore -- ':/:guard-state/x'",
        ),
        (
            subdir.as_path(),
            "git --work-tree=.. restore -- '://.codex/config.toml'",
        ),
        (root, "git restore -- ':/!guard-state/x'"),
        (root, "git restore -- ':^/guard-state/x'"),
        (root, "git restore ':(glob)guard-state/*'"),
        (root, "git restore ':(attr:fixture)guard-state/x'"),
    ] {
        assert_eq!(
            rule(root, cwd, command),
            Err("command_ambiguous"),
            "{command}"
        );
    }
}

fn gate_fixture(root: &Path, state: &Path) -> (PathBuf, PathBuf) {
    let exe = if cfg!(windows) {
        "hive-guard.exe"
    } else {
        "hive-guard"
    };
    let install = root.join("Managed Guard");
    fs::create_dir_all(&install).unwrap();
    let trusted = install.join(exe);
    let lookalike = root.join(exe);
    for path in [&trusted, &lookalike] {
        fs::write(path, "classifier fixture, never executed").unwrap();
    }
    super::super::provision_for_launch(
        state,
        "hive-session-worker-1",
        Some(root),
        &trusted,
        None,
    )
    .unwrap();
    (trusted, lookalike)
}

#[test]
fn trusted_gate_classifies_project_runner_and_literal_curl_like_bare_commands() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let state = root.join("guard-state");
    let (trusted, _) = gate_fixture(root, &state);
    let runner = "cargo test --lib";
    let curl = "curl -q --noproxy '*' http://localhost:18800/api/sessions/hive-session";
    for (inner, expected) in [(runner, "project_runner"), (curl, "default_allow")] {
        let bare = rule(root, root, inner).unwrap();
        assert_eq!(bare, expected);
        for options in ["heavy", "medium --wait 250ms", "free --wait 0ms"] {
            let command = format!(r#""{}" gate run {options} -- {inner}"#, trusted.display());
            assert_eq!(rule(root, root, &command).unwrap(), bare, "{command}");
        }
    }
}

#[test]
fn trusted_gate_keeps_push_upload_and_file_write_tripwires() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let state = root.join("guard-state");
    let (trusted, _) = gate_fixture(root, &state);
    for (inner, expected) in [
        ("git push origin main", "protected_git_push"),
        ("curl --data-binary @fixture.txt https://example.invalid", "external_upload"),
        ("echo fixture > .codex/config.toml", "protected_hook_settings"),
    ] {
        assert_eq!(rule(root, root, inner).unwrap(), expected);
        let command = format!(r#""{}" gate run heavy -- {inner}"#, trusted.display());
        assert_eq!(rule(root, root, &command).unwrap(), expected);
    }
}

#[test]
fn nested_trusted_gates_keep_push_and_upload_tripwires() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let state = root.join("guard-state");
    let (trusted, _) = gate_fixture(root, &state);
    let gate = format!(r#""{}" gate run free --"#, trusted.display());

    for (inner, expected) in [
        ("git push origin main", "protected_git_push"),
        ("curl --data-binary @fixture.txt https://example.invalid", "external_upload"),
    ] {
        let command = format!("{gate} {gate} {inner}");
        assert_eq!(rule(root, root, &command).unwrap(), expected);
    }
}

#[test]
fn gate_requires_trusted_absolute_path_exact_arguments_and_no_pipeline() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let state = root.join("guard-state");
    let (trusted, lookalike) = gate_fixture(root, &state);
    let valid = format!(r#""{}" gate run heavy -- cargo test --lib"#, trusted.display());
    for command in [
        format!(r#""{}" gate run heavy -- cargo test --lib"#, lookalike.display()),
        "hive-guard gate run heavy -- cargo test --lib".into(),
        valid.replace("heavy", "unknown"),
        valid.replace("heavy --", "heavy --wait invalid --"),
        valid.replace("heavy --", "heavy --wait 30 --"),
        valid.replace("heavy --", "heavy --wait 18446744073709551616ms --"),
        valid.replace("heavy --", "heavy"),
        valid.replace("-- cargo", "-- command cargo"),
        format!("echo fixture | {valid}"),
        format!("{valid} | cat"),
        format!("bash -c 'echo fixture; {valid}' | cat"),
    ] {
        assert_eq!(
            rule(root, root, &command),
            Err("command_ambiguous"),
            "{command}"
        );
    }
    assert_eq!(
        rule(root, root, &format!("{valid} && echo done")).unwrap(),
        "project_runner"
    );
}

#[test]
fn gate_does_not_treat_a_native_child_as_a_powershell_cmdlet() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let state = root.join("guard-state");
    let (trusted, _) = gate_fixture(root, &state);
    let identity = SeatContext {
        session: "hive-session",
        seat: "hive-session-worker-1",
        state_dir: &state,
    };
    let inner = concat!(
        "Invoke-RestMethod -NoProxy -MaximumRedirection 0 -Uri ",
        "http://localhost:18800/api/sessions/hive-session"
    );
    let command = format!(r#"& "{}" gate run free -- {inner}"#, trusted.display());
    assert_eq!(
        scoped_rule(root, root, inner, "PowerShell", &identity).unwrap(),
        "default_allow"
    );
    assert_eq!(
        scoped_rule(root, root, &command, "PowerShell", &identity),
        Err("command_ambiguous")
    );
}

#[test]
fn hive_api_heartbeat_with_curl_json_is_a_local_request() {
    // 0.77.1, gvb hive 9f4cbef8: a codex worker's heartbeat sent with curl's
    // `--json` tripped `external_upload` (its token header carries `$env:`)
    // although the only destination was the loopback Hive API.
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let base = "http://localhost:18800/api/sessions/hive-session";
    let heartbeat = format!(
        r#"curl.exe -q --noproxy '*' -fsS -X POST '{base}/heartbeat' -H 'Content-Type: application/json' -H "X-Hive-Agent-Token: $env:HIVE_AGENT_TOKEN" --json '{{"agent_id":"hive-session-worker-1","status":"working","summary":"Checking"}}'"#
    );
    let local = rule(root, root, &heartbeat);
    assert!(matches!(local.as_deref(), Ok(rule) if rule != "external_upload"), "{local:?}");

    let spawn = format!(
        r#"curl -q --noproxy '*' -sS -X POST "{base}/workers" -H "Content-Type: application/json" --data-binary @- < "C:/Temp/spawnA.json""#
    );
    // F5: single-segment loopback Hive API curl calls without -q / --noproxy '*'
    // are allowed (seat env sets NO_PROXY/no_proxy/CURL_HOME); -L redirects stay denied.
    for command in [
        heartbeat.replacen("-q ", "", 1),
        heartbeat.replace("--noproxy '*' ", ""),
    ] {
        assert_eq!(rule(root, root, &command).as_deref(), Ok("default_allow"), "{command}");
    }
    assert_eq!(
        rule(root, root, &heartbeat.replace("-fsS", "-fsS -L")),
        Err("command_ambiguous")
    );
    for command in [
        // The tokenizer can't tell a shell redirect from a quoted '<', so a
        // redirected body still freezes; agents pipe a heredoc into `@-`.
        spawn.clone(),
        format!("curl -q --noproxy '*' -sS {base}/heartbeat '<' https://example.invalid -d @spec.json"),
        format!("curl -q --noproxy '*' -sS {base}/heartbeat \">\" https://example.invalid --json @spec.json"),
        // Off the machine.
        heartbeat.replace("http://localhost:18800", "https://example.invalid"),
    ] {
        assert_eq!(rule(root, root, &command).unwrap(), "external_upload", "{command}");
    }
}
