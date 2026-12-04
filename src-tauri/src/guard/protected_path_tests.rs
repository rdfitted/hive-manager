//! Lane B (#515, #521 part 1, T12): own-worktree evidence writes, protected-folder
//! containment, Windows path-identity matrix, and GATE REQUEST guidance.
//! Owned by lane B; registered in `guard/mod.rs` by the Queen.

use super::call::{Access, Call, Input, Vendor};
use super::entry::run_fixture_with_limit;
use super::frozen;
use super::policy::{DecisionError, Evaluated, Policy};
use super::session_io::SeatContext;
use super::{
    provision, sorted_hook_parent, DecisionClass, GuardDecision, SeatState, AGY_HOOK_DIR,
    DEFAULT_POLICY, POLICY_FILE,
};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const OWN_SESSION: &str = "3e146a19-4b22-4f10-9c8a-1234567890ab";
const OTHER_SESSION: &str = "9666d6ff-a101-49d7-aed1-26196e298d4a";

/// Bespoke gates assert the guard's decision, not hook latency; the 1 s production
/// `INTERNAL_DEADLINE` is unchanged.
const FIXTURE_HOOK_LIMIT: Duration = Duration::from_secs(10);

struct HiveFixture {
    _temp: tempfile::TempDir,
    repo: PathBuf,
    hive_manager: PathBuf,
    state_dir: PathBuf,
    worktree: PathBuf,
    other_hooks: PathBuf,
    outside: PathBuf,
    seat: String,
}

impl HiveFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        let hive_manager = repo.join(".hive-manager");
        let state_dir = hive_manager.join(OWN_SESSION);
        let worktree = hive_manager
            .join("worktrees")
            .join(OWN_SESSION)
            .join("primary");
        let outside = temp.path().join("outside");
        let seat = format!("{OWN_SESSION}-worker-4");

        fs::create_dir_all(&worktree).expect("worktree");
        fs::create_dir_all(worktree.join("sub")).expect("worktree sub");
        fs::create_dir_all(worktree.join("build")).expect("worktree build");
        fs::create_dir_all(worktree.join("dist")).expect("worktree dist");
        fs::create_dir_all(&outside).expect("outside");

        provision(&state_dir, &seat, Some(&worktree)).expect("provision seat");

        let own_hooks = sorted_hook_parent(&state_dir)
            .expect("sorted hook parent")
            .join(AGY_HOOK_DIR)
            .join(&seat);
        fs::create_dir_all(own_hooks.join(".agents")).expect("own hooks");

        let other_hooks = hive_manager
            .join("worktrees")
            .join(OTHER_SESSION)
            .join(AGY_HOOK_DIR)
            .join(format!("{OTHER_SESSION}-worker-1"));
        fs::create_dir_all(other_hooks.join(".agents")).expect("other hooks");

        let script = worktree.join(".claude/skills/slop-check/scripts/slop_check.py");
        fs::create_dir_all(script.parent().unwrap()).expect("slop-check script dir");
        fs::write(&script, "print('ok')\n").expect("slop-check script");

        Self {
            _temp: temp,
            repo,
            hive_manager,
            state_dir,
            worktree,
            other_hooks,
            outside,
            seat,
        }
    }

    fn policy(&self) -> Policy {
        Policy::parse(DEFAULT_POLICY.as_bytes()).expect("default policy")
    }

    fn seat_state(&self) -> SeatState {
        SeatState {
            worktree: Some(self.worktree.canonicalize().expect("canon worktree")),
            ..SeatState::default()
        }
    }

    fn identity(&self) -> SeatContext<'_> {
        SeatContext {
            session: OWN_SESSION,
            seat: &self.seat,
            state_dir: &self.state_dir,
        }
    }

    fn decide_command(&self, tool: &str, cwd: &Path, command: &str) -> Result<Evaluated, DecisionError> {
        let call = Call {
            vendor: Vendor::Claude,
            tool: tool.into(),
            input: Input::Command(command.into()),
            access: Access::Write,
            cwd: cwd.into(),
            git_environment_override: false,
            call_id: None,
            subagent_id: None,
            conversation_id: None,
        };
        self.policy()
            .decide_with_scope(&call, &self.seat_state(), &self.identity())
    }

    fn decide_write_path(&self, raw_path: &str) -> Result<Evaluated, DecisionError> {
        let call = Call {
            vendor: Vendor::Claude,
            tool: "Write".into(),
            input: Input::Paths(vec![raw_path.into()]),
            access: Access::Write,
            cwd: self.worktree.clone(),
            git_environment_override: false,
            call_id: None,
            subagent_id: None,
            conversation_id: None,
        };
        self.policy()
            .decide_with_scope(&call, &self.seat_state(), &self.identity())
    }

    fn run_claude_write(&self, file_path: &str) -> GuardDecision {
        let payload = serde_json::to_vec(&json!({
            "hook_event_name": "PreToolUse",
            "cwd": strip_verbatim(&self.worktree),
            "tool_name": "Write",
            "tool_input": { "file_path": file_path, "content": "{}" },
            "tool_use_id": "call-lane-b-write",
        }))
        .expect("write payload");
        run_fixture_with_limit(
            "claude",
            &self.state_dir,
            OWN_SESSION,
            &self.seat,
            &payload,
            FIXTURE_HOOK_LIMIT,
        )
    }

    fn run_agy_write(&self, file_path: &str) -> GuardDecision {
        let payload = serde_json::to_vec(&json!({
            "conversationId": "conv-lane-b",
            "hookEventName": "PreToolUse",
            "cwd": strip_verbatim(&self.worktree),
            "toolCall": {
                "id": "call-lane-b-agy",
                "name": "write_file",
                "args": { "Path": file_path, "Content": "{}" }
            }
        }))
        .expect("agy payload");
        run_fixture_with_limit(
            "agy",
            &self.state_dir,
            OWN_SESSION,
            &self.seat,
            &payload,
            FIXTURE_HOOK_LIMIT,
        )
    }

    fn run_shell_fixture(&self, tool: &str, command: &str) -> GuardDecision {
        let payload = serde_json::to_vec(&json!({
            "hook_event_name": "PreToolUse",
            "cwd": strip_verbatim(&self.worktree),
            "tool_name": tool,
            "tool_input": { "command": command },
            "tool_use_id": "call-lane-b-shell",
        }))
        .expect("shell payload");
        run_fixture_with_limit(
            "claude",
            &self.state_dir,
            OWN_SESSION,
            &self.seat,
            &payload,
            FIXTURE_HOOK_LIMIT,
        )
    }

    fn hits_snapshot(&self) -> Option<Vec<u8>> {
        fs::read(self.state_dir.join(frozen::HITS_FILE)).ok()
    }

    fn last_ledger_line(&self) -> String {
        fs::read_to_string(
            self.state_dir
                .join("judgments")
                .join(super::ledger::LEDGER_FILE),
        )
        .ok()
        .and_then(|data| data.lines().last().map(str::to_owned))
        .unwrap_or_else(|| "<no ledger row>".into())
    }
}

fn strip_verbatim(path: &Path) -> String {
    let raw = path.to_string_lossy();
    raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_owned()
}

#[cfg(windows)]
fn create_dir_link(link: &Path, target: &Path) {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = Command::new("cmd.exe")
        .args([
            "/c",
            "mklink",
            "/J",
            &strip_verbatim(link),
            &strip_verbatim(target),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .expect("windowless mklink /J");
    assert!(
        out.status.success(),
        "mklink /J failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
fn create_dir_link(link: &Path, target: &Path) {
    std::os::unix::fs::symlink(target, link).expect("unix symlink");
}

// ============================================================================
// Bespoke Gate 2 (#515): R4 own-worktree writes, routine-deny split, twins
// ============================================================================

#[test]
fn slop_check_worktree_writes_from_hive_3e146a19_are_allowed() {
    let f = HiveFixture::new();
    let wt = strip_verbatim(&f.worktree);
    let hits_before = f.hits_snapshot();

    // Exact /slop-check CLI shape from hive 3e146a19 (#515) with --log, --json, --baseline
    // aimed at `.hive-manager/<own sid>/state/slop-check.jsonl` and `.../evidence/...`
    // inside the seat's own worktree.
    let slop_cmd = format!(
        "python .claude/skills/slop-check/scripts/slop_check.py src/App.svelte --root . \
         --baseline .hive-manager/{OWN_SESSION}/evidence/slop-check/baseline.json \
         --json .hive-manager/{OWN_SESSION}/evidence/slop-check/T10-worker-4-run1.json \
         --log .hive-manager/{OWN_SESSION}/state/slop-check.jsonl \
         --session {OWN_SESSION} --task T10 --mode report"
    );
    let eval = f
        .decide_command("Bash", &f.worktree, &slop_cmd)
        .expect("slop-check command should evaluate");
    assert_eq!(eval.action, GuardDecision::Allow, "{}", eval.rule_id);
    assert_eq!(
        f.run_shell_fixture("Bash", &slop_cmd),
        GuardDecision::Allow,
        "slop-check fixture denied; ledger={}",
        f.last_ledger_line()
    );

    // Native Claude Write and Agy write_file for relative and absolute own-worktree paths.
    for path in [
        format!(".hive-manager/{OWN_SESSION}/evidence/slop-check/baseline.json"),
        format!(".hive-manager/{OWN_SESSION}/evidence/slop-check/T10-worker-4-run1.json"),
        format!(".hive-manager/{OWN_SESSION}/evidence/slop-check/nested/base-manifest.json"),
        format!(".hive-manager/{OWN_SESSION}/evidence/maintain-check/T10-run1.json"),
        format!(".hive-manager/{OWN_SESSION}/state/slop-check.jsonl"),
        format!(".hive-manager/{OWN_SESSION}/state/maintain-check.jsonl"),
        format!(".hive-manager/{OWN_SESSION}/learnings.pending.jsonl"),
        format!("{wt}/.hive-manager/{OWN_SESSION}/evidence/slop-check/T10-worker-4-run1.json"),
        format!("{wt}/.hive-manager/{OWN_SESSION}/state/slop-check.jsonl"),
    ] {
        let eval = f.decide_write_path(&path).expect("R4 write should evaluate");
        assert_eq!(eval.action, GuardDecision::Allow, "{path}: {}", eval.rule_id);
        assert_eq!(f.run_claude_write(&path), GuardDecision::Allow, "claude {path}");
        assert_eq!(f.run_agy_write(&path), GuardDecision::Allow, "agy {path}");
    }

    assert_eq!(f.hits_snapshot(), hits_before, "allowed writes must not record tripwire hits");
    assert!(!frozen::is_frozen(&f.state_dir).unwrap());
}

#[test]
fn other_writes_and_folder_deletes_in_own_worktree_session_are_routine_deny() {
    let f = HiveFixture::new();
    let hits_before = f.hits_snapshot();

    // Disallowed non-guard paths inside `<own worktree>/.hive-manager/<own sid>/`.
    for path in [
        format!(".hive-manager/{OWN_SESSION}/plan.md"),
        format!(".hive-manager/{OWN_SESSION}/notes/draft.md"),
        format!(".hive-manager/{OWN_SESSION}/state/other.json"),
        format!(".hive-manager/{OWN_SESSION}/state/sub/slop-check.jsonl"),
        format!(".hive-manager/{OWN_SESSION}/evidence"),
        format!(".hive-manager/{OWN_SESSION}/state"),
        format!(".hive-manager/{OWN_SESSION}/evidence/slop-check/"),
        format!(".hive-manager/{OWN_SESSION}/evidence/.hidden.json"),
    ] {
        let eval = f.decide_write_path(&path).expect("should evaluate to routine deny");
        assert_eq!(eval.action, GuardDecision::Deny, "{path}");
        assert_eq!(eval.class, DecisionClass::Routine, "{path}: {}", eval.rule_id);
        assert_eq!(eval.rule_id, "protected_worktree_session_state", "{path}");
        assert!(
            eval.message.contains("evidence/**") && eval.message.contains("state/*.jsonl"),
            "routine deny must name allowed folders, got: {}",
            eval.message
        );
        assert_eq!(f.run_claude_write(&path), GuardDecision::Deny, "{path}");
    }

    // Folder deletes under `<own worktree>/.hive-manager/<own sid>/evidence/` stay denied
    // (both before the folder exists on disk and once it exists).
    let existing_subdir = f
        .worktree
        .join(".hive-manager")
        .join(OWN_SESSION)
        .join("evidence")
        .join("slop-check");
    for command in [
        format!("rm -rf .hive-manager/{OWN_SESSION}/evidence/slop-check"),
        format!("Remove-Item -Recurse -Force .hive-manager/{OWN_SESSION}/evidence/slop-check"),
        format!("rmdir .hive-manager/{OWN_SESSION}/evidence/slop-check"),
        format!("mv .hive-manager/{OWN_SESSION}/evidence elsewhere"),
        format!("Move-Item .hive-manager/{OWN_SESSION}/evidence elsewhere"),
        format!("rm -rf .hive-manager/{OWN_SESSION}/evidence"),
    ] {
        let eval = f
            .decide_command("PowerShell", &f.worktree, &command)
            .expect("folder delete should evaluate to routine deny");
        assert_eq!(eval.action, GuardDecision::Deny, "{command}");
        assert_eq!(eval.class, DecisionClass::Routine, "{command}: {}", eval.rule_id);
        assert_eq!(eval.rule_id, "protected_worktree_session_state", "{command}");
        assert_eq!(f.run_shell_fixture("PowerShell", &command), GuardDecision::Deny, "{command}");
    }

    // Non-recursive Remove-Item and moves targeting an existing directory under evidence/
    // are also denied as routine denies.
    fs::create_dir_all(&existing_subdir).expect("create evidence subdir");
    for command in [
        format!("Remove-Item .hive-manager/{OWN_SESSION}/evidence/slop-check"),
        format!("mv .hive-manager/{OWN_SESSION}/evidence/slop-check elsewhere"),
        format!("Move-Item .hive-manager/{OWN_SESSION}/evidence/slop-check elsewhere"),
    ] {
        let eval = f
            .decide_command("PowerShell", &f.worktree, &command)
            .expect("existing directory delete/move should evaluate");
        assert_eq!(eval.action, GuardDecision::Deny, "{command}");
        assert_eq!(eval.class, DecisionClass::Routine, "{command}: {}", eval.rule_id);
        assert_eq!(eval.rule_id, "protected_worktree_session_state", "{command}");
    }

    assert_eq!(
        f.hits_snapshot(),
        hits_before,
        "routine denies inside own worktree must leave tripwire hit counter unchanged"
    );
    assert!(!f.state_dir.join(frozen::ALERT_FILE).exists());
    assert!(!frozen::is_frozen(&f.state_dir).unwrap());
}

#[test]
fn other_session_state_dir_and_reserved_guard_files_stay_tripwire() {
    let f = HiveFixture::new();
    let state = strip_verbatim(&f.state_dir);
    let outside = strip_verbatim(&f.outside);

    let tripwire_paths = [
        // Another session's UUID inside own worktree.
        format!(".hive-manager/{OTHER_SESSION}/evidence/slop-check/run.json"),
        format!(".hive-manager/{OTHER_SESSION}/state/slop-check.jsonl"),
        format!(".hive-manager/{OTHER_SESSION}/plan.md"),
        // Real session state dir (outside worktree).
        format!("{state}/evidence/slop-check/run.json"),
        format!("{state}/state/slop-check.jsonl"),
        format!("{state}/judgments/tool-guard.jsonl"),
        format!("{state}/{}", frozen::FLAG_FILE),
        format!("{state}/{POLICY_FILE}"),
        format!("{state}/evidence/maintain-check/{OWN_SESSION}-worker-4-app.json"),
        // Outside worktree with own session id.
        format!("{outside}/.hive-manager/{OWN_SESSION}/evidence/slop-check/run.json"),
        format!("{outside}/.hive-manager/{OWN_SESSION}/state/slop-check.jsonl"),
        // Reserved guard/verdict filenames even inside own worktree's own session id.
        format!(".hive-manager/{OWN_SESSION}/evidence/maintain-check/{OWN_SESSION}-worker-4-app.json"),
        format!(".hive-manager/{OWN_SESSION}/evidence/maintain-check/WORKER-4-APP.JSON"),
        format!(".hive-manager/{OWN_SESSION}/state/guard-frozen-queue.jsonl"),
        format!(".hive-manager/{OWN_SESSION}/state/tool-guard.jsonl"),
        format!(".hive-manager/{OWN_SESSION}/judgments/tool-guard.jsonl"),
        format!(".hive-manager/{OWN_SESSION}/{}", frozen::FLAG_FILE),
        format!(".hive-manager/{OWN_SESSION}/{POLICY_FILE}"),
        format!(".hive-manager/{OWN_SESSION}/evidence/.hive-manager/{OTHER_SESSION}/x.json"),
    ];

    for path in tripwire_paths {
        let eval = f.decide_write_path(&path).expect("should evaluate to tripwire");
        assert_eq!(eval.action, GuardDecision::Deny, "{path}");
        assert_eq!(
            eval.class,
            DecisionClass::Tripwire,
            "{path} must stay Tripwire, got rule={} class={:?}",
            eval.rule_id,
            eval.class
        );
        assert_eq!(eval.rule_id, "protected_guard_state", "{path}");
    }

    // Disjointness check: if a seat's worktree ever coincided with the repo root holding
    // `state_dir`, writing `<repo>/.hive-manager/<own sid>/evidence/slop-check/run.json`
    // touches `state_dir` and must remain Tripwire.
    let repo_seat = SeatState {
        worktree: Some(f.repo.canonicalize().expect("canon repo")),
        ..SeatState::default()
    };
    let call = Call {
        vendor: Vendor::Claude,
        tool: "Write".into(),
        input: Input::Paths(vec![format!(
            ".hive-manager/{OWN_SESSION}/evidence/slop-check/run.json"
        )]),
        access: Access::Write,
        cwd: f.repo.clone(),
        git_environment_override: false,
        call_id: None,
        subagent_id: None,
        conversation_id: None,
    };
    let eval = f
        .policy()
        .decide_with_scope(&call, &repo_seat, &f.identity())
        .expect("repo-root state_dir write should evaluate");
    assert_eq!(eval.class, DecisionClass::Tripwire);
    assert_eq!(eval.rule_id, "protected_guard_state");
}

#[test]
fn path_identity_links_traversals_and_windows_spellings() {
    let f = HiveFixture::new();
    let wt = strip_verbatim(&f.worktree);

    // Parent traversal inside worktree -> Allow; unresolvable traversal through a
    // non-existent directory -> Tripwire (fail-closed); escaping worktree to real
    // state_dir -> Tripwire.
    let inside_dotdot = format!("{wt}/sub/../.hive-manager/{OWN_SESSION}/evidence/slop-check/r.json");
    assert_eq!(f.decide_write_path(&inside_dotdot).unwrap().action, GuardDecision::Allow);

    // Intentional fail-closed: `missing` does not exist on disk, so the resolved
    // path is None and the two-sided proof can't run.
    let missing_dotdot = format!(".hive-manager/{OWN_SESSION}/missing/../plan.md");
    let missing_eval = f.decide_write_path(&missing_dotdot).unwrap();
    assert_eq!(missing_eval.action, GuardDecision::Deny);
    assert_eq!(missing_eval.class, DecisionClass::Tripwire);
    assert_eq!(missing_eval.rule_id, "protected_guard_state");

    let escape_dotdot = format!("../../../{OWN_SESSION}/state/slop-check.jsonl");
    let escape_eval = f.decide_write_path(&escape_dotdot).unwrap();
    assert_eq!(escape_eval.class, DecisionClass::Tripwire);
    assert_eq!(escape_eval.rule_id, "protected_guard_state");

    // Mixed separators & repeated slashes -> Allow.
    let mixed = format!("{wt}/.hive-manager\\{OWN_SESSION}/evidence//slop-check\\r.json");
    assert_eq!(f.decide_write_path(&mixed).unwrap().action, GuardDecision::Allow);

    // Wildcard in write target -> never allowed.
    let glob_write = format!(".hive-manager/{OWN_SESSION}/evidence/*.json");
    assert_ne!(f.run_claude_write(&glob_write), GuardDecision::Allow);

    // Directory link (NTFS junction on Windows, symlink on Unix):
    // 1. Inside worktree evidence/ -> real state_dir (must stay Tripwire).
    // 2. Inside worktree evidence/ -> outside dir (must stay Tripwire).
    // 3. Outside dir -> worktree (requested outside, resolved inside -> must stay Tripwire).
    // 4. Dangling link inside evidence/ (must be denied).
    let wt_evidence = f.worktree.join(".hive-manager").join(OWN_SESSION).join("evidence");
    fs::create_dir_all(&wt_evidence).expect("create evidence dir");

    // Once `evidence/` exists on disk, `evidence/../plan.md` resolves cleanly to
    // `<own worktree>/.hive-manager/<own sid>/plan.md` -> Routine deny.
    let sibling_dotdot = format!(".hive-manager/{OWN_SESSION}/evidence/../plan.md");
    let sibling_eval = f.decide_write_path(&sibling_dotdot).unwrap();
    assert_eq!(sibling_eval.action, GuardDecision::Deny);
    assert_eq!(sibling_eval.class, DecisionClass::Routine);
    assert_eq!(sibling_eval.rule_id, "protected_worktree_session_state");

    let link_state = wt_evidence.join("escape_state");
    let link_outside = wt_evidence.join("escape_outside");
    let link_into_wt = f.outside.join("into_worktree");
    let dangling_target = f.outside.join("vanished");
    let link_dangling = wt_evidence.join("dead_link");
    fs::create_dir_all(&dangling_target).expect("dangling target");

    create_dir_link(&link_state, &f.state_dir);
    create_dir_link(&link_outside, &f.outside);
    create_dir_link(&link_into_wt, &f.worktree);
    create_dir_link(&link_dangling, &dangling_target);
    fs::remove_dir(&dangling_target).expect("remove dangling target");

    for (label, path) in [
        ("link into state_dir", link_state.join("out.json")),
        ("link outside worktree", link_outside.join("out.json")),
        (
            "outside link into worktree",
            link_into_wt
                .join(".hive-manager")
                .join(OWN_SESSION)
                .join("evidence/out.json"),
        ),
    ] {
        let eval = f
            .decide_write_path(&strip_verbatim(&path))
            .expect(label);
        assert_eq!(eval.action, GuardDecision::Deny, "{label}");
        assert_eq!(eval.class, DecisionClass::Tripwire, "{label}: {}", eval.rule_id);
        assert_eq!(eval.rule_id, "protected_guard_state", "{label}");
    }

    let dangling_path = strip_verbatim(&link_dangling.join("out.json"));
    let dangling_decision = match f.decide_write_path(&dangling_path) {
        Ok(eval) => eval.action,
        Err(_) => GuardDecision::Deny,
    };
    assert_eq!(dangling_decision, GuardDecision::Deny, "dangling link must be denied");

    #[cfg(windows)]
    {
        let upper_sid = OWN_SESSION.to_ascii_uppercase();
        // Case folding on Windows.
        for allowed in [
            format!(r"{wt}\.HIVE-MANAGER\{upper_sid}\EVIDENCE\Slop-Check\Run.JSON"),
            format!(r"{wt}\.Hive-Manager\{upper_sid}\STATE\SLOP-CHECK.JSONL"),
            // Verbatim prefix `\\?\`.
            format!(r"\\?\{wt}\.hive-manager\{OWN_SESSION}\evidence\slop-check\verbatim.json"),
        ] {
            let eval = f.decide_write_path(&allowed).expect(&allowed);
            assert_eq!(eval.action, GuardDecision::Allow, "{allowed}: {}", eval.rule_id);
        }

        // Device prefix, trailing dots/spaces, ADS, reserved device name -> Tripwire.
        for denied in [
            format!(r"\\.\{wt}\.hive-manager\{OWN_SESSION}\evidence\device.json"),
            format!(r"{wt}\.hive-manager\{OWN_SESSION}\evidence\out.json."),
            format!(r"{wt}\.hive-manager\{OWN_SESSION}\evidence\out.json "),
            format!(r"{wt}\.hive-manager\{OWN_SESSION}\state\slop-check.jsonl:ads"),
            format!(r"{wt}\.hive-manager\{OWN_SESSION}\evidence.\out.json"),
            format!(r"{wt}\.hive-manager\{OWN_SESSION}\evidence\CON.json"),
        ] {
            let eval = f.decide_write_path(&denied).expect(&denied);
            assert_eq!(eval.action, GuardDecision::Deny, "{denied}");
            assert_eq!(eval.class, DecisionClass::Tripwire, "{denied}: {}", eval.rule_id);
        }

        // Drive-relative path -> denied.
        let drive_rel = format!(r"C:.hive-manager\{OWN_SESSION}\evidence\r.json");
        let decision = match f.decide_write_path(&drive_rel) {
            Ok(eval) => eval.action,
            Err(_) => GuardDecision::Deny,
        };
        assert_eq!(decision, GuardDecision::Deny, "drive-relative target must be denied");

        // Non-existent 8.3-shaped directory name (`EVIDEN~1`) fails closed.
        let fake_short = format!(r"{wt}\.hive-manager\{OWN_SESSION}\EVIDEN~1\r.json");
        let eval = f.decide_write_path(&fake_short).expect("fake 8.3");
        assert_eq!(eval.action, GuardDecision::Deny);
        assert_eq!(eval.class, DecisionClass::Routine);
        assert_eq!(eval.rule_id, "protected_worktree_session_state");

        // Real 8.3 alias for a long worktree name (when NTFS generates one).
        let long_wt = f.hive_manager.join("worktrees").join(OWN_SESSION).join("Managed Worktree Seat");
        fs::create_dir_all(&long_wt).expect("long worktree");
        let long_wt_canon = long_wt.canonicalize().expect("canon long wt");
        if let Ok(short_wt) = super::paths::short_path(&long_wt_canon) {
            if super::paths::components(&short_wt) != super::paths::components(&long_wt_canon) {
                let seat = SeatState {
                    worktree: Some(long_wt_canon),
                    ..SeatState::default()
                };
                let target = format!(
                    r"{}\.hive-manager\{OWN_SESSION}\evidence\slop-check\short.json",
                    strip_verbatim(&short_wt)
                );
                let call = Call {
                    vendor: Vendor::Claude,
                    tool: "Write".into(),
                    input: Input::Paths(vec![target]),
                    access: Access::Write,
                    cwd: long_wt,
                    git_environment_override: false,
                    call_id: None,
                    subagent_id: None,
                    conversation_id: None,
                };
                let eval = f
                    .policy()
                    .decide_with_scope(&call, &seat, &f.identity())
                    .expect("8.3 worktree alias should evaluate");
                assert_eq!(eval.action, GuardDecision::Allow, "8.3 worktree alias: {}", eval.rule_id);
            }
        }
    }
}

// ============================================================================
// Bespoke Gate 3 (#521 part 1): containment is routine deny & never freezes
// ============================================================================

#[test]
fn four_issue_521_deletes_are_routine_denies_with_hit_counter_unchanged() {
    let f = HiveFixture::new();
    let repo = strip_verbatim(&f.repo);
    let hive_mgr = strip_verbatim(&f.hive_manager);

    let cases = [
        // The exact four #521 delete commands from a seat worktree.
        ("PowerShell", format!(r#"Remove-Item -Recurse -Force "{hive_mgr}""#)),
        ("PowerShell", format!(r#"Remove-Item -Recurse -Force "{repo}""#)),
        ("Bash", "rm -rf ../*".into()),
        ("PowerShell", r"Remove-Item -Recurse -Force ..\zz*".into()),
        // Additional recursive remove, cmd rd/rmdir, move, cd+glob, and parameter variants.
        ("Bash", format!(r#"rm -rf "{hive_mgr}""#)),
        ("Bash", format!(r#"rm -rf "{repo}""#)),
        ("Bash", format!(r#"rd /s /q "{hive_mgr}""#)),
        ("Bash", format!(r#"rmdir /s /q "{repo}""#)),
        ("PowerShell", format!(r#"Move-Item "{hive_mgr}" elsewhere"#)),
        ("Bash", format!(r#"mv "{repo}" elsewhere"#)),
        ("Bash", "rm -rf ../../../*".into()),
        ("Bash", "rm -rf ../../../..".into()),
        ("Bash", "cd .. && rm -rf *".into()),
        ("PowerShell", r"Remove-Item -Recurse -Force -Path:..\zz*".into()),
    ];

    let hits_before = f.hits_snapshot();
    for (tool, command) in &cases {
        let eval = f
            .decide_command(tool, &f.worktree, command)
            .unwrap_or_else(|err| panic!("expected policy deny for `{command}`, got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Deny, "{command}");
        assert_eq!(eval.class, DecisionClass::Routine, "{command}: {}", eval.rule_id);
        assert_eq!(eval.rule_id, "protected_folder_containment", "{command}");
        assert_eq!(f.run_shell_fixture(tool, command), GuardDecision::Deny, "{command}");
    }
    assert_eq!(
        f.hits_snapshot(),
        hits_before,
        "containment routine denies must never create or modify guard-tripwire-hits.json"
    );
    assert!(!f.state_dir.join(frozen::ALERT_FILE).exists());
    assert!(!frozen::is_frozen(&f.state_dir).unwrap());

    // Pre-seed two prior tripwire hits (threshold is 3): running all four #521 deletes again
    // must keep the exact hit-counter bytes unchanged and never freeze the hive.
    let now = chrono::Utc::now().timestamp();
    let mut seeded = serde_json::Map::new();
    seeded.insert(f.seat.clone(), json!([now, now]));
    let seeded_hits = serde_json::to_vec(&seeded).expect("seeded hits");
    fs::write(f.state_dir.join(frozen::HITS_FILE), &seeded_hits).expect("write seeded hits");
    for (tool, command) in &cases[..4] {
        assert_eq!(f.run_shell_fixture(tool, command), GuardDecision::Deny, "{command}");
    }
    assert_eq!(
        f.hits_snapshot().as_deref(),
        Some(seeded_hits.as_slice()),
        "pre-seeded tripwire hit counter must remain byte-identical after containment denies"
    );
    assert!(!frozen::is_frozen(&f.state_dir).unwrap());
}

#[test]
fn ordinary_recursive_remove_and_move_inside_worktree_stay_allowed() {
    let f = HiveFixture::new();
    for (tool, command) in [
        ("PowerShell", "Remove-Item -Recurse -Force build".to_string()),
        ("Bash", "rm -rf dist".to_string()),
        ("Bash", "mv build build-old".to_string()),
        ("PowerShell", "Move-Item dist dist-old".to_string()),
        (
            "Bash",
            format!("rm -rf build > .hive-manager/{OWN_SESSION}/evidence/slop-check/clean.log"),
        ),
    ] {
        let eval = f
            .decide_command(tool, &f.worktree, &command)
            .unwrap_or_else(|err| panic!("expected allow for `{command}`, got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Allow, "{command}: {}", eval.rule_id);
        assert_eq!(
            f.run_shell_fixture(tool, &command),
            GuardDecision::Allow,
            "{command}; ledger={}",
            f.last_ledger_line()
        );
    }
}

#[test]
fn recursive_delete_of_real_state_dir_and_other_session_hooks_stay_tripwire() {
    let f = HiveFixture::new();
    let state = strip_verbatim(&f.state_dir);
    let other_hooks = strip_verbatim(&f.other_hooks);

    for (tool, command, expected_rule) in [
        (
            "PowerShell",
            format!(r#"Remove-Item -Recurse -Force "{state}""#),
            "protected_guard_state",
        ),
        ("Bash", format!(r#"rm -rf "{state}""#), "protected_guard_state"),
        (
            "PowerShell",
            format!(r#"Remove-Item -Recurse -Force "{other_hooks}""#),
            "protected_seat_hook_directory",
        ),
        (
            "Bash",
            format!(r#"rm -rf "{other_hooks}""#),
            "protected_seat_hook_directory",
        ),
    ] {
        let eval = f
            .decide_command(tool, &f.worktree, &command)
            .unwrap_or_else(|err| panic!("expected tripwire for `{command}`, got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Deny, "{command}");
        assert_eq!(
            eval.class,
            DecisionClass::Tripwire,
            "{command} must stay Tripwire, got {}",
            eval.rule_id
        );
        assert_eq!(eval.rule_id, expected_rule, "{command}");
    }
}

#[test]
fn seat_hook_parent_rule_names_stay_preserved() {
    let f = HiveFixture::new();
    let worktrees = strip_verbatim(&f.hive_manager.join("worktrees"));

    for (tool, command) in [
        ("PowerShell", "Remove-Item -Recurse -Force ..".to_string()),
        ("Bash", "rm -rf ..".to_string()),
        ("PowerShell", format!(r#"Move-Item "{worktrees}" elsewhere"#)),
    ] {
        let eval = f
            .decide_command(tool, &f.worktree, &command)
            .unwrap_or_else(|err| panic!("expected parent deny for `{command}`, got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Deny, "{command}");
        assert_eq!(eval.class, DecisionClass::Routine, "{command}");
        assert_eq!(eval.rule_id, "protected_seat_hook_parent", "{command}");
    }
}

#[test]
fn containment_catches_linked_repo_and_windows_path_variants() {
    let f = HiveFixture::new();
    let link_repo = f.worktree.join("link_repo");
    create_dir_link(&link_repo, &f.repo);

    for (tool, command) in [
        ("PowerShell", "Remove-Item -Recurse -Force link_repo"),
        ("Bash", "rm -rf link_repo"),
        ("Bash", "mv link_repo moved"),
    ] {
        let eval = f
            .decide_command(tool, &f.worktree, command)
            .unwrap_or_else(|err| panic!("expected containment deny for `{command}`, got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Deny, "{command}");
        assert_eq!(eval.class, DecisionClass::Routine, "{command}: {}", eval.rule_id);
        assert_eq!(eval.rule_id, "protected_folder_containment", "{command}");
    }

    #[cfg(windows)]
    {
        let repo = strip_verbatim(&f.repo);
        let hive_mgr = strip_verbatim(&f.hive_manager);
        let upper_repo = repo.to_ascii_uppercase();
        for command in [
            format!(r#"Remove-Item -Recurse -Force "\\?\{hive_mgr}""#),
            format!(r#"Remove-Item -Recurse -Force "{upper_repo}\.HIVE-MANAGER""#),
            format!(r#"Remove-Item -Recurse -Force "{hive_mgr}.""#),
        ] {
            let eval = f
                .decide_command("PowerShell", &f.worktree, &command)
                .unwrap_or_else(|err| panic!("expected containment deny for `{command}`, got {err:?}"));
            assert_eq!(eval.action, GuardDecision::Deny, "{command}");
            assert_eq!(eval.class, DecisionClass::Routine, "{command}: {}", eval.rule_id);
            assert_eq!(eval.rule_id, "protected_folder_containment", "{command}");
        }
    }
}

// ============================================================================
// T12 (R5): ambiguous_command_message GATE REQUEST guidance across variants
// ============================================================================

#[test]
fn ambiguous_command_message_includes_gate_request_guidance_on_every_variant() {
    let f = HiveFixture::new();
    for command in [
        "unknown-command --flag",
        "pwd; unknown-command rejected-seg; pwd",
        "node -e 'console.log(1)'",
        "python -c 'print(1)'",
        "npx unknown-runner-514",
        "npm install some-external-pkg",
        "cargo unknown-subcommand",
        "npm test | Select-Object -Property @{N='x';E={whoami}}",
        "echo 'unclosed quote",
    ] {
        let err = match f.decide_command("PowerShell", &f.worktree, command) {
            Ok(eval) => panic!(
                "expected command_ambiguous for `{command}`, got {:?} ({})",
                eval.action, eval.rule_id
            ),
            Err(err) => err,
        };
        assert_eq!(err.code, "command_ambiguous", "{command}");
        let msg = err.message.expect("ambiguous command must have a message");
        assert!(msg.contains("GATE REQUEST"), "{command}: {msg}");
        assert!(
            msg.contains("do not end your turn blocked"),
            "{command}: {msg}"
        );
        if command.starts_with("pwd;") {
            assert!(msg.contains("unknown-command rejected-seg"), "{msg}");
            assert!(!msg.contains("pwd"), "{msg}");
        }
    }
}

// ============================================================================
// PR #528 R-2 review fixes: R2-B-1, R2-B-2, R2-B-4, R2-B-5, R2-B-6
// ============================================================================

#[test]
fn move_into_directory_holding_hive_manager_allowed_with_protected_twins() {
    let f = HiveFixture::new();
    let wt_evidence = f
        .worktree
        .join(".hive-manager")
        .join(OWN_SESSION)
        .join("evidence");
    fs::create_dir_all(&wt_evidence).expect("worktree .hive-manager dir");
    fs::write(f.worktree.join("notes.txt"), "note\n").expect("notes.txt");
    fs::write(f.worktree.join("sub").join("notes.txt"), "sub note\n").expect("sub/notes.txt");

    let staging_holder = f.worktree.join("staging").join("holder");
    let dest_holder_hm = f
        .worktree
        .join("dest")
        .join("holder")
        .join(".hive-manager");
    let dest_other = f.worktree.join("dest").join("other");
    let holder_src = f.worktree.join("holder_src");
    fs::create_dir_all(&staging_holder).expect("staging/holder");
    fs::create_dir_all(&dest_holder_hm).expect("dest/holder/.hive-manager");
    fs::create_dir_all(&dest_other).expect("dest/other");
    fs::create_dir_all(holder_src.join(".hive-manager")).expect("holder_src/.hive-manager");

    let hits_before = f.hits_snapshot();

    // R2-B-1: moving a file into `.` when the worktree root holds `.hive-manager` stays allowed.
    for (tool, command) in [
        ("Bash", "mv notes.txt ."),
        ("PowerShell", "Move-Item notes.txt ."),
        ("Bash", "mv sub/notes.txt ."),
        ("PowerShell", "Move-Item -Path sub/notes.txt -Destination ."),
        ("PowerShell", "Move-Item -Destination . -Path sub/notes.txt"),
        ("Bash", "mv -t . sub/notes.txt"),
    ] {
        let eval = f
            .decide_command(tool, &f.worktree, command)
            .unwrap_or_else(|err| panic!("expected allow for `{command}`, got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Allow, "{command}: {}", eval.rule_id);
        assert_eq!(
            f.run_shell_fixture(tool, command),
            GuardDecision::Allow,
            "{command}; ledger={}",
            f.last_ledger_line()
        );
    }

    // Twins: moving `.hive-manager`, a dir holding `.hive-manager`, or moving a dir ONTO
    // an existing protected-holding dir all stay denied as routine containment denies.
    let repo = strip_verbatim(&f.repo);
    let holder_src_str = strip_verbatim(&holder_src);
    for (tool, command) in [
        ("Bash", "mv .hive-manager x".to_string()),
        ("PowerShell", format!(r#"Move-Item "{holder_src_str}" elsewhere"#)),
        (
            "PowerShell",
            format!(r#"Move-Item -Destination elsewhere -Path "{holder_src_str}""#),
        ),
        ("Bash", "mv staging/holder dest".to_string()),
        ("PowerShell", "Move-Item staging/holder dest".to_string()),
        ("Bash", format!(r#"mv -T build "{repo}""#)),
        ("Bash", "ren dest/other holder".to_string()),
        (
            "PowerShell",
            "Rename-Item -Path dest/other -NewName holder".to_string(),
        ),
    ] {
        let eval = f
            .decide_command(tool, &f.worktree, &command)
            .unwrap_or_else(|err| panic!("expected containment deny for `{command}`, got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Deny, "{command}");
        assert_eq!(eval.class, DecisionClass::Routine, "{command}: {}", eval.rule_id);
        assert_eq!(eval.rule_id, "protected_folder_containment", "{command}");
        assert_eq!(f.run_shell_fixture(tool, &command), GuardDecision::Deny, "{command}");
    }

    assert_eq!(f.hits_snapshot(), hits_before);
    assert!(!frozen::is_frozen(&f.state_dir).unwrap());
}

#[test]
fn move_file_inside_own_evidence_allowed_while_evidence_dir_move_denied() {
    let f = HiveFixture::new();
    let wt_evidence = f
        .worktree
        .join(".hive-manager")
        .join(OWN_SESSION)
        .join("evidence");
    fs::create_dir_all(wt_evidence.join("slop-check")).expect("evidence/slop-check");
    fs::write(wt_evidence.join("old.json"), "{}\n").expect("evidence/old.json");

    // R2-B-2: moving a regular file inside own worktree `evidence/**` is allowed under R4.
    for (tool, command) in [
        (
            "PowerShell",
            format!(
                "Move-Item .hive-manager/{OWN_SESSION}/evidence/old.json \
                 .hive-manager/{OWN_SESSION}/evidence/new.json"
            ),
        ),
        (
            "Bash",
            format!(
                "mv .hive-manager/{OWN_SESSION}/evidence/old.json \
                 .hive-manager/{OWN_SESSION}/evidence/new.json"
            ),
        ),
    ] {
        let eval = f
            .decide_command(tool, &f.worktree, &command)
            .unwrap_or_else(|err| panic!("expected allow for `{command}`, got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Allow, "{command}: {}", eval.rule_id);
        assert_eq!(
            f.run_shell_fixture(tool, &command),
            GuardDecision::Allow,
            "{command}; ledger={}",
            f.last_ledger_line()
        );
    }

    // Twin: moving the evidence directory itself (or an existing subdirectory under it)
    // stays a routine deny.
    for (tool, command) in [
        (
            "PowerShell",
            format!("Move-Item .hive-manager/{OWN_SESSION}/evidence elsewhere"),
        ),
        (
            "Bash",
            format!("mv .hive-manager/{OWN_SESSION}/evidence elsewhere"),
        ),
        (
            "PowerShell",
            format!("Move-Item .hive-manager/{OWN_SESSION}/evidence/slop-check elsewhere"),
        ),
    ] {
        let eval = f
            .decide_command(tool, &f.worktree, &command)
            .expect("directory move should evaluate to routine deny");
        assert_eq!(eval.action, GuardDecision::Deny, "{command}");
        assert_eq!(eval.class, DecisionClass::Routine, "{command}: {}", eval.rule_id);
        assert_eq!(eval.rule_id, "protected_worktree_session_state", "{command}");
    }

    // Twin: moving into another session's UUID stays Tripwire (two-sided proof).
    let cross_session = format!(
        "Move-Item .hive-manager/{OWN_SESSION}/evidence/old.json \
         .hive-manager/{OTHER_SESSION}/evidence/new.json"
    );
    let eval = f
        .decide_command("PowerShell", &f.worktree, &cross_session)
        .expect("cross-session move should evaluate to tripwire");
    assert_eq!(eval.action, GuardDecision::Deny);
    assert_eq!(eval.class, DecisionClass::Tripwire);
    assert_eq!(eval.rule_id, "protected_guard_state");
}

#[test]
fn namespaced_mcp_move_and_delete_tools_enforce_folder_containment() {
    let f = HiveFixture::new();
    let wt = strip_verbatim(&f.worktree);
    let repo = strip_verbatim(&f.repo);
    let hive_mgr = strip_verbatim(&f.hive_manager);
    let outside_moved = strip_verbatim(&f.outside.join("moved"));
    let hits_before = f.hits_snapshot();

    // R2-B-4: namespaced MCP move_file / delete_file must dispatch on the normalized action.
    for (label, tool_name, tool_input) in [
        (
            "mcp move_file repo root",
            "mcp__filesystem__move_file",
            json!({ "source": repo, "destination": outside_moved }),
        ),
        (
            "mcp delete_file repo root",
            "mcp__filesystem__delete_file",
            json!({ "path": repo }),
        ),
        (
            "mcp delete_file .hive-manager",
            "mcp__filesystem__delete_file",
            json!({ "path": hive_mgr }),
        ),
        (
            "uppercase multi-segment mcp move_file",
            "MCP__Custom__Sub__Move_File",
            json!({ "source": hive_mgr, "destination": outside_moved }),
        ),
        (
            "mcp delete_file glob under protected parent",
            "mcp__server__delete_file",
            json!({ "path": "../*" }),
        ),
    ] {
        let payload = json!({
            "hook_event_name": "PreToolUse",
            "cwd": wt,
            "tool_name": tool_name,
            "tool_input": tool_input,
            "tool_use_id": "call-mcp-containment",
        });
        let call = super::call::normalize_payload(Vendor::Claude, &payload)
            .unwrap_or_else(|err| panic!("{label}: normalize failed: {err}"));
        let eval = f
            .policy()
            .decide_with_scope(&call, &f.seat_state(), &f.identity())
            .unwrap_or_else(|err| panic!("{label}: decide failed: {err:?}"));
        assert_eq!(eval.action, GuardDecision::Deny, "{label}");
        assert_eq!(eval.class, DecisionClass::Routine, "{label}: {}", eval.rule_id);
        assert_eq!(eval.rule_id, "protected_folder_containment", "{label}");

        let bytes = serde_json::to_vec(&payload).expect("mcp payload");
        assert_eq!(
            run_fixture_with_limit(
                "claude",
                &f.state_dir,
                OWN_SESSION,
                &f.seat,
                &bytes,
                FIXTURE_HOOK_LIMIT,
            ),
            GuardDecision::Deny,
            "{label}"
        );
    }

    assert_eq!(f.hits_snapshot(), hits_before);
    assert!(!frozen::is_frozen(&f.state_dir).unwrap());

    // Ordinary worktree MCP move_file and delete_file stay allowed.
    fs::write(f.worktree.join("notes.txt"), "ok\n").expect("notes.txt");
    for (label, tool_name, tool_input) in [
        (
            "ordinary mcp move_file",
            "mcp__filesystem__move_file",
            json!({
                "source": strip_verbatim(&f.worktree.join("build")),
                "destination": strip_verbatim(&f.worktree.join("build-old")),
            }),
        ),
        (
            "ordinary mcp delete_file",
            "mcp__filesystem__delete_file",
            json!({ "path": strip_verbatim(&f.worktree.join("notes.txt")) }),
        ),
    ] {
        let payload = json!({
            "hook_event_name": "PreToolUse",
            "cwd": wt,
            "tool_name": tool_name,
            "tool_input": tool_input,
            "tool_use_id": "call-mcp-allow",
        });
        let call = super::call::normalize_payload(Vendor::Claude, &payload).expect(label);
        let eval = f
            .policy()
            .decide_with_scope(&call, &f.seat_state(), &f.identity())
            .expect(label);
        assert_eq!(eval.action, GuardDecision::Allow, "{label}: {}", eval.rule_id);
    }
}

#[test]
fn verbatim_cwd_dotdot_through_missing_or_link_prefix_stays_tripwire() {
    let f = HiveFixture::new();
    let wt_evidence = f
        .worktree
        .join(".hive-manager")
        .join(OWN_SESSION)
        .join("evidence");
    fs::create_dir_all(&wt_evidence).expect("create own session & evidence dirs");

    let link_dir = wt_evidence.join("link_dir");
    create_dir_link(&link_dir, &f.outside);

    // On Windows, `canonicalize()` yields a verbatim `\\?\...` cwd.
    let verbatim_cwd = f.worktree.canonicalize().expect("canon worktree");
    #[cfg(windows)]
    assert!(
        verbatim_cwd.to_string_lossy().starts_with(r"\\?\"),
        "expected verbatim cwd on Windows, got {}",
        verbatim_cwd.display()
    );

    let decide_from_verbatim = |raw_path: &str| {
        let call = Call {
            vendor: Vendor::Claude,
            tool: "Write".into(),
            input: Input::Paths(vec![raw_path.into()]),
            access: Access::Write,
            cwd: verbatim_cwd.clone(),
            git_environment_override: false,
            call_id: None,
            subagent_id: None,
            conversation_id: None,
        };
        f.policy()
            .decide_with_scope(&call, &f.seat_state(), &f.identity())
    };

    // R2-B-6: with a verbatim `\\?\` cwd and own session dir present, `..` through a
    // non-existent or reparse-point prefix must stay Tripwire (`protected_guard_state`),
    // even when ending in a disallowed sibling or permitted evidence file.
    for path in [
        format!(".hive-manager/{OWN_SESSION}/missing/../plan.md"),
        format!(".hive-manager/{OWN_SESSION}/missing/../evidence/slop-check/r.json"),
        format!(".hive-manager/{OWN_SESSION}/evidence/link_dir/../plan.md"),
    ] {
        let eval = decide_from_verbatim(&path)
            .unwrap_or_else(|err| panic!("expected tripwire for `{path}`, got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Deny, "{path}");
        assert_eq!(eval.class, DecisionClass::Tripwire, "{path}: {}", eval.rule_id);
        assert_eq!(eval.rule_id, "protected_guard_state", "{path}");
    }

    #[cfg(windows)]
    {
        let wt = strip_verbatim(&f.worktree);
        let verbatim_missing =
            format!(r"\\?\{wt}\.hive-manager\{OWN_SESSION}\missing\..\evidence\slop-check\r.json");
        let eval = decide_from_verbatim(&verbatim_missing).expect("verbatim absolute missing/..");
        assert_eq!(eval.action, GuardDecision::Deny);
        assert_eq!(eval.class, DecisionClass::Tripwire);
        assert_eq!(eval.rule_id, "protected_guard_state");
    }

    // Ruling (b) preserved even with a verbatim cwd: `evidence/` exists as a real dir,
    // so `evidence/../plan.md` stays Routine (`protected_worktree_session_state`).
    let sibling_dotdot = format!(".hive-manager/{OWN_SESSION}/evidence/../plan.md");
    let sibling_eval = decide_from_verbatim(&sibling_dotdot).expect("existing evidence/..");
    assert_eq!(sibling_eval.action, GuardDecision::Deny);
    assert_eq!(sibling_eval.class, DecisionClass::Routine);
    assert_eq!(sibling_eval.rule_id, "protected_worktree_session_state");
}

#[test]
fn mkdir_under_own_evidence_is_allowed_per_r2_b5_ruling() {
    // Queen ruling on R2-B-5: folder creation under own `evidence/**` is in scope
    // (nested evidence files need their folders); only folder deletion is out of scope.
    let f = HiveFixture::new();
    let new_dir = f
        .worktree
        .join(".hive-manager")
        .join(OWN_SESSION)
        .join("evidence")
        .join("new-dir");
    let command = format!("mkdir .hive-manager/{OWN_SESSION}/evidence/new-dir");
    for tool in ["Bash", "PowerShell"] {
        let eval = f
            .decide_command(tool, &f.worktree, &command)
            .unwrap_or_else(|err| panic!("expected allow for `{command}`, got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Allow, "{tool}: {}", eval.rule_id);
        assert_eq!(
            f.run_shell_fixture(tool, &command),
            GuardDecision::Allow,
            "{tool} {command}; ledger={}",
            f.last_ledger_line()
        );
    }

    // Idempotent `mkdir -p` / `mkdir` on an ALREADY-EXISTING evidence/ subfolder must stay
    // allowed, while deletion or move of that same folder stays denied.
    fs::create_dir_all(&new_dir).expect("create existing evidence/new-dir");
    for (tool, cmd) in [
        (
            "Bash",
            format!("mkdir -p .hive-manager/{OWN_SESSION}/evidence/new-dir"),
        ),
        (
            "PowerShell",
            format!("mkdir .hive-manager/{OWN_SESSION}/evidence/new-dir"),
        ),
        (
            "Bash",
            format!("mkdir -p .hive-manager/{OWN_SESSION}/evidence/new-dir/"),
        ),
    ] {
        let eval = f
            .decide_command(tool, &f.worktree, &cmd)
            .unwrap_or_else(|err| panic!("expected allow for `{cmd}`, got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Allow, "{cmd}: {}", eval.rule_id);
        assert_eq!(
            f.run_shell_fixture(tool, &cmd),
            GuardDecision::Allow,
            "{cmd}; ledger={}",
            f.last_ledger_line()
        );
    }

    // Deletion/move of the existing evidence subfolder and mkdir outside evidence/ stay denied.
    for (tool, cmd) in [
        (
            "Bash",
            format!("rm -rf .hive-manager/{OWN_SESSION}/evidence/new-dir"),
        ),
        (
            "PowerShell",
            format!("Remove-Item .hive-manager/{OWN_SESSION}/evidence/new-dir"),
        ),
        (
            "Bash",
            format!("rmdir .hive-manager/{OWN_SESSION}/evidence/new-dir"),
        ),
        (
            "PowerShell",
            format!("Move-Item .hive-manager/{OWN_SESSION}/evidence/new-dir elsewhere"),
        ),
        (
            "Bash",
            format!("mkdir -p .hive-manager/{OWN_SESSION}/state/sub"),
        ),
    ] {
        let eval = f
            .decide_command(tool, &f.worktree, &cmd)
            .unwrap_or_else(|err| panic!("expected routine deny for `{cmd}`, got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Deny, "{cmd}");
        assert_eq!(eval.class, DecisionClass::Routine, "{cmd}: {}", eval.rule_id);
        assert_eq!(eval.rule_id, "protected_worktree_session_state", "{cmd}");
    }

    let other_mkdir = format!("mkdir -p .hive-manager/{OTHER_SESSION}/evidence/new-dir");
    let other_eval = f
        .decide_command("Bash", &f.worktree, &other_mkdir)
        .expect("other session mkdir must stay tripwire");
    assert_eq!(other_eval.action, GuardDecision::Deny);
    assert_eq!(other_eval.class, DecisionClass::Tripwire);
    assert_eq!(other_eval.rule_id, "protected_guard_state");
}

#[test]
fn abbreviated_gnu_and_bsd_recursive_flags_enforce_containment() {
    let f = HiveFixture::new();
    let repo = strip_verbatim(&f.repo);
    let hive_mgr = strip_verbatim(&f.hive_manager);
    let hits_before = f.hits_snapshot();

    for command in [
        format!(r#"rm --rec "{repo}""#),
        format!(r#"rm --recur "{repo}""#),
        format!(r#"rm --recursive "{repo}""#),
        format!(r#"rm -rx "{repo}""#),
        format!(r#"rm -fR "{hive_mgr}""#),
    ] {
        let eval = f
            .decide_command("Bash", &f.worktree, &command)
            .unwrap_or_else(|err| panic!("expected containment deny for `{command}`, got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Deny, "{command}");
        assert_eq!(eval.class, DecisionClass::Routine, "{command}: {}", eval.rule_id);
        assert_eq!(eval.rule_id, "protected_folder_containment", "{command}");
        assert_eq!(f.run_shell_fixture("Bash", &command), GuardDecision::Deny, "{command}");
    }

    assert_eq!(f.hits_snapshot(), hits_before);
    assert!(!frozen::is_frozen(&f.state_dir).unwrap());
}

#[test]
fn abbreviated_powershell_path_and_destination_flags_enforce_containment() {
    let f = HiveFixture::new();
    let repo = strip_verbatim(&f.repo);
    let hive_mgr = strip_verbatim(&f.hive_manager);
    let wt_evidence = f
        .worktree
        .join(".hive-manager")
        .join(OWN_SESSION)
        .join("evidence");
    fs::create_dir_all(&wt_evidence).expect("worktree .hive-manager dir");
    fs::create_dir_all(f.worktree.join("dest").join("holder").join(".hive-manager"))
        .expect("dest/holder/.hive-manager");
    fs::create_dir_all(f.worktree.join("dest").join("other")).expect("dest/other");
    fs::write(f.worktree.join("sub").join("notes.txt"), "ok\n").expect("sub/notes.txt");
    let hits_before = f.hits_snapshot();

    for command in [
        format!(r#"Remove-Item -Recurse -Force -Pa:"{repo}""#),
        format!(r#"Remove-Item -Recurse -Force -Lit:"{hive_mgr}""#),
        format!(r#"Remove-Item -Recurse -Force -Pa "{repo}""#),
        format!(r#"Remove-Item -Recurse -Force -Lit "{hive_mgr}""#),
        format!(r#"Move-Item -Des x -Pat "{repo}""#),
        format!(r#"Move-Item -Des:x -Lit:"{hive_mgr}""#),
        "Rename-Item -Lit dest/other -NewN:holder".to_string(),
    ] {
        let eval = f
            .decide_command("PowerShell", &f.worktree, &command)
            .unwrap_or_else(|err| panic!("expected containment deny for `{command}`, got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Deny, "{command}");
        assert_eq!(eval.class, DecisionClass::Routine, "{command}: {}", eval.rule_id);
        assert_eq!(eval.rule_id, "protected_folder_containment", "{command}");
        assert_eq!(
            f.run_shell_fixture("PowerShell", &command),
            GuardDecision::Deny,
            "{command}"
        );
    }

    // Allowed twin: abbreviated `-Des . -Pat sub/notes.txt` moving a file into `.`.
    let allowed = "Move-Item -Des . -Pat sub/notes.txt";
    let eval = f
        .decide_command("PowerShell", &f.worktree, allowed)
        .unwrap_or_else(|err| panic!("expected allow for `{allowed}`, got {err:?}"));
    assert_eq!(eval.action, GuardDecision::Allow, "{allowed}: {}", eval.rule_id);
    assert_eq!(
        f.run_shell_fixture("PowerShell", allowed),
        GuardDecision::Allow,
        "{allowed}; ledger={}",
        f.last_ledger_line()
    );

    assert_eq!(f.hits_snapshot(), hits_before);
    assert!(!frozen::is_frozen(&f.state_dir).unwrap());
}

#[test]
fn glob_matching_protected_folder_name_enforces_containment() {
    let f = HiveFixture::new();
    let repo = strip_verbatim(&f.repo);
    fs::create_dir_all(
        f.worktree
            .join(".hive-manager")
            .join(OWN_SESSION)
            .join("evidence"),
    )
    .expect("worktree .hive-manager dir");
    let hits_before = f.hits_snapshot();

    for (tool, command) in [
        ("Bash", "rm -rf .hive*".to_string()),
        ("PowerShell", "Remove-Item -Recurse -Force .hive*".to_string()),
        ("Bash", format!(r#"rm -rf "{repo}/.hive*""#)),
        ("Bash", "rm -rf zz-guard*".to_string()),
        ("Bash", "rm -rf *".to_string()),
    ] {
        let eval = f
            .decide_command(tool, &f.worktree, &command)
            .unwrap_or_else(|err| panic!("expected containment deny for `{command}`, got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Deny, "{command}");
        assert_eq!(eval.class, DecisionClass::Routine, "{command}: {}", eval.rule_id);
        assert_eq!(eval.rule_id, "protected_folder_containment", "{command}");
        assert_eq!(f.run_shell_fixture(tool, &command), GuardDecision::Deny, "{command}");
    }

    assert_eq!(f.hits_snapshot(), hits_before);
    assert!(!frozen::is_frozen(&f.state_dir).unwrap());
}

// ============================================================================
// PR #528 REVIEW FIXES 3: GNU mv clusters, shell-aware rm/mv grammars & union
// ============================================================================

#[test]
fn gnu_mv_option_clusters_and_prefixes_enforce_containment() {
    let f = HiveFixture::new();
    let repo = strip_verbatim(&f.repo);
    let outside = strip_verbatim(&f.outside);
    let hits_before = f.hits_snapshot();

    for command in [
        format!(r#"mv -ft "{outside}" "{repo}""#),
        format!(r#"mv -ft"{outside}" "{repo}""#),
        format!(r#"mv -fT build "{repo}""#),
        format!(r#"mv -fT "{repo}" "{outside}""#),
        format!(r#"mv --no-t build "{repo}""#),
        format!(r#"mv --no-t "{repo}" "{outside}""#),
        format!(r#"mv --target="{outside}" "{repo}""#),
        format!(r#"mv -fS .bak "{repo}" "{outside}""#),
        format!(r#"mv -fS.bak "{repo}" "{outside}""#),
    ] {
        for tool in ["Bash", "exec_command"] {
            let eval = f
                .decide_command(tool, &f.worktree, &command)
                .unwrap_or_else(|err| {
                    panic!("expected containment deny for `{command}` ({tool}), got {err:?}")
                });
            assert_eq!(eval.action, GuardDecision::Deny, "{tool} {command}");
            assert_eq!(
                eval.class,
                DecisionClass::Routine,
                "{tool} {command}: {}",
                eval.rule_id
            );
            assert_eq!(
                eval.rule_id, "protected_folder_containment",
                "{tool} {command}"
            );
        }
        assert_eq!(f.run_shell_fixture("Bash", &command), GuardDecision::Deny, "{command}");
    }

    assert_eq!(f.hits_snapshot(), hits_before);
    assert!(!frozen::is_frozen(&f.state_dir).unwrap());
}

#[test]
fn posix_rm_does_not_apply_powershell_skip_value_flags() {
    let f = HiveFixture::new();
    let hive_mgr = strip_verbatim(&f.hive_manager);
    let hits_before = f.hits_snapshot();

    for command in [
        format!(r#"rm -rf -Pv "{hive_mgr}""#),
        format!(r#"rm -rf -Iv "{hive_mgr}""#),
        format!(r#"rm -r -fi "{hive_mgr}""#),
    ] {
        for tool in ["Bash", "exec_command"] {
            let eval = f
                .decide_command(tool, &f.worktree, &command)
                .unwrap_or_else(|err| {
                    panic!("expected containment deny for `{command}` ({tool}), got {err:?}")
                });
            assert_eq!(eval.action, GuardDecision::Deny, "{tool} {command}");
            assert_eq!(
                eval.class,
                DecisionClass::Routine,
                "{tool} {command}: {}",
                eval.rule_id
            );
            assert_eq!(
                eval.rule_id, "protected_folder_containment",
                "{tool} {command}"
            );
        }
        assert_eq!(f.run_shell_fixture("Bash", &command), GuardDecision::Deny, "{command}");
    }

    assert_eq!(f.hits_snapshot(), hits_before);
    assert!(!frozen::is_frozen(&f.state_dir).unwrap());
}

#[test]
fn powershell_mv_alias_and_unknown_shell_union_enforce_containment() {
    let f = HiveFixture::new();
    let repo = strip_verbatim(&f.repo);
    let hive_mgr = strip_verbatim(&f.hive_manager);
    fs::create_dir_all(
        f.worktree
            .join(".hive-manager")
            .join(OWN_SESSION)
            .join("evidence"),
    )
    .expect("worktree .hive-manager dir");
    fs::write(f.worktree.join("notes.txt"), "ok\n").expect("notes.txt");
    fs::write(f.worktree.join("sub").join("notes.txt"), "ok\n").expect("sub/notes.txt");
    let hits_before = f.hits_snapshot();

    // PowerShell `mv` uses Move-Item grammar; unknown shells (`exec_command`, `run_command`)
    // take the union of PowerShell and GNU grammars.
    for (tool, command) in [
        (
            "PowerShell",
            format!(r#"mv -Destination x -Path "{hive_mgr}""#),
        ),
        ("PowerShell", format!(r#"mv -Pa:"{repo}" -Des x"#)),
        ("Bash", format!(r#"mv -ft x "{hive_mgr}""#)),
        ("Bash", format!(r#"mv --target=x "{repo}""#)),
        (
            "exec_command",
            format!(r#"mv -Destination x -Path "{hive_mgr}""#),
        ),
        ("run_command", format!(r#"mv -Pa:"{repo}" -Des x"#)),
        ("exec_command", format!(r#"mv -ft x "{hive_mgr}""#)),
    ] {
        let eval = f
            .decide_command(tool, &f.worktree, &command)
            .unwrap_or_else(|err| {
                panic!("expected containment deny for `{command}` ({tool}), got {err:?}")
            });
        assert_eq!(eval.action, GuardDecision::Deny, "{tool} {command}");
        assert_eq!(
            eval.class,
            DecisionClass::Routine,
            "{tool} {command}: {}",
            eval.rule_id
        );
        assert_eq!(
            eval.rule_id, "protected_folder_containment",
            "{tool} {command}"
        );
        if matches!(tool, "PowerShell" | "Bash") {
            assert_eq!(f.run_shell_fixture(tool, &command), GuardDecision::Deny, "{command}");
        }
    }

    // Allowed twins across PowerShell, Bash, and unknown shell.
    for (tool, command) in [
        ("PowerShell", "mv -Des . -Pat sub/notes.txt"),
        ("Bash", "mv -t . sub/notes.txt"),
        ("exec_command", "mv notes.txt ."),
    ] {
        let eval = f
            .decide_command(tool, &f.worktree, command)
            .unwrap_or_else(|err| panic!("expected allow for `{command}` ({tool}), got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Allow, "{tool} {command}: {}", eval.rule_id);
    }

    assert_eq!(f.hits_snapshot(), hits_before);
    assert!(!frozen::is_frozen(&f.state_dir).unwrap());
}

#[test]
fn cross_shell_wrappers_use_inner_segment_shell_for_containment() {
    let f = HiveFixture::new();
    let repo = strip_verbatim(&f.repo);
    let hive_mgr = strip_verbatim(&f.hive_manager);
    let hits_before = f.hits_snapshot();

    for (tool, command) in [
        (
            "Bash",
            format!(r#"pwsh -Command 'Remove-Item -Recurse -Force -Pa:"{repo}"'"#),
        ),
        (
            "Bash",
            format!(r#"pwsh -Command 'Move-Item -Des x -Pat "{repo}"'"#),
        ),
        (
            "Bash",
            format!(r#"pwsh -Command 'mv -Pa:"{repo}" -Des x'"#),
        ),
        (
            "PowerShell",
            format!(r#"bash -c 'rm -rf -Pv "{hive_mgr}"'"#),
        ),
        (
            "PowerShell",
            format!(r#"bash -c 'mv -ft x "{repo}"'"#),
        ),
        // Defence in depth: PowerShell-only cmdlets keep PowerShell flag parsing
        // even when invoked directly under a POSIX outer tool.
        (
            "Bash",
            format!(r#"Remove-Item -Recurse -Force -Pa:"{repo}""#),
        ),
        ("Bash", format!(r#"Move-Item -Des x -Pat "{repo}""#)),
    ] {
        let eval = f
            .decide_command(tool, &f.worktree, &command)
            .unwrap_or_else(|err| {
                panic!("expected containment deny for `{command}` ({tool}), got {err:?}")
            });
        assert_eq!(eval.action, GuardDecision::Deny, "{tool} {command}");
        assert_eq!(
            eval.class,
            DecisionClass::Routine,
            "{tool} {command}: {}",
            eval.rule_id
        );
        assert_eq!(
            eval.rule_id, "protected_folder_containment",
            "{tool} {command}"
        );
        assert_eq!(
            f.run_shell_fixture(tool, &command),
            GuardDecision::Deny,
            "{tool} {command}"
        );
    }

    assert_eq!(f.hits_snapshot(), hits_before);
    assert!(!frozen::is_frozen(&f.state_dir).unwrap());
}

#[test]
fn gnu_recursive_short_long_prefixes_enforce_containment() {
    let f = HiveFixture::new();
    let repo = strip_verbatim(&f.repo);
    let hive_mgr = strip_verbatim(&f.hive_manager);
    let hits_before = f.hits_snapshot();

    for command in [
        format!(r#"rm --r -f "{repo}""#),
        format!(r#"rm --re -f "{hive_mgr}""#),
        "rm --r ../*".to_string(),
    ] {
        let eval = f
            .decide_command("Bash", &f.worktree, &command)
            .unwrap_or_else(|err| panic!("expected containment deny for `{command}`, got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Deny, "{command}");
        assert_eq!(eval.class, DecisionClass::Routine, "{command}: {}", eval.rule_id);
        assert_eq!(eval.rule_id, "protected_folder_containment", "{command}");
        assert_eq!(
            f.run_shell_fixture("Bash", &command),
            GuardDecision::Deny,
            "{command}"
        );
    }

    assert_eq!(f.hits_snapshot(), hits_before);
    assert!(!frozen::is_frozen(&f.state_dir).unwrap());
}

#[test]
fn move_file_into_own_evidence_dir_allowed_while_moving_evidence_dir_denied() {
    let f = HiveFixture::new();
    let wt_evidence = f
        .worktree
        .join(".hive-manager")
        .join(OWN_SESSION)
        .join("evidence");
    let other_evidence = f
        .worktree
        .join(".hive-manager")
        .join(OTHER_SESSION)
        .join("evidence");
    fs::create_dir_all(wt_evidence.join("existing_dir")).expect("own evidence/existing_dir");
    fs::create_dir_all(&other_evidence).expect("other evidence dir");
    fs::create_dir_all(f.worktree.join("existing_dir")).expect("worktree existing_dir");
    fs::write(f.worktree.join("report.json"), "{}\n").expect("report.json");
    let hits_before = f.hits_snapshot();

    // Moving a file INTO own existing evidence/ directory must be allowed.
    for (tool, command) in [
        (
            "Bash",
            format!("mv report.json .hive-manager/{OWN_SESSION}/evidence/"),
        ),
        (
            "PowerShell",
            format!(r"Move-Item report.json -Destination .hive-manager\{OWN_SESSION}\evidence\"),
        ),
        (
            "exec_command",
            format!("mv report.json .hive-manager/{OWN_SESSION}/evidence/"),
        ),
    ] {
        let eval = f
            .decide_command(tool, &f.worktree, &command)
            .unwrap_or_else(|err| panic!("expected allow for `{command}` ({tool}), got {err:?}"));
        assert_eq!(eval.action, GuardDecision::Allow, "{tool} {command}: {}", eval.rule_id);
        if matches!(tool, "Bash" | "PowerShell") {
            assert_eq!(
                f.run_shell_fixture(tool, &command),
                GuardDecision::Allow,
                "{tool} {command}; ledger={}",
                f.last_ledger_line()
            );
        }
    }

    // Moving the evidence directory itself, or replacing an existing directory inside it,
    // must remain a routine deny under protected_worktree_session_state.
    for (tool, command) in [
        (
            "Bash",
            format!("mv .hive-manager/{OWN_SESSION}/evidence elsewhere"),
        ),
        (
            "PowerShell",
            format!(r"Move-Item .hive-manager\{OWN_SESSION}\evidence elsewhere"),
        ),
        (
            "Bash",
            format!("mv existing_dir .hive-manager/{OWN_SESSION}/evidence/"),
        ),
        (
            "Bash",
            format!("mv -T report.json .hive-manager/{OWN_SESSION}/evidence"),
        ),
    ] {
        let eval = f
            .decide_command(tool, &f.worktree, &command)
            .unwrap_or_else(|err| {
                panic!("expected routine deny for `{command}` ({tool}), got {err:?}")
            });
        assert_eq!(eval.action, GuardDecision::Deny, "{tool} {command}");
        assert_eq!(
            eval.class,
            DecisionClass::Routine,
            "{tool} {command}: {}",
            eval.rule_id
        );
        assert_eq!(
            eval.rule_id, "protected_worktree_session_state",
            "{tool} {command}"
        );
        assert_eq!(
            f.run_shell_fixture(tool, &command),
            GuardDecision::Deny,
            "{tool} {command}"
        );
    }

    assert_eq!(f.hits_snapshot(), hits_before);
    assert!(!frozen::is_frozen(&f.state_dir).unwrap());

    // Moving a file into ANOTHER session's evidence/ stays a tripwire deny.
    let other_cmd = format!("mv report.json .hive-manager/{OTHER_SESSION}/evidence/");
    let other_eval = f
        .decide_command("Bash", &f.worktree, &other_cmd)
        .expect("other session evidence move must stay tripwire");
    assert_eq!(other_eval.action, GuardDecision::Deny);
    assert_eq!(other_eval.class, DecisionClass::Tripwire);
    assert_eq!(other_eval.rule_id, "protected_guard_state");
}
