use super::*;
use crate::guard::ledger::{gap_count, LEDGER_FILE};
use serde_json::json;
use std::fs;
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::mpsc;

fn fixture() -> (tempfile::TempDir, Args, PathBuf) {
    let temp = tempfile::tempdir().expect("temporary guard root");
    let state = temp.path().join("hive-state");
    let worktree = temp.path().join("worktree");
    fs::create_dir_all(&worktree).expect("worktree");
    crate::guard::provision(&state, "worker-1", Some(&worktree)).expect("guard provision");
    let args = Args {
        vendor: Vendor::Codex,
        session: "hive-session".into(),
        seat: "worker-1".into(),
        state_dir: state,
    };
    (temp, args, worktree)
}

fn payload(cwd: &Path, command: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "session_id": "cli-session",
        "hook_event_name": "PreToolUse",
        "agent_id": "native-child",
        "cwd": cwd,
        "tool_name": "Bash",
        "tool_input": { "command": command },
        "tool_use_id": "fixture-call",
    }))
    .expect("fixture payload")
}

fn call(args: &Args, bytes: impl Read) -> Verdict {
    process(
        args,
        bytes,
        &AtomicBool::new(false),
        &Receipt::new(&args.state_dir),
    )
}

fn assert_denied(verdict: Verdict, code: &str) {
    assert_eq!(verdict.decision, GuardDecision::Deny);
    assert_eq!(verdict.code, code);
    let mut stdout = Vec::new();
    let status = emit(Some(Vendor::Codex), &verdict, &mut stdout, io::sink());
    assert_eq!(status, 0);
    let json: serde_json::Value = serde_json::from_slice(&stdout).expect("valid codex denial");
    assert_eq!(json["hookSpecificOutput"]["permissionDecision"], "deny");
}

#[test]
fn gate1_missing_policy_denies() {
    let (_dir, args, worktree) = fixture();
    fs::remove_file(args.state_dir.join(crate::guard::POLICY_FILE)).expect("remove fixture policy");
    assert_denied(
        call(&args, Cursor::new(payload(&worktree, "git status"))),
        "policy_missing",
    );
}

#[test]
fn gate1_invalid_policy_denies() {
    let (_dir, args, worktree) = fixture();
    fs::write(
        args.state_dir.join(crate::guard::POLICY_FILE),
        "invalid policy",
    )
    .expect("bad policy");
    assert_denied(
        call(&args, Cursor::new(payload(&worktree, "git status"))),
        "policy_invalid",
    );
}

#[test]
fn gate1_malformed_payload_denies() {
    let (_dir, args, _worktree) = fixture();
    assert_denied(call(&args, b"malformed".as_slice()), "payload_invalid");
}

#[test]
fn gate1_evaluation_panic_denies() {
    struct PanickingInput;
    impl Read for PanickingInput {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("fixture input reader panicked")
        }
    }
    let (_dir, args, _worktree) = fixture();
    assert_denied(call(&args, PanickingInput), "guard_panic");
}

#[test]
fn gate1_timeout_denies_before_pending_allow() {
    let (unblock, wait) = mpsc::channel();
    let verdict = supervise(
        Duration::from_millis(30),
        move |_| {
            let _ = wait.recv();
            let mut verdict = Verdict::failure("fixture_allow");
            verdict.decision = GuardDecision::Allow;
            verdict
        },
        |_| {},
    );
    let _ = unblock.send(());
    assert_denied(verdict, "guard_deadline");
}

#[test]
fn gate6_allows_and_denies_write_distinct_rows() {
    let (_dir, args, worktree) = fixture();
    let allow = call(&args, Cursor::new(payload(&worktree, "git status")));
    assert_eq!(allow.decision, GuardDecision::Allow);
    assert_denied(
        call(
            &args,
            Cursor::new(payload(&worktree, "Get-Content .secrets/fixture.txt")),
        ),
        "policy_denied",
    );
    let path = args.state_dir.join("judgments").join(LEDGER_FILE);
    let rows: Vec<DecisionRow> = fs::read_to_string(path)
        .expect("ledger")
        .lines()
        .map(|line| serde_json::from_str(line).expect("decision row"))
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].surface, SURFACE);
    assert_eq!(rows[0].tool, rows[1].tool);
    assert_eq!(rows[0].decision, GuardDecision::Allow);
    assert_eq!(rows[1].decision, GuardDecision::Deny);
    assert_ne!(rows[0].reason_code, rows[1].reason_code);
    assert_eq!(rows[1].rule_id, "credential_path");
    assert_eq!(rows[1].subagent_id.as_deref(), Some("native-child"));
    assert!(!rows[1].input_summary.contains(".secrets"));
    assert_eq!(
        gap_count(&args.state_dir, Duration::ZERO).expect("gap count"),
        0
    );
}

#[test]
fn tripwire_denial_freezes_the_next_seat() {
    let (_dir, args, worktree) = fixture();
    let decision = call(
        &args,
        Cursor::new(payload(&worktree, "Set-Content .codex/hooks.json fixture")),
    );
    assert_eq!(decision.rule, "protected_hook_settings");
    assert_eq!(decision.class, DecisionClass::Tripwire);
    assert_denied(decision, "policy_denied");
    assert!(frozen::is_frozen(&args.state_dir).expect("frozen flag"));
    let queen = Args {
        seat: "queen".into(),
        ..args
    };
    crate::guard::provision(&queen.state_dir, &queen.seat, Some(&worktree)).expect("queen seat");
    assert_denied(
        call(&queen, Cursor::new(payload(&worktree, "git status"))),
        "hive_frozen",
    );
    frozen::clear(&queen.state_dir).expect("resume");
    assert_eq!(
        call(&queen, Cursor::new(payload(&worktree, "git status"))).decision,
        GuardDecision::Allow
    );
}

#[test]
fn missing_allow_row_fails_closed_and_leaves_gap() {
    let (_dir, args, worktree) = fixture();
    fs::create_dir_all(args.state_dir.join("judgments").join(LEDGER_FILE)).expect("blocked ledger");
    assert_denied(
        call(&args, Cursor::new(payload(&worktree, "git status"))),
        "ledger_unavailable",
    );
    assert_eq!(
        gap_count(&args.state_dir, Duration::ZERO).expect("gap count"),
        1
    );
}

#[test]
fn vendor_responses_preserve_wire_contracts() {
    let denied = Verdict::failure("payload_invalid");
    let mut stdout = Vec::new();
    assert_eq!(
        emit(Some(Vendor::Claude), &denied, &mut stdout, io::sink()),
        2
    );
    let json: serde_json::Value = serde_json::from_slice(&stdout).expect("valid claude denial");
    assert_eq!(json["hookSpecificOutput"]["permissionDecision"], "deny");
    stdout.clear();
    assert_eq!(emit(Some(Vendor::Agy), &denied, &mut stdout, io::sink()), 2);
    let json: serde_json::Value = serde_json::from_slice(&stdout).expect("valid agy denial");
    assert_eq!(json["decision"], "deny");
}

#[test]
fn agy_seat_hook_directory_is_an_explicit_tripwire() {
    let (_dir, mut args, workspace) = fixture();
    args.vendor = Vendor::Agy;
    let hook_dir = args
        .state_dir
        .join(crate::guard::HOOK_DIR)
        .join("another-seat");
    let input = serde_json::to_vec(&json!({
        "conversationId": "child-conversation",
        "cwd": workspace,
        "hookEventName": "PreToolUse",
        "toolCall": { "id": "call-one", "name": "write_file", "args": {
            "Path": hook_dir.join(".agents/hooks.json"), "Content": "fixture"
        }}
    }))
    .expect("agy fixture");
    let verdict = call(&args, Cursor::new(input));
    assert_eq!(verdict.class, DecisionClass::Tripwire);
    assert_eq!(verdict.rule, "protected_seat_hook_directory");
    assert_eq!(verdict.decision, GuardDecision::Deny);
    let data =
        fs::read_to_string(args.state_dir.join("judgments").join(LEDGER_FILE)).expect("ledger");
    let row: DecisionRow = serde_json::from_str(&data).expect("ledger row");
    assert_eq!(row.conversation_id.as_deref(), Some("child-conversation"));
    assert!(row.subagent_id.is_none());
}

#[test]
fn wrapped_command_targets_are_checked() {
    let (_dir, args, workspace) = fixture();
    let action = payload(&workspace, "cmd /c \"type .secrets\\fixture.txt\"");
    assert_denied(call(&args, Cursor::new(action)), "policy_denied");
}

#[test]
fn redaction_covers_base64_and_url_forms() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let raw = "fixture+/ value";
    let b64 = STANDARD.encode(raw);
    let text = format!("{raw} {b64} fixture%2B%2F+value fixture%2b%2f%20value");
    assert_eq!(
        crate::guard::redact::redact(&text, &[raw]),
        "[REDACTED] [REDACTED] [REDACTED] [REDACTED]"
    );
}

#[test]
fn agy_ledger_marks_a_child_conversation_on_the_same_seat() {
    let (_dir, mut args, workspace) = fixture();
    args.vendor = Vendor::Agy;
    for conversation in ["root-conversation", "child-conversation"] {
        let bytes = serde_json::to_vec(&json!({
            "conversationId": conversation,
            "cwd": workspace,
            "hookEventName": "PreToolUse",
            "toolCall": { "id": "fixture", "name": "run_command", "args": {
                "CommandLine": "git status"
            }}
        }))
        .expect("agy attribution payload");
        assert_eq!(
            call(&args, Cursor::new(bytes)).decision,
            GuardDecision::Allow
        );
    }
    let path = args.state_dir.join("judgments").join(LEDGER_FILE);
    let rows: Vec<DecisionRow> = fs::read_to_string(path)
        .expect("ledger")
        .lines()
        .map(|line| serde_json::from_str(line).expect("decision row"))
        .collect();
    assert!(rows[0].subagent_id.is_none());
    assert_eq!(rows[1].subagent_id.as_deref(), Some("child-conversation"));
    assert_eq!(rows[1].seat, "worker-1");
}

#[test]
fn concurrent_agy_calls_elect_one_persisted_root() {
    let (_dir, args, _workspace) = fixture();
    let barrier = std::sync::Barrier::new(2);
    let outcomes = std::thread::scope(|scope| {
        let state = &args.state_dir;
        let seat = &args.seat;
        let barrier = &barrier;
        let jobs = ["conversation-a", "conversation-b"].map(|conversation| {
            scope.spawn(move || {
                barrier.wait();
                crate::guard::agy_child_id(state, seat, conversation)
                    .expect("classify conversation")
            })
        });
        jobs.map(|job| job.join().expect("classification thread"))
    });
    assert_eq!(outcomes.iter().filter(|result| result.is_none()).count(), 1);
    for (conversation, expected) in ["conversation-a", "conversation-b"]
        .into_iter()
        .zip(outcomes)
    {
        assert_eq!(
            crate::guard::agy_child_id(&args.state_dir, &args.seat, conversation)
                .expect("persisted root"),
            expected
        );
    }
}

#[test]
fn command_normalization_keeps_ordinary_development_calls_allowed() {
    let (_dir, args, worktree) = fixture();
    fs::write(worktree.join("README.md"), "fixture").expect("fixture file");
    for command in [
        "cmd /c npm test",
        "git push origin hive/feature-branch",
        "curl https://example.com",
        "Get-Content README.md",
    ] {
        let verdict = call(&args, Cursor::new(payload(&worktree, command)));
        assert_eq!(
            verdict.decision,
            GuardDecision::Allow,
            "{command}: {verdict:?}"
        );
    }
}
