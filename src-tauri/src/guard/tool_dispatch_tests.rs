//! Lane C (#519, #514 `sleep`): vendor tool dispatch and raw tool names in the ledger.
//! Owned by lane C; registered in `guard/mod.rs` by the Queen.

use super::call::{normalize_payload, Access, Input, Vendor, LABEL_LIMIT};
use super::frozen::{ALERT_FILE, HITS_FILE};
use super::ledger::{sanitize_tool_label, LEDGER_FILE};
use super::{
    provision, run_fixture, DecisionClass, DecisionRow, DecisionScope, GuardDecision, POLICY_FILE,
};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

fn replay_tool(
    vendor: &str,
    make_payload: impl FnOnce(&Path, &Path) -> Value,
) -> (GuardDecision, DecisionRow) {
    let root = tempfile::tempdir().expect("guard fixture root");
    let state = root.path().join(".hive-manager").join("hive-session");
    let worktree = root.path().join("worktree");
    fs::create_dir(&worktree).expect("worktree");
    provision(&state, "worker-2", Some(&worktree)).expect("guard provision");

    let payload = make_payload(&worktree, &state);
    let hits_path = state.join(HITS_FILE);
    let hits_before = read_hit_counter(&hits_path);
    let decision = run_fixture(
        vendor,
        &state,
        "hive-session",
        "worker-2",
        &serde_json::to_vec(&payload).expect("fixture payload"),
    );
    assert_eq!(read_hit_counter(&hits_path), hits_before);
    assert!(!state.join(ALERT_FILE).exists());
    let ledger = fs::read_to_string(state.join("judgments").join(LEDGER_FILE)).expect("ledger");
    let row = serde_json::from_str(ledger.trim()).expect("one decision row");
    (decision, row)
}

fn read_hit_counter(path: &Path) -> Option<Vec<u8>> {
    match fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("read fixture tripwire counter: {error}"),
    }
}

fn replay_plan_exit(add_args: impl FnOnce(&mut Value, &Path)) -> (GuardDecision, DecisionRow) {
    replay_tool("agy", |worktree, state| {
        let mut payload: Value =
            serde_json::from_str(include_str!("fixtures/agy/plan-mode-exit.json"))
                .expect("recorded plan exit");
        let captured_cwd = payload["cwd"].as_str().expect("captured cwd");
        let captured_file = format!("{captured_cwd}\\hello.txt");
        let plan = payload["toolCall"]["args"]["plan"]
            .as_str()
            .expect("captured plan")
            .replace(
                captured_file.as_str(),
                &worktree.join("hello.txt").to_string_lossy(),
            );
        payload["cwd"] = json!(worktree);
        let args = &mut payload["toolCall"]["args"];
        args["plan"] = json!(plan);
        add_args(args, state);
        payload
    })
}

fn replay_named_tool(vendor: &str, name: &str, input: Value) -> (GuardDecision, DecisionRow) {
    replay_tool(vendor, |worktree, _| {
        json!({
            "cwd": worktree,
            "hook_event_name": "PreToolUse",
            "tool_name": name,
            "tool_input": input,
        })
    })
}

#[test]
fn unsupported_tool_is_denied_and_logged_by_name() {
    let (decision, row) = replay_named_tool("codex", "unregistered_tool", json!({}));
    assert_eq!(decision, GuardDecision::Deny);
    assert_eq!(row.reason_code, "tool_unsupported");
    assert_eq!(row.tool, "unregistered_tool");
}

#[test]
fn oversized_tool_name_is_truncated_in_the_ledger() {
    let name = "a".repeat(LABEL_LIMIT + 100);
    let (decision, row) = replay_named_tool("codex", &name, json!({}));
    assert_eq!(decision, GuardDecision::Deny);
    assert_eq!(row.reason_code, "payload_invalid");
    assert_eq!(row.tool, name[..LABEL_LIMIT]);
}

#[test]
fn invalid_tool_name_bytes_are_replaced_in_the_ledger() {
    for (name, expected) in [("write_file ", "write_file?"), ("write_file é", "write_file???")] {
        let (decision, row) = replay_named_tool("codex", name, json!({}));
        assert_eq!(decision, GuardDecision::Deny);
        assert_eq!(row.reason_code, "payload_invalid");
        assert_eq!(row.tool, expected);
    }
}

#[test]
fn secret_looking_tool_name_is_redacted_before_truncation() {
    let token = format!("sk-{}", "x".repeat(30));
    let oversized = format!("{}{token}", "a".repeat(LABEL_LIMIT - 2));
    for (name, reason) in [(&token, "tool_unsupported"), (&oversized, "payload_invalid")] {
        let (decision, row) = replay_named_tool("codex", name, json!({}));
        assert_eq!(decision, GuardDecision::Deny);
        assert_eq!(row.reason_code, reason);
        assert_eq!(row.tool, "[REDACTED]");
    }
    let (decision, row) = replay_named_tool("codex", &format!("{token} "), json!({}));
    assert_eq!(decision, GuardDecision::Deny);
    assert_eq!(row.reason_code, "payload_invalid");
    assert_eq!(row.tool, "[REDACTED]");
}

#[test]
fn known_secret_tool_name_is_redacted_before_sanitizing() {
    let secret = "example secret value";
    assert_eq!(
        sanitize_tool_label(&format!("prefix-{secret}"), &[secret]),
        "[REDACTED]"
    );
}

#[test]
fn quoted_credentials_are_redacted_from_failed_tool_labels() {
    let secret = "fixtureCredential123";
    for key in ["api_key", "api_ékey"] {
        let name = format!(r#"tool-"{key}":"{secret}""#);
        let (decision, row) = replay_named_tool("codex", &name, json!({}));
        assert_eq!(decision, GuardDecision::Deny);
        assert_eq!(row.reason_code, "payload_invalid");
        assert_eq!(row.tool, "[REDACTED]");
    }
}

#[test]
fn known_secret_tool_name_is_redacted_after_sanitizing() {
    assert_eq!(
        sanitize_tool_label("tool-known!secret", &["known?secret"]),
        "[REDACTED]"
    );
}

#[test]
fn codex_clocksleep_is_allowed_without_write_targets() {
    let (decision, row) = replay_named_tool("codex", "clocksleep", json!({"duration_ms": 25000}));
    assert_eq!(decision, GuardDecision::Allow);
    assert_eq!(row.write_scope, Some(DecisionScope::NoWriteTargets));
}

#[test]
fn claude_clocksleep_remains_unsupported() {
    let (decision, row) = replay_named_tool("claude", "clocksleep", json!({"duration_ms": 25000}));
    assert_eq!(decision, GuardDecision::Deny);
    assert_eq!(row.reason_code, "tool_unsupported");
    assert_eq!(row.tool, "clocksleep");
}

#[test]
fn agy_plan_mode_exit_allows_inline_plan_without_write_targets() {
    let (decision, row) = replay_plan_exit(|_, _| {});
    assert_eq!(decision, GuardDecision::Allow);
    assert_eq!(row.tool, "exit_plan_mode");
    assert_eq!(row.write_scope, Some(DecisionScope::NoWriteTargets));
}

#[test]
fn agy_plan_mode_exit_denies_an_extra_path_argument() {
    let (decision, row) = replay_plan_exit(|args, state| {
        args["TargetFile"] = json!(state.with_file_name("outside-plan.md"));
    });
    assert_eq!(decision, GuardDecision::Deny);
    assert_eq!(row.reason_code, "payload_invalid");
}

#[test]
fn agy_namespaced_plan_mode_exit_retains_reference_scanning() {
    let worktree = tempfile::tempdir().expect("guard fixture worktree");
    let target = "notes/plan.md";
    let payload = json!({
        "cwd": worktree.path(),
        "hookEventName": "PreToolUse",
        "toolCall": {
            "name": "workspace__exit_plan_mode",
            "args": {"plan": format!("Review `{target}`.")}
        },
    });
    let call = normalize_payload(Vendor::Agy, &payload).expect("namespaced write");
    assert_eq!(call.access, Access::Write);
    let Input::Structured(input) = call.input else {
        panic!("expected structured tool input");
    };
    assert!(input.paths.is_empty());
    assert!(input.references.iter().any(|reference| reference == target));
}

#[test]
fn agy_plan_mode_exit_allows_prose_references_without_a_tripwire() {
    let (decision, row) = replay_plan_exit(|args, state| {
        let prior_hits = json!({"worker-2": [chrono::Utc::now().timestamp()]});
        fs::write(state.join(HITS_FILE), prior_hits.to_string()).expect("seed tripwire counter");
        args["plan"] = json!(format!(
            "The session state is at `{}`, the policy is at `{}`, and outside notes are at `{}`.",
            state.display(),
            state.join(POLICY_FILE).display(),
            state.with_file_name("outside-notes.md").display(),
        ));
    });
    assert_eq!(decision, GuardDecision::Allow);
    assert_eq!(row.class, DecisionClass::Routine);
    assert_eq!(row.write_scope, Some(DecisionScope::NoWriteTargets));
}
