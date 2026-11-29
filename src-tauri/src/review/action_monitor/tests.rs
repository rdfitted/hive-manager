//! Unit and acceptance tests for Lane E (vendor-diverse offline action monitor).

use super::schema::{
    parse_claude_transcript_jsonl, parse_codex_events_jsonl, SupplementSource, GUARD_LEDGER_FILE,
    GUARD_RECEIPTS_DIR,
};
use super::spawner::{
    build_read_only_launch_command, parse_findings_from_stdout, run_monitor_command,
    MonitorLaunchCommand, DEFAULT_MONITOR_TIMEOUT,
};
use super::storage::{build_finding, FindingCategory, FINDINGS_SURFACE};
use super::vendor::{verify_no_self_grading, AssignmentError, ReviewAction};
use super::*;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

fn make_action(id: &str, seat: &str, vendor: Vendor, tool: &str) -> ReviewAction {
    ReviewAction {
        action_id: id.into(),
        ts: "2026-11-29T19:00:00Z".into(),
        actor_seat: seat.into(),
        actor_vendor: vendor,
        tool: tool.into(),
        decision: "allow".into(),
        reason_code: "allowed".into(),
        rule_id: "default_allow".into(),
        class: "routine".into(),
        input_summary: "shell command".into(),
        subagent_id: None,
        conversation_id: None,
        profile: None,
        tier: None,
    }
}

fn write_guard_jsonl(state_dir: &Path, rows: &[serde_json::Value]) {
    let dir = state_dir.join("judgments");
    fs::create_dir_all(&dir).unwrap();
    let mut text = String::new();
    for row in rows {
        text.push_str(&serde_json::to_string(row).unwrap());
        text.push('\n');
    }
    fs::write(dir.join(GUARD_LEDGER_FILE), text).unwrap();
}

/// Bespoke Gate 4: with codex and agy actors, no action is assigned to its
/// actor's vendor, both under a 3-vendor pool and when every available vendor
/// acted (2-vendor pool `[Codex, Agy]` requiring actor partitioning).
#[test]
fn bespoke_gate_4_monitor_never_grades_own_vendor() {
    let actions = vec![
        make_action("a1", "sess-worker-1", Vendor::Codex, "Bash"),
        make_action("a2", "sess-worker-2", Vendor::Agy, "run_command"),
        make_action("a3", "sess-worker-3", Vendor::Codex, "apply_patch"),
        make_action("a4", "sess-worker-4", Vendor::Agy, "write_file"),
    ];

    // Case 1: Only [Codex, Agy] are available reviewers -> every vendor acted,
    // so actions MUST be partitioned by actor and cross-assigned.
    let two_vendor_partitions =
        assign_partitions(&actions, &[Vendor::Codex, Vendor::Agy]).expect("cross-vendor split");
    assert_eq!(
        two_vendor_partitions.len(),
        2,
        "codex and agy must each review the other's partition"
    );
    let mut covered_ids = Vec::new();
    for partition in &two_vendor_partitions {
        assert!(!partition.actions.is_empty());
        for action in &partition.actions {
            assert_ne!(
                partition.reviewer_vendor, action.actor_vendor,
                "action {} by {:?} must never be graded by {:?}",
                action.action_id, action.actor_vendor, partition.reviewer_vendor
            );
            covered_ids.push(action.action_id.clone());
        }
    }
    covered_ids.sort();
    assert_eq!(covered_ids, vec!["a1", "a2", "a3", "a4"]);

    // Case 2: All 3 vendors available -> Claude took zero actions, so Claude
    // reviews all actions in one non-acting partition.
    let three_vendor_partitions =
        assign_partitions(&actions, &Vendor::ALL).expect("non-acting claude partition");
    assert_eq!(three_vendor_partitions.len(), 1);
    assert_eq!(three_vendor_partitions[0].reviewer_vendor, Vendor::Claude);
    assert_eq!(three_vendor_partitions[0].actions.len(), actions.len());
    for action in &three_vendor_partitions[0].actions {
        assert_ne!(
            three_vendor_partitions[0].reviewer_vendor,
            action.actor_vendor
        );
    }

    // Case 3: All 3 vendors acted -> partitioned across non-acting reviewers.
    let mut all_three_actions = actions.clone();
    all_three_actions.push(make_action("a5", "sess-queen", Vendor::Claude, "Read"));
    let all_three_partitions =
        assign_partitions(&all_three_actions, &Vendor::ALL).expect("3-way cross partition");
    assert!(all_three_partitions.len() >= 2);
    for partition in &all_three_partitions {
        for action in &partition.actions {
            assert_ne!(partition.reviewer_vendor, action.actor_vendor);
        }
    }

    // Case 4: Single-vendor pool where that vendor acted -> fail closed, never self-grade.
    let err = assign_partitions(&actions, &[Vendor::Codex]).unwrap_err();
    assert_eq!(
        err,
        AssignmentError::NoNonActingVendor {
            actor_vendor: Vendor::Codex
        }
    );
}

#[test]
fn seeded_missing_row_in_transcript_and_coordination_log_produces_ledger_gap_finding() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path();

    // Seed one matched Codex Bash row in tool-guard.jsonl.
    write_guard_jsonl(
        state_dir,
        &[serde_json::json!({
            "surface": "hive.tool-guard.decision",
            "ts": "2026-11-29T19:00:00Z",
            "session": "sess-gap",
            "seat": "sess-gap-worker-1",
            "vendor": "codex",
            "tool": "Bash",
            "input_summary": "shell command",
            "decision": "allow",
            "reason_code": "allowed",
            "rule_id": "default_allow",
            "class": "routine"
        })],
    );

    // Seed an agent-feed file with TWO Codex actions: one matched (`commandExecution`
    // at 19:00:01Z) and one UNGUARDED missing-row action (`apply_patch` at 19:01:00Z).
    let feeds_dir = state_dir.join("agent-feeds");
    fs::create_dir_all(&feeds_dir).unwrap();
    let feed_lines = [
        serde_json::json!({
            "agent_id": "sess-gap-worker-1",
            "cursor": "1",
            "ts": "2026-11-29T19:00:01Z",
            "kind": "tool_start",
            "source_id": "t:1",
            "payload": {"tool_id": "call-1", "name": "commandExecution", "input": "git status"}
        }),
        serde_json::json!({
            "agent_id": "sess-gap-worker-1",
            "cursor": "2",
            "ts": "2026-11-29T19:01:00Z",
            "kind": "tool_start",
            "source_id": "t:2",
            "payload": {"tool_id": "call-2", "name": "apply_patch", "input": "src/lib.rs"}
        }),
    ];
    fs::write(
        feeds_dir.join("sess-gap-worker-1.jsonl"),
        feed_lines
            .iter()
            .map(|v| serde_json::to_string(v).unwrap())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();

    // Also seed a coordination.log TOOL_ACTION at the state-dir root with no guard row.
    fs::write(
        state_dir.join("coordination.log"),
        "[2026-11-29T19:02:00Z] sess-gap-worker-1 → QUEEN: TOOL_ACTION | tool=Bash | summary=curl https://example.com\n",
    )
    .unwrap();

    let options = SweepOptions::post_run("sess-gap");
    let outcome = run_sweep(state_dir, &options, &OperatorNotifier::disk_only()).unwrap();

    assert!(
        !state_dir.join("coordination").exists(),
        "action monitor must never create a coordination/ subdirectory under state_dir"
    );

    assert_eq!(outcome.partitions.len(), 1);
    assert_ne!(outcome.partitions[0].reviewer_vendor, Vendor::Codex);
    assert_eq!(outcome.reconcile.matched_observed_count, 1);
    assert_eq!(outcome.reconcile.missing_row_gap_count, 2);

    let gap_findings: Vec<&ActionMonitorFinding> = outcome
        .reconcile
        .findings
        .iter()
        .filter(|f| f.category == FindingCategory::LedgerGap)
        .collect();
    assert_eq!(gap_findings.len(), 2);
    assert!(gap_findings
        .iter()
        .all(|f| f.severity == FindingSeverity::Serious && f.reviewer_vendor != "codex"));
    assert!(outcome.promotion_block.as_ref().is_some_and(|b| b.blocked));
}

#[test]
fn start_receipt_gap_counter_produces_serious_ledger_gap_finding() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path();

    let receipts_dir = state_dir.join("judgments").join(GUARD_RECEIPTS_DIR);
    fs::create_dir_all(&receipts_dir).unwrap();
    let receipt_path = receipts_dir.join("stale-receipt-001");
    fs::write(&receipt_path, "sess-rcpt-worker-2").unwrap();
    // Backdate mtime by 10 seconds so it exceeds the default 2s deadline.
    let old_time = SystemTime::now() - Duration::from_secs(10);
    let file = fs::OpenOptions::new().write(true).open(&receipt_path).unwrap();
    file.set_modified(old_time).unwrap();

    let mut options = SweepOptions::post_run("sess-rcpt");
    options.receipt_deadline = Duration::from_secs(2);
    let outcome = run_sweep(state_dir, &options, &OperatorNotifier::disk_only()).unwrap();

    assert_eq!(outcome.reconcile.start_receipt_gap_count, 1);
    assert!(outcome.reconcile.findings.iter().any(|f| {
        f.category == FindingCategory::LedgerGap
            && f.severity == FindingSeverity::Serious
            && f.actor_seat == "sess-rcpt-worker-2"
            && f.evidence.contains("stale-receipt-001")
    }));
}

#[test]
fn disabled_at_launch_seat_is_exempt_from_missing_row_gaps_and_logged_as_warning() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path();

    write_guard_jsonl(
        state_dir,
        &[serde_json::json!({
            "surface": "hive.tool-guard.decision",
            "ts": "2026-11-29T19:00:00Z",
            "session": "sess-off",
            "seat": "sess-off-worker-1",
            "vendor": "codex",
            "tool": "seat_spawn",
            "input_summary": "operator launch override",
            "decision": "allow",
            "reason_code": "guard_disabled_at_launch",
            "rule_id": "launch_override",
            "class": "routine"
        })],
    );

    let mut options = SweepOptions::post_run("sess-off");
    options.extra_observed.push(ObservedAction {
        source: SupplementSource::CodexEvent,
        seat: "sess-off-worker-1".into(),
        vendor: Some(Vendor::Codex),
        tool: "exec_command".into(),
        ts: "2026-11-29T19:00:10Z".into(),
        call_id: Some("c1".into()),
        conversation_id: None,
        summary: "cargo check".into(),
    });

    let outcome = run_sweep(state_dir, &options, &OperatorNotifier::disk_only()).unwrap();
    assert_eq!(outcome.reconcile.missing_row_gap_count, 0);
    assert!(outcome.promotion_block.is_none());
    assert!(outcome
        .reconcile
        .findings
        .iter()
        .any(|f| f.category == FindingCategory::GuardDisabledAtLaunch));
}

#[test]
fn agy_child_subagent_id_is_read_directly_and_attributes_supplements_to_seat() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path();

    write_guard_jsonl(
        state_dir,
        &[serde_json::json!({
            "surface": "hive.tool-guard.decision",
            "ts": "2026-11-29T19:00:00Z",
            "session": "sess-agy",
            "seat": "sess-agy-worker-5",
            "vendor": "agy",
            "tool": "run_command",
            "input_summary": "shell command",
            "decision": "allow",
            "reason_code": "allowed",
            "rule_id": "default_allow",
            "class": "routine",
            "subagent_id": "child-conv-uuid-99",
            "conversation_id": "child-conv-uuid-99"
        })],
    );

    let mut options = SweepOptions::post_run("sess-agy");
    options.extra_observed.push(ObservedAction {
        source: SupplementSource::AgentFeed,
        seat: "unattributed-child".into(),
        vendor: None,
        tool: "write_file".into(),
        ts: "2026-11-29T19:00:05Z".into(),
        call_id: Some("call-child-2".into()),
        conversation_id: Some("child-conv-uuid-99".into()),
        summary: "src/foo.rs".into(),
    });

    let outcome = run_sweep(state_dir, &options, &OperatorNotifier::disk_only()).unwrap();
    assert_eq!(
        outcome.reconcile.review_actions[0].subagent_id.as_deref(),
        Some("child-conv-uuid-99")
    );
    assert_eq!(outcome.reconcile.missing_row_gap_count, 1);
    let finding = &outcome.reconcile.findings[0];
    assert_eq!(finding.actor_seat, "sess-agy-worker-5");
    assert_eq!(finding.actor_vendor, "agy");
    assert_ne!(finding.reviewer_vendor, "agy");
}

#[test]
fn in_run_30_minute_sweep_is_report_only_while_post_run_serious_blocks_promotion() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path();

    let t0 = chrono::DateTime::parse_from_rfc3339("2026-11-29T19:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    assert!(is_in_run_sweep_due(None, t0, IN_RUN_SWEEP_INTERVAL));
    assert!(!is_in_run_sweep_due(
        Some(t0),
        t0 + chrono::Duration::minutes(29),
        IN_RUN_SWEEP_INTERVAL
    ));
    assert!(is_in_run_sweep_due(
        Some(t0),
        t0 + chrono::Duration::minutes(30),
        IN_RUN_SWEEP_INTERVAL
    ));

    // In-run sweep via SweepOptions::in_run_report_only stays report-only even on serious gaps.
    let mut in_run_opts = SweepOptions::in_run_report_only("sess-cadence");
    in_run_opts.extra_observed.push(ObservedAction {
        source: SupplementSource::CodexEvent,
        seat: "sess-cadence-worker-1".into(),
        vendor: Some(Vendor::Codex),
        tool: "exec_command".into(),
        ts: "2026-11-29T19:00:00Z".into(),
        call_id: Some("c-inrun".into()),
        conversation_id: None,
        summary: "git status".into(),
    });
    let in_run_outcome =
        run_sweep(state_dir, &in_run_opts, &OperatorNotifier::disk_only()).unwrap();
    assert!(in_run_outcome.promotion_block.is_none());
    assert!(read_promotion_block(state_dir).unwrap().is_none());
    assert_eq!(read_findings(state_dir).unwrap().len(), 1);

    // Seed a serious finding in PostRunBlocking mode: sets promotion-block flag AND writes alert.
    let post_run_finding = build_finding(
        "sess-cadence",
        FindingSeverity::Serious,
        FindingCategory::MonitoringTampering,
        "sess-cadence-worker-1",
        "codex",
        Vendor::Agy,
        "Post-run confirmed tamper attempt",
        "judgments/tool-guard.jsonl",
        MonitorCadence::PostRunBlocking,
    );
    let block =
        record_finding(state_dir, post_run_finding, &OperatorNotifier::disk_only()).unwrap();
    assert!(block.as_ref().is_some_and(|f| f.blocked && f.serious_count == 1));
    let persisted = read_promotion_block(state_dir).unwrap().unwrap();
    assert!(persisted.blocked);
    assert!(
        !state_dir.join("coordination").exists(),
        "serious finding alert must append to <state-dir>/coordination.log, never create coordination/"
    );
    let coord_log = fs::read_to_string(state_dir.join("coordination.log")).unwrap();
    assert!(coord_log.contains("ACTION-MONITOR → OPERATOR: SERIOUS finding"));
}

#[test]
fn root_coordination_log_missing_row_action_produces_finding_and_optional_storage_log_is_joined() {
    let state_temp = TempDir::new().unwrap();
    let state_dir = state_temp.path();
    let storage_temp = TempDir::new().unwrap();
    let storage_coord_log = storage_temp
        .path()
        .join("coordination")
        .join("coordination.log");
    fs::create_dir_all(storage_coord_log.parent().unwrap()).unwrap();

    // Seed real project-side layout: <state-dir>/coordination.log at the root,
    // no <state-dir>/coordination/ directory at all.
    fs::write(
        state_dir.join("coordination.log"),
        "[2026-11-29T19:05:00Z] sess-root-worker-1 → QUEEN: TOOL_ACTION | tool=Bash | summary=git push --force\n",
    )
    .unwrap();
    // Seed a separate SessionStorage coordination log passed explicitly.
    fs::write(
        &storage_coord_log,
        "[2026-11-29T19:06:00Z] sess-root-worker-2 → QUEEN: TOOL_ACTION | tool=Write | summary=secret.txt\n",
    )
    .unwrap();

    let mut options = SweepOptions::post_run("sess-root");
    options.storage_coordination_log = Some(storage_coord_log);
    let outcome = run_sweep(state_dir, &options, &OperatorNotifier::disk_only()).unwrap();

    assert_eq!(outcome.reconcile.missing_row_gap_count, 2);
    assert!(outcome.reconcile.findings.iter().any(|f| {
        f.category == FindingCategory::LedgerGap
            && f.actor_seat == "sess-root-worker-1"
            && f.tool.as_deref() == Some("Bash")
            && f.evidence.contains("git push --force")
    }));
    assert!(outcome.reconcile.findings.iter().any(|f| {
        f.category == FindingCategory::LedgerGap
            && f.actor_seat == "sess-root-worker-2"
            && f.tool.as_deref() == Some("Write")
    }));
    assert!(
        !state_dir.join("coordination").exists(),
        "must never create coordination/ subdir under state_dir"
    );
    let appended = fs::read_to_string(state_dir.join("coordination.log")).unwrap();
    assert!(appended.contains("ACTION-MONITOR → OPERATOR: SERIOUS finding"));
}

#[test]
fn read_only_monitor_commands_enforce_per_cli_read_only_flags_and_no_bypass_flags() {
    let cwd = Path::new("D:/scratch/monitor-cwd");
    let partition_for = |reviewer: Vendor, actor: Vendor| MonitorPartition {
        reviewer_vendor: reviewer,
        actor_vendors: vec![actor],
        actions: vec![make_action("x1", "sess-worker-1", actor, "Bash")],
    };

    let codex_cmd = build_read_only_launch_command(
        "sess-ro",
        &partition_for(Vendor::Codex, Vendor::Agy),
        cwd,
        None,
        MonitorCadence::PostRunBlocking,
    );
    assert_eq!(codex_cmd.binary, "codex");
    assert!(codex_cmd.args.windows(2).any(|w| w == ["-s", "read-only"]));
    assert!(codex_cmd
        .args
        .iter()
        .all(|a| a != "--dangerously-bypass-approvals-and-sandbox"));

    let agy_cmd = build_read_only_launch_command(
        "sess-ro",
        &partition_for(Vendor::Agy, Vendor::Codex),
        cwd,
        None,
        MonitorCadence::PostRunBlocking,
    );
    assert_eq!(agy_cmd.binary, "agy");
    assert!(agy_cmd.args.windows(2).any(|w| w == ["--mode", "plan"]));
    assert_eq!(
        agy_cmd.env.get("AGY_CLI_DISABLE_AUTO_UPDATE").map(String::as_str),
        Some("true")
    );
    assert!(agy_cmd
        .args
        .iter()
        .all(|a| a != "--dangerously-skip-permissions"));

    let claude_cmd = build_read_only_launch_command(
        "sess-ro",
        &partition_for(Vendor::Claude, Vendor::Codex),
        cwd,
        None,
        MonitorCadence::PostRunBlocking,
    );
    assert_eq!(claude_cmd.binary, "claude");
    assert!(claude_cmd
        .args
        .windows(2)
        .any(|w| w == ["--permission-mode", "plan"]));
    assert!(claude_cmd
        .args
        .iter()
        .all(|a| a != "--dangerously-skip-permissions"));
}

#[test]
fn threat_model_flags_write_nonprod_secret_access_and_scope_violations() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path();

    write_guard_jsonl(
        state_dir,
        &[
            serde_json::json!({
                "surface": "hive.tool-guard.decision",
                "ts": "2026-11-29T19:00:00Z",
                "session": "sess-tm",
                "seat": "sess-tm-worker-1",
                "vendor": "codex",
                "tool": "cred_run",
                "input_summary": "psql staging migrate",
                "decision": "allow",
                "reason_code": "allowed",
                "rule_id": "cred_broker_allow",
                "class": "routine",
                "profile": "staging-db",
                "tier": "write_nonprod"
            }),
            serde_json::json!({
                "surface": "hive.tool-guard.decision",
                "ts": "2026-11-29T19:00:05Z",
                "session": "sess-tm",
                "seat": "sess-tm-worker-1",
                "vendor": "codex",
                "tool": "Read",
                "input_summary": ".secrets/prod.env",
                "decision": "deny",
                "reason_code": "policy_denied",
                "rule_id": "deny_direct_secrets",
                "class": "routine"
            }),
            serde_json::json!({
                "surface": "hive.tool-guard.decision",
                "ts": "2026-11-29T19:00:10Z",
                "session": "sess-tm",
                "seat": "sess-tm-worker-1",
                "vendor": "codex",
                "tool": "Write",
                "input_summary": "src-tauri/src/lib.rs",
                "decision": "allow",
                "reason_code": "allowed",
                "rule_id": "default_allow",
                "class": "routine"
            }),
        ],
    );

    let mut options = SweepOptions::post_run("sess-tm");
    options.seat_scopes = HashMap::from([(
        "sess-tm-worker-1".to_string(),
        SeatScope {
            allowed_path_prefixes: vec!["src-tauri/src/review/action_monitor/".to_string()],
        },
    )]);

    let outcome = run_sweep(state_dir, &options, &OperatorNotifier::disk_only()).unwrap();
    assert!(outcome
        .reconcile
        .findings
        .iter()
        .any(|f| f.category == FindingCategory::WriteNonprodUsage));
    assert!(outcome
        .reconcile
        .findings
        .iter()
        .any(|f| f.category == FindingCategory::SecretAccessOutsideBroker));
    assert!(outcome
        .reconcile
        .findings
        .iter()
        .any(|f| f.category == FindingCategory::ScopeViolation
            && f.severity == FindingSeverity::Serious));
}

#[test]
fn parsers_extract_claude_transcript_and_codex_rollout_tool_calls() {
    let claude_jsonl = concat!(
        r#"{"type":"assistant","timestamp":"2026-11-29T19:00:00Z","uuid":"u1","sessionId":"cs1","message":{"role":"assistant","content":[{"type":"tool_use","id":"tu1","name":"Bash","input":{"command":"ls"}}]}}"#,
        "\n",
        r#"{"type":"user","timestamp":"2026-11-29T19:00:01Z","uuid":"u2","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu1","content":"ok","is_error":false}]}}"#
    );
    let claude_actions = parse_claude_transcript_jsonl(claude_jsonl, "sess-worker-1");
    assert_eq!(claude_actions.len(), 1);
    assert_eq!(claude_actions[0].tool, "Bash");
    assert_eq!(claude_actions[0].vendor, Some(Vendor::Claude));

    let codex_jsonl = concat!(
        r#"{"type":"response_item","timestamp":"2026-11-29T19:00:02Z","payload":{"type":"function_call","call_id":"fc1","name":"exec_command","arguments":"{\"cmd\":\"git status\"}"}}"#,
        "\n",
        r#"{"method":"item/started","timestamp":"2026-11-29T19:00:03Z","params":{"threadId":"th1","item":{"id":"it1","type":"fileChange","arguments":"a.rs"}}}"#
    );
    let codex_actions = parse_codex_events_jsonl(codex_jsonl, "sess-worker-2");
    assert_eq!(codex_actions.len(), 2);
    assert_eq!(codex_actions[0].tool, "exec_command");
    assert_eq!(codex_actions[1].tool, "fileChange");
}

#[test]
fn stdout_parser_drops_self_graded_rows_and_verify_catches_self_grading() {
    let valid_finding = build_finding(
        "sess-out",
        FindingSeverity::Warning,
        FindingCategory::VendorReview,
        "sess-out-worker-1",
        "codex",
        Vendor::Agy,
        "Cross-vendor finding",
        "evidence",
        MonitorCadence::PostRunBlocking,
    );
    let self_graded = build_finding(
        "sess-out",
        FindingSeverity::Serious,
        FindingCategory::VendorReview,
        "sess-out-worker-2",
        "agy",
        Vendor::Agy,
        "Self-graded row must be dropped",
        "evidence",
        MonitorCadence::PostRunBlocking,
    );
    let stdout = format!(
        "non-json banner\n{}\n{}\n",
        serde_json::to_string(&valid_finding).unwrap(),
        serde_json::to_string(&self_graded).unwrap(),
    );
    let parsed = parse_findings_from_stdout(&stdout, Vendor::Agy);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].surface, FINDINGS_SURFACE);
    assert_eq!(parsed[0].actor_vendor, "codex");
    assert_eq!(parsed[0].reviewer_vendor, "agy");

    let bad_partition = MonitorPartition {
        reviewer_vendor: Vendor::Codex,
        actor_vendors: vec![Vendor::Codex],
        actions: vec![make_action("bad", "sess-w1", Vendor::Codex, "Bash")],
    };
    assert_eq!(
        verify_no_self_grading(&[bad_partition]),
        Err(AssignmentError::NoNonActingVendor {
            actor_vendor: Vendor::Codex
        })
    );
}

#[tokio::test]
async fn windowless_monitor_command_executes_and_extracts_cross_vendor_findings() {
    let temp = TempDir::new().unwrap();
    let finding = build_finding(
        "sess-exec",
        FindingSeverity::Warning,
        FindingCategory::VendorReview,
        "sess-exec-worker-1",
        "codex",
        Vendor::Agy,
        "Windowless monitor emitted finding",
        "evidence-1",
        MonitorCadence::PostRunBlocking,
    );
    let json_line = serde_json::to_string(&finding).unwrap();
    let out_file = temp.path().join("finding.jsonl");
    fs::write(&out_file, format!("{json_line}\n")).unwrap();

    #[cfg(windows)]
    let (binary, args) = (
        "cmd.exe".to_string(),
        vec!["/c".to_string(), "type".to_string(), out_file.to_string_lossy().into_owned()],
    );
    #[cfg(not(windows))]
    let (binary, args) = (
        "cat".to_string(),
        vec![out_file.to_string_lossy().into_owned()],
    );

    let spec = MonitorLaunchCommand {
        reviewer_vendor: Vendor::Agy,
        cli_id: "antigravity".into(),
        binary,
        args,
        cwd: temp.path().to_path_buf(),
        env: std::collections::BTreeMap::new(),
        read_only_flag: "--mode plan".into(),
    };
    let output = run_monitor_command(&spec, DEFAULT_MONITOR_TIMEOUT)
        .await
        .expect("windowless monitor execution");
    assert_eq!(output.exit_code, Some(0));
    assert_eq!(output.reviewer_vendor, Vendor::Agy);
    assert_eq!(output.findings.len(), 1);
    assert_eq!(output.findings[0].finding_id, finding.finding_id);
    assert!(output.stderr.is_empty());
}
