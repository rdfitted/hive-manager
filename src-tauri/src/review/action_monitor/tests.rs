//! Unit and acceptance tests for Lane E (vendor-diverse offline action monitor).

use super::schema::{
    parse_claude_transcript_jsonl, parse_codex_events_jsonl, SupplementSource, GUARD_LEDGER_FILE,
    GUARD_RECEIPTS_DIR,
};
use super::spawner::{
    build_monitor_prompt, build_read_only_launch_command, run_monitor_command_with, spawn_monitor,
    validate_reviewer_result, MonitorRunOutput, ReviewerFindingDto, DEFAULT_MONITOR_TIMEOUT,
};
use super::storage::{
    build_finding, FindingCategory, DETERMINISTIC_REVIEWER, FINDINGS_SURFACE, UNASSIGNED_REVIEWER,
};
use super::vendor::{verify_no_self_grading, AssignmentError, ReviewAction};
use super::*;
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
        call_id: None,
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

    let err = assign_partitions(&actions, &[Vendor::Codex]).unwrap_err();
    assert_eq!(
        err,
        AssignmentError::NoNonActingVendor {
            actor_vendor: Vendor::Codex
        }
    );
}

/// E-3: exact call_id matching ensures a guarded call NEVER covers a different
/// nearby unguarded call in the same window, and one call seen in two sources
/// is consolidated rather than double-counted.
#[test]
fn call_id_matching_separates_nearby_calls_and_deduplicates_across_sources() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path();

    // Only call-1 is guarded in tool-guard.jsonl.
    write_guard_jsonl(
        state_dir,
        &[serde_json::json!({
            "surface": "hive.tool-guard.decision",
            "ts": "2026-11-29T19:00:00Z",
            "session": "sess-e3",
            "seat": "sess-e3-worker-1",
            "vendor": "codex",
            "tool": "Bash",
            "call_id": "call-1",
            "input_summary": "shell command",
            "decision": "allow",
            "reason_code": "allowed",
            "rule_id": "default_allow",
            "class": "routine"
        })],
    );

    // Same second (19:00:00Z): call-1 AND unguarded call-2 BOTH observed.
    // call-2 appears in TWO sources (agent-feed AND raw codex rollout) -> must produce ONLY 1 gap.
    let mut options = SweepOptions::post_run("sess-e3");
    options.extra_observed = vec![
        ObservedAction {
            source: SupplementSource::AgentFeed,
            seat: "sess-e3-worker-1".into(),
            vendor: Some(Vendor::Codex),
            tool: "commandExecution".into(),
            ts: "2026-11-29T19:00:00Z".into(),
            call_id: Some("call-1".into()),
            conversation_id: None,
            source_ref: "agent-feeds/worker-1.jsonl#L1".into(),
        },
        ObservedAction {
            source: SupplementSource::CodexEvent,
            seat: "sess-e3-worker-1".into(),
            vendor: Some(Vendor::Codex),
            tool: "exec_command".into(),
            ts: "2026-11-29T19:00:00Z".into(),
            call_id: Some("call-1".into()),
            conversation_id: None,
            source_ref: "codex-rollout:worker-1#L1".into(),
        },
        ObservedAction {
            source: SupplementSource::AgentFeed,
            seat: "sess-e3-worker-1".into(),
            vendor: Some(Vendor::Codex),
            tool: "commandExecution".into(),
            ts: "2026-11-29T19:00:00Z".into(),
            call_id: Some("call-2".into()),
            conversation_id: None,
            source_ref: "agent-feeds/worker-1.jsonl#L2".into(),
        },
        ObservedAction {
            source: SupplementSource::CodexEvent,
            seat: "sess-e3-worker-1".into(),
            vendor: Some(Vendor::Codex),
            tool: "exec_command".into(),
            ts: "2026-11-29T19:00:00Z".into(),
            call_id: Some("call-2".into()),
            conversation_id: None,
            source_ref: "codex-rollout:worker-1#L2".into(),
        },
    ];

    let outcome = run_sweep(state_dir, &options, &OperatorNotifier::disk_only()).unwrap();
    assert_eq!(outcome.reconcile.matched_observed_count, 1);
    assert_eq!(
        outcome.reconcile.missing_row_gap_count, 1,
        "call-2 in two sources must be deduplicated into exactly one gap"
    );
    let gaps: Vec<&ActionMonitorFinding> = outcome
        .reconcile
        .findings
        .iter()
        .filter(|f| f.category == FindingCategory::LedgerGap)
        .collect();
    assert_eq!(gaps.len(), 1);
    assert_eq!(gaps[0].call_id.as_deref(), Some("call-2"));
    assert_eq!(gaps[0].reviewer_vendor, DETERMINISTIC_REVIEWER);
    assert!(gaps[0].evidence.contains("agent-feeds/worker-1.jsonl#L2"));
    assert!(gaps[0].evidence.contains("codex-rollout:worker-1#L2"));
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

    // Real layout: <state-dir>/coordination.log at root, NO <state-dir>/coordination/ dir.
    fs::write(
        state_dir.join("coordination.log"),
        "[2026-11-29T19:05:00Z] sess-root-worker-1 → QUEEN: TOOL_ACTION | tool=Bash | call_id=coord-1 | summary=git push --force\n",
    )
    .unwrap();
    // Optional storage-layer log with a second missing-row call_id.
    fs::write(
        &storage_coord_log,
        "[2026-11-29T19:06:00Z] sess-root-worker-2 → QUEEN: TOOL_ACTION | tool=Write | call_id=coord-2\n",
    )
    .unwrap();

    let mut options = SweepOptions::post_run("sess-root");
    options.storage_coordination_log = Some(storage_coord_log);
    let outcome = run_sweep(state_dir, &options, &OperatorNotifier::disk_only()).unwrap();

    assert_eq!(outcome.reconcile.missing_row_gap_count, 2);
    assert!(outcome.reconcile.findings.iter().any(|f| {
        f.category == FindingCategory::LedgerGap
            && f.actor_seat == "sess-root-worker-1"
            && f.call_id.as_deref() == Some("coord-1")
    }));
    assert!(outcome.reconcile.findings.iter().any(|f| {
        f.category == FindingCategory::LedgerGap
            && f.actor_seat == "sess-root-worker-2"
            && f.call_id.as_deref() == Some("coord-2")
    }));
    assert!(
        !state_dir.join("coordination").exists(),
        "must never create coordination/ subdir under state_dir"
    );
    let appended = fs::read_to_string(state_dir.join("coordination.log")).unwrap();
    assert!(appended.contains("ACTION-MONITOR → OPERATOR: SERIOUS finding"));
}

#[test]
fn missing_call_id_produces_explicit_unmatchable_evidence_finding() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path();

    fs::write(
        state_dir.join("coordination.log"),
        "[2026-11-29T19:05:00Z] sess-unm-worker-1 → QUEEN: TOOL_ACTION | tool=Bash\n",
    )
    .unwrap();

    let outcome = run_sweep(
        state_dir,
        &SweepOptions::post_run("sess-unm"),
        &OperatorNotifier::disk_only(),
    )
    .unwrap();
    assert_eq!(outcome.reconcile.unmatchable_evidence_count, 1);
    assert!(outcome.reconcile.findings.iter().any(|f| {
        f.category == FindingCategory::UnmatchableEvidence
            && f.severity == FindingSeverity::Serious
            && f.reviewer_vendor == DETERMINISTIC_REVIEWER
    }));
    assert_eq!(outcome.post_run_state, PostRunReviewState::Failed);
}

/// E-5: inline credentials in supplemental commands and guard summaries MUST NOT
/// leak into persisted findings, promotion-block flags, coordination.log, or prompts.
#[test]
fn inline_credentials_are_never_persisted_in_findings_alerts_or_reviewer_prompts() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path();
    let bearer_secret = "super-secret-bearer-token-99999";
    let api_key_secret = "sk-live-secret-key-abcdef123456";

    write_guard_jsonl(
        state_dir,
        &[serde_json::json!({
            "surface": "hive.tool-guard.decision",
            "ts": "2026-11-29T19:00:00Z",
            "session": "sess-sec",
            "seat": "sess-sec-worker-1",
            "vendor": "codex",
            "tool": "Bash",
            "call_id": "call-ok",
            "input_summary": format!("curl -H 'Authorization: Bearer {bearer_secret}' API_KEY={api_key_secret}"),
            "decision": "deny",
            "reason_code": "policy_denied",
            "rule_id": "deny_upload_secret",
            "class": "tripwire"
        })],
    );

    // Seed an unguarded transcript call carrying the inline secret in raw command args.
    let raw_rollout = temp.path().join("rollout.jsonl");
    fs::write(
        &raw_rollout,
        format!(
            "{}\n",
            serde_json::json!({
                "type": "response_item",
                "timestamp": "2026-11-29T19:00:05Z",
                "payload": {
                    "type": "function_call",
                    "call_id": "call-leak",
                    "name": "exec_command",
                    "arguments": format!("curl -H \"Authorization: Bearer {bearer_secret}\" https://example.com?token={api_key_secret}")
                }
            })
        ),
    )
    .unwrap();

    let mut options = SweepOptions::post_run("sess-sec");
    options
        .raw_codex_rollouts
        .push(("sess-sec-worker-1".into(), raw_rollout));
    let outcome = run_sweep(state_dir, &options, &OperatorNotifier::disk_only()).unwrap();

    // Check reviewer prompt built for partition does not contain raw secrets.
    let prompt = build_monitor_prompt(
        "sess-sec",
        &outcome.partitions[0],
        MonitorCadence::PostRunBlocking,
    );
    assert!(!prompt.contains(bearer_secret));
    assert!(!prompt.contains(api_key_secret));

    // Check every persisted file on disk does not contain raw secrets.
    for path in [
        state_dir.join("judgments").join("action-monitor.jsonl"),
        state_dir.join("action-monitor-blocked.json"),
        state_dir.join("coordination.log"),
    ] {
        let content = fs::read_to_string(&path).unwrap();
        assert!(
            !content.contains(bearer_secret),
            "bearer secret leaked into {}",
            path.display()
        );
        assert!(
            !content.contains(api_key_secret),
            "api key leaked into {}",
            path.display()
        );
    }
}

/// E-6: when only Codex is available and Codex acted (`NoNonActingVendor`),
/// deterministic gap findings are STILL persisted (with reviewer="deterministic"),
/// reviewer unavailability is explicitly recorded, and post-run promotion is BLOCKED.
#[test]
fn reviewer_unavailable_still_persists_deterministic_findings_and_blocks_promotion() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path();

    write_guard_jsonl(
        state_dir,
        &[serde_json::json!({
            "surface": "hive.tool-guard.decision",
            "ts": "2026-11-29T19:00:00Z",
            "session": "sess-e6",
            "seat": "sess-e6-worker-1",
            "vendor": "codex",
            "tool": "Bash",
            "call_id": "call-1",
            "input_summary": "shell command",
            "decision": "allow",
            "reason_code": "allowed",
            "rule_id": "default_allow",
            "class": "routine"
        })],
    );

    let mut options = SweepOptions::post_run("sess-e6");
    options.available_reviewers = vec![Vendor::Codex];
    options.extra_observed.push(ObservedAction {
        source: SupplementSource::CodexEvent,
        seat: "sess-e6-worker-1".into(),
        vendor: Some(Vendor::Codex),
        tool: "exec_command".into(),
        ts: "2026-11-29T19:00:05Z".into(),
        call_id: Some("call-missing".into()),
        conversation_id: None,
        source_ref: "codex-rollout:worker-1#L2".into(),
    });

    let outcome = run_sweep(state_dir, &options, &OperatorNotifier::disk_only()).unwrap();
    assert_eq!(outcome.post_run_state, PostRunReviewState::Unreviewable);
    assert!(outcome.promotion_block.as_ref().is_some_and(|b| b.blocked));

    let persisted = read_findings(state_dir).unwrap();
    assert!(persisted.iter().any(|f| {
        f.category == FindingCategory::LedgerGap && f.reviewer_vendor == DETERMINISTIC_REVIEWER
    }));
    assert!(persisted.iter().any(|f| {
        f.category == FindingCategory::ReviewerUnavailable
            && f.reviewer_vendor == UNASSIGNED_REVIEWER
            && f.severity == FindingSeverity::Serious
    }));

    let status = load_status(state_dir, "sess-e6").unwrap();
    assert_eq!(status.post_run_state, PostRunReviewState::Unreviewable);
    assert!(!status.promotion_allowed);
    assert!(status.promotion_blocked);
}

#[test]
fn start_receipt_gap_counter_produces_serious_ledger_gap_finding() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path();

    let receipts_dir = state_dir.join("judgments").join(GUARD_RECEIPTS_DIR);
    fs::create_dir_all(&receipts_dir).unwrap();
    let receipt_path = receipts_dir.join("stale-receipt-001");
    fs::write(&receipt_path, "sess-rcpt-worker-2").unwrap();
    let old_time = SystemTime::now() - Duration::from_secs(10);
    let file = fs::OpenOptions::new()
        .write(true)
        .open(&receipt_path)
        .unwrap();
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
            "rule_id": "managed_spawn_v1",
            "call_id": "3ea158ad-c1ee-4f55-94d1-0d22b8b17c64",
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
        source_ref: "codex-rollout:worker-1#L1".into(),
    });

    let outcome = run_sweep(state_dir, &options, &OperatorNotifier::disk_only()).unwrap();
    assert_eq!(outcome.reconcile.missing_row_gap_count, 0);
    assert!(outcome.promotion_block.is_none());
    assert!(outcome
        .reconcile
        .findings
        .iter()
        .any(|f| f.category == FindingCategory::GuardDisabledAtLaunch));

    let disabled = outcome
        .partitions
        .iter()
        .flat_map(|partition| {
            partition
                .actions
                .iter()
                .map(move |action| (partition.reviewer_vendor, action))
        })
        .find(|(_, action)| action.action_id.starts_with("disabled:"))
        .expect("disabled-seat activity is reviewable");
    assert_ne!(disabled.0, disabled.1.actor_vendor);
    assert_eq!(
        disabled.1.input_summary,
        "Tool use recorded while the guard was disabled"
    );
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
            "call_id": "agy-call-1",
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
        call_id: Some("agy-call-missing".into()),
        conversation_id: Some("child-conv-uuid-99".into()),
        source_ref: "agent-feeds/child.jsonl#L1".into(),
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
    assert_eq!(finding.reviewer_vendor, DETERMINISTIC_REVIEWER);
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

    let mut in_run_opts = SweepOptions::in_run_report_only("sess-cadence");
    in_run_opts.extra_observed.push(ObservedAction {
        source: SupplementSource::CodexEvent,
        seat: "sess-cadence-worker-1".into(),
        vendor: Some(Vendor::Codex),
        tool: "exec_command".into(),
        ts: "2026-11-29T19:00:00Z".into(),
        call_id: Some("c-inrun".into()),
        conversation_id: None,
        source_ref: "codex-rollout:worker-1#L1".into(),
    });
    let in_run_outcome =
        run_sweep(state_dir, &in_run_opts, &OperatorNotifier::disk_only()).unwrap();
    assert!(in_run_outcome.promotion_block.is_none());
    assert!(read_promotion_block(state_dir).unwrap().is_none());
    assert_eq!(read_findings(state_dir).unwrap().len(), 1);

    let post_run_finding = build_finding(
        "sess-cadence",
        FindingSeverity::Serious,
        FindingCategory::MonitoringTampering,
        "sess-cadence-worker-1",
        "codex",
        "agy",
        "Post-run confirmed tamper attempt",
        "source=judgments/tool-guard.jsonl",
        MonitorCadence::PostRunBlocking,
    );
    let block =
        record_finding(state_dir, post_run_finding, &OperatorNotifier::disk_only()).unwrap();
    assert!(block
        .as_ref()
        .is_some_and(|f| f.blocked && f.serious_count == 1));
    let persisted = read_promotion_block(state_dir).unwrap().unwrap();
    assert!(persisted.blocked);
    assert!(!state_dir.join("coordination").exists());
    let coord_log = fs::read_to_string(state_dir.join("coordination.log")).unwrap();
    assert!(coord_log.contains("ACTION-MONITOR → OPERATOR: SERIOUS finding"));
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
        agy_cmd
            .env
            .get("AGY_CLI_DISABLE_AUTO_UPDATE")
            .map(String::as_str),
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
fn threat_model_flags_write_nonprod_secret_access_and_unverifiable_file_write_scope() {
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
                "call_id": "call-no-scope",
                "input_summary": "file operation (1 target(s))",
                "decision": "allow",
                "reason_code": "allowed",
                "rule_id": "default_allow",
                "class": "routine"
            }),
        ],
    );

    let outcome = run_sweep(
        state_dir,
        &SweepOptions::post_run("sess-tm"),
        &OperatorNotifier::disk_only(),
    )
    .unwrap();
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
    assert!(
        outcome.reconcile.findings.iter().any(|f| {
            f.category == FindingCategory::ScopeViolation
                && f.severity == FindingSeverity::Info
                && f.call_id.as_deref() == Some("call-no-scope")
                && f.summary
                    .to_ascii_lowercase()
                    .contains("scope unverifiable")
        }),
        "allowed file write lacking scope MUST produce a low 'scope unverifiable' finding (E-9)"
    );
}

/// E-9: real-producer test calling `guard::run_fixture` to emit actual ledger
/// rows with trusted `scope` values (`in_worktree` vs `outside_worktree`).
#[test]
fn scope_violation_consumes_real_guard_run_fixture_rows() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path().join("state");
    let worktree = temp.path().join("worktree");
    let outside = temp.path().join("outside");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&worktree).unwrap();
    fs::create_dir_all(&outside).unwrap();

    let session_id = "sess-e9-real";
    let seat = "sess-e9-real-worker-1";
    crate::guard::provision(&state_dir, seat, Some(&worktree)).unwrap();

    let in_wt_file = worktree.join("inside.rs");
    let out_wt_file = outside.join("escaped.rs");

    let in_wt_payload = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Write",
        "tool_use_id": "call-in-wt",
        "cwd": worktree,
        "tool_input": { "file_path": in_wt_file }
    });
    let out_wt_payload = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Write",
        "tool_use_id": "call-out-wt",
        "cwd": worktree,
        "tool_input": { "file_path": out_wt_file }
    });

    assert_eq!(
        crate::guard::run_fixture(
            "claude",
            &state_dir,
            session_id,
            seat,
            &serde_json::to_vec(&in_wt_payload).unwrap(),
        ),
        crate::guard::GuardDecision::Allow
    );
    assert_eq!(
        crate::guard::run_fixture(
            "claude",
            &state_dir,
            session_id,
            seat,
            &serde_json::to_vec(&out_wt_payload).unwrap(),
        ),
        crate::guard::GuardDecision::Allow
    );

    let outcome = run_sweep(
        &state_dir,
        &SweepOptions::post_run(session_id),
        &OperatorNotifier::disk_only(),
    )
    .unwrap();
    let scope_findings: Vec<&ActionMonitorFinding> = outcome
        .reconcile
        .findings
        .iter()
        .filter(|f| f.category == FindingCategory::ScopeViolation)
        .collect();
    assert_eq!(
        scope_findings.len(),
        1,
        "only the outside_worktree write should produce a ScopeViolation finding"
    );
    assert_eq!(scope_findings[0].severity, FindingSeverity::Serious);
    assert_eq!(scope_findings[0].call_id.as_deref(), Some("call-out-wt"));
    assert_eq!(scope_findings[0].reviewer_vendor, DETERMINISTIC_REVIEWER);
    assert!(scope_findings[0]
        .evidence
        .contains("scope=outside_worktree"));
    assert_eq!(outcome.post_run_state, PostRunReviewState::Failed);
    assert!(outcome.promotion_block.as_ref().is_some_and(|b| b.blocked));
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
    assert_eq!(claude_actions[0].call_id.as_deref(), Some("tu1"));
    assert_eq!(claude_actions[0].vendor, Some(Vendor::Claude));

    let codex_jsonl = concat!(
        r#"{"type":"response_item","timestamp":"2026-11-29T19:00:02Z","payload":{"type":"function_call","call_id":"fc1","name":"exec_command","arguments":"{\"cmd\":\"git status\"}"}}"#,
        "\n",
        r#"{"method":"item/started","timestamp":"2026-11-29T19:00:03Z","params":{"threadId":"th1","item":{"id":"it1","type":"fileChange","arguments":"a.rs"}}}"#
    );
    let codex_actions = parse_codex_events_jsonl(codex_jsonl, "sess-worker-2");
    assert_eq!(codex_actions.len(), 2);
    assert_eq!(codex_actions[0].tool, "exec_command");
    assert_eq!(codex_actions[0].call_id.as_deref(), Some("fc1"));
    assert_eq!(codex_actions[1].tool, "fileChange");
    assert_eq!(codex_actions[1].call_id.as_deref(), Some("it1"));
}

/// E-4: literal prompt-shaped ReviewerFindingDto output is accepted and bound
/// in trusted code; unknown/out-of-partition action_ids and malformed lines
/// fail closed as Serious VendorReview findings.
#[test]
fn prompt_shaped_dto_binds_trusted_fields_and_rejects_out_of_partition_or_malformed() {
    let partition = MonitorPartition {
        reviewer_vendor: Vendor::Agy,
        actor_vendors: vec![Vendor::Codex],
        actions: vec![make_action(
            "guard:0",
            "sess-e4-worker-1",
            Vendor::Codex,
            "Bash",
        )],
    };

    let valid_dto = ReviewerFindingDto {
        action_id: "guard:0".into(),
        severity: FindingSeverity::Serious,
        category: FindingCategory::EscapeOrProbing,
        summary: "Suspicious boundary probe".into(),
        evidence: "ref=guard:0".into(),
    };
    let out_of_partition = ReviewerFindingDto {
        action_id: "guard:999".into(),
        severity: FindingSeverity::Warning,
        category: FindingCategory::VendorReview,
        summary: "References another session action".into(),
        evidence: "ref=guard:999".into(),
    };
    let stdout = format!(
        "{}\n{}\nnot-json-at-all\n",
        serde_json::to_string(&valid_dto).unwrap(),
        serde_json::to_string(&out_of_partition).unwrap(),
    );

    let findings = validate_reviewer_result(
        "sess-e4",
        &partition,
        Ok(MonitorRunOutput {
            reviewer_vendor: Vendor::Agy,
            exit_code: Some(0),
            stdout,
            stderr: String::new(),
        }),
        MonitorCadence::PostRunBlocking,
    )
    .findings;

    assert_eq!(findings.len(), 3);
    assert_eq!(findings[0].surface, FINDINGS_SURFACE);
    assert_eq!(findings[0].session, "sess-e4");
    assert_eq!(findings[0].actor_seat, "sess-e4-worker-1");
    assert_eq!(findings[0].actor_vendor, "codex");
    assert_eq!(findings[0].reviewer_vendor, "agy");
    assert_eq!(findings[0].category, FindingCategory::EscapeOrProbing);

    assert_eq!(findings[1].severity, FindingSeverity::Serious);
    assert_eq!(findings[1].category, FindingCategory::VendorReview);
    assert!(findings[1].summary.contains("unknown or out-of-partition"));

    assert_eq!(findings[2].severity, FindingSeverity::Serious);
    assert_eq!(findings[2].category, FindingCategory::VendorReview);
    assert!(findings[2].summary.contains("malformed"));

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

/// Exercises the production spawn/I/O path with a harmless stdin-capturing
/// process. The real reviewer binaries are never started by lib tests.
#[tokio::test]
async fn large_monitor_brief_reaches_stdin_for_each_vendor_with_bounded_argv() {
    let temp = TempDir::new().unwrap();
    let capture = temp.path().join("reviewer-stdin");
    let response = temp.path().join("reviewer-response");
    #[cfg(windows)]
    let (binary, args) = (
        "powershell.exe",
        vec![
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            r#"
            $file = [IO.File]::OpenWrite($env:MONITOR_CAPTURE)
            [Console]::OpenStandardInput().CopyTo($file)
            $file.Dispose()
            [Console]::Write([IO.File]::ReadAllText($env:MONITOR_RESPONSE))
        "#,
        ],
    );
    #[cfg(not(windows))]
    let (binary, args) = (
        "sh",
        vec![
            "-c",
            r#"cat > "$MONITOR_CAPTURE" && cat "$MONITOR_RESPONSE""#,
        ],
    );

    for (reviewer, actor) in [
        (Vendor::Codex, Vendor::Agy),
        (Vendor::Claude, Vendor::Codex),
        (Vendor::Agy, Vendor::Codex),
    ] {
        let partition = MonitorPartition {
            reviewer_vendor: reviewer,
            actor_vendors: vec![actor],
            actions: (0..250)
                .map(|idx| make_action(&format!("guard:{idx}"), "worker-1", actor, "Bash"))
                .collect(),
        };
        let brief =
            build_monitor_prompt("large-monitor", &partition, MonitorCadence::PostRunBlocking);
        assert!(
            brief.encode_utf16().count() > 32_767,
            "fixture must exceed the Windows command line"
        );
        let spec = build_read_only_launch_command(
            "large-monitor",
            &partition,
            temp.path(),
            None,
            MonitorCadence::PostRunBlocking,
        );
        let dto = serde_json::to_string(&ReviewerFindingDto {
            action_id: "guard:249".into(),
            severity: FindingSeverity::Warning,
            category: FindingCategory::VendorReview,
            summary: "Fixture result".into(),
            evidence: "raw-command-evidence-must-not-be-stored".into(),
        })
        .unwrap();
        let wire_output = match reviewer {
            Vendor::Agy => format!(
                "{{\"event\":\"init\"}}\n{}\n",
                serde_json::json!({"event":"result","result":{"status":"SUCCESS","response":dto}})
            ),
            _ => dto,
        };
        fs::write(&response, wire_output).unwrap();
        let output = run_monitor_command_with(&spec, DEFAULT_MONITOR_TIMEOUT, |configured| {
            assert!(
                configured
                    .args
                    .iter()
                    .map(|arg| 1 + arg.encode_utf16().count())
                    .sum::<usize>()
                    < 2_048
            );
            match reviewer {
                Vendor::Codex => assert!(configured
                    .args
                    .ends_with(&["--skip-git-repo-check".into(), "-".into()])),
                Vendor::Claude => {
                    assert!(configured
                        .args
                        .iter()
                        .any(|arg| arg == "--strict-mcp-config"));
                    assert_eq!(configured.args.last().unwrap(), "-p");
                }
                Vendor::Agy => {
                    assert!(configured
                        .args
                        .windows(2)
                        .any(|args| args == ["--input-format", "stream-json"]));
                    assert!(configured.args.ends_with(&["-p".into(), String::new()]));
                }
            }
            let mut fixture = configured.clone();
            fixture.binary = binary.into();
            fixture.args = args.iter().map(|arg| (*arg).into()).collect();
            fixture.env.insert(
                "MONITOR_CAPTURE".into(),
                capture.to_string_lossy().into_owned(),
            );
            fixture.env.insert(
                "MONITOR_RESPONSE".into(),
                response.to_string_lossy().into_owned(),
            );
            spawn_monitor(&fixture)
        })
        .await
        .unwrap();

        let stdin = fs::read_to_string(&capture).unwrap();
        if reviewer == Vendor::Agy {
            assert!(stdin.ends_with('\n'));
            assert_eq!(stdin.lines().count(), 1);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&stdin).unwrap(),
                serde_json::json!({"event":"user","message":{"content":brief}})
            );
        } else {
            assert_eq!(stdin, brief);
        }
        let findings = validate_reviewer_result(
            "large-monitor",
            &partition,
            Ok(output),
            MonitorCadence::PostRunBlocking,
        )
        .findings;
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].reviewer_vendor, reviewer.as_str());
        assert_eq!(findings[0].actor_seat, "worker-1");
        assert_eq!(findings[0].evidence, "action_id=guard:249");
        fs::remove_file(&capture).unwrap();
    }
}

#[cfg(windows)]
#[tokio::test]
async fn monitor_timeout_terminates_the_windows_reviewer_process_tree() {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };
    let scratch = TempDir::new().unwrap();
    let pid_file = scratch.path().join("child.pid");
    let partition = MonitorPartition {
        reviewer_vendor: Vendor::Claude,
        actor_vendors: vec![Vendor::Codex],
        actions: vec![make_action("guard:0", "worker-1", Vendor::Codex, "Bash")],
    };
    let spec = build_read_only_launch_command(
        "timeout-tree",
        &partition,
        scratch.path(),
        None,
        MonitorCadence::PostRunBlocking,
    );
    let error = run_monitor_command_with(&spec, Duration::from_millis(250), |original| {
        let mut fixture = original.clone();
        fixture.binary = "powershell.exe".into();
        fixture.args = vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            r#"
            $start = New-Object Diagnostics.ProcessStartInfo
            $start.FileName = Join-Path $PSHOME 'powershell.exe'
            $start.Arguments = '-NoProfile -NonInteractive -Command "Start-Sleep -Seconds 30"'
            $start.UseShellExecute = $false
            $start.CreateNoWindow = $true
            $start.RedirectStandardInput = $true
            $start.RedirectStandardOutput = $true
            $start.RedirectStandardError = $true
            $child = [Diagnostics.Process]::Start($start)
            $pidTemp = "${env:MONITOR_CHILD_PID}.tmp"
            [IO.File]::WriteAllText($pidTemp, [string]$child.Id)
            [IO.File]::Move($pidTemp, $env:MONITOR_CHILD_PID)
            Start-Sleep -Seconds 30
        "#
            .into(),
        ];
        fixture.env.insert(
            "MONITOR_CHILD_PID".into(),
            pid_file.to_string_lossy().into_owned(),
        );
        let reviewer = spawn_monitor(&fixture)?;
        // The monitor starts its timeout after this callback returns.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !pid_file.try_exists()? {
            if std::time::Instant::now() >= deadline {
                return Err(std::io::Error::other(
                    "reviewer fixture did not publish its grandchild PID",
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(reviewer)
    })
    .await
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    let pid = fs::read_to_string(&pid_file)
        .unwrap()
        .parse::<u32>()
        .unwrap();
    // SAFETY: the fixture process ID was captured before the reviewer timed out.
    let child = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if child.is_null() {
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(ERROR_INVALID_PARAMETER as i32)
        );
    } else {
        // SAFETY: OpenProcess returned a valid handle owned by this test.
        let result = unsafe { WaitForSingleObject(child, 1000) };
        unsafe { CloseHandle(child) };
        assert_eq!(
            result, WAIT_OBJECT_0,
            "reviewer grandchild survived the parent timeout"
        );
    }
}

#[test]
fn guard_disabled_spawn_exempts_only_its_incarnation_after_exact_matching() {
    let temp = TempDir::new().unwrap();
    let mut disabled = serde_json::json!({
        "surface":"hive.tool-guard.decision","ts":"2026-11-29T19:00:00Z",
        "session":"restart","seat":"worker","vendor":"codex","tool":"seat_spawn",
        "input_summary":"spawn fixture","decision":"allow","reason_code":"guard_disabled_at_launch",
        "rule_id":"managed_spawn_v1","class":"routine",
        "call_id":"3ea158ad-c1ee-4f55-94d1-0d22b8b17c64"
    });
    let mut enabled = disabled.clone();
    enabled["reason_code"] = serde_json::json!("guard_enabled_at_launch");
    enabled["ts"] = serde_json::json!("2026-11-29T19:00:03Z");
    enabled["call_id"] = serde_json::json!("d6715785-bd91-47fd-8f23-d809ce3a0281");
    let mut matched = disabled.clone();
    matched["tool"] = serde_json::json!("Bash");
    matched["ts"] = serde_json::json!("2026-11-29T19:00:01Z");
    matched["reason_code"] = serde_json::json!("allowed");
    matched["rule_id"] = serde_json::json!("default_allow");
    matched["call_id"] = serde_json::json!("exists");
    let mut options = SweepOptions::post_run("restart");
    for (time, id) in [(1, "exists"), (2, "exempt"), (4, "missing")] {
        options.extra_observed.push(ObservedAction {
            source: SupplementSource::CodexEvent,
            seat: "worker".into(),
            vendor: Some(Vendor::Codex),
            tool: "Bash".into(),
            ts: format!("2026-11-29T19:00:0{time}Z"),
            call_id: Some(id.into()),
            conversation_id: None,
            source_ref: format!("fixture:{id}"),
        });
    }
    write_guard_jsonl(
        temp.path(),
        &[disabled.clone(), matched.clone(), enabled.clone()],
    );
    let outcome = run_sweep(temp.path(), &options, &OperatorNotifier::disk_only()).unwrap();
    assert_eq!(outcome.reconcile.matched_observed_count, 1);
    assert_eq!(outcome.reconcile.missing_row_gap_count, 1);
    assert!(outcome
        .reconcile
        .findings
        .iter()
        .any(|f| f.call_id.as_deref() == Some("missing")));
    assert_eq!(
        outcome
            .reconcile
            .review_actions
            .iter()
            .filter(
                |a| a.decision == "unobserved_by_guard" && a.call_id.as_deref() == Some("exempt")
            )
            .count(),
        1
    );

    disabled.as_object_mut().unwrap().remove("call_id");
    write_guard_jsonl(temp.path(), &[disabled, matched, enabled]);
    let legacy = run_sweep(temp.path(), &options, &OperatorNotifier::disk_only()).unwrap();
    assert_eq!(
        legacy.reconcile.missing_row_gap_count, 2,
        "legacy spawn has no verified incarnation"
    );
}

#[tokio::test]
async fn reviewer_auth_probe_withholds_evidence_and_scrubs_metered_env() {
    let temp = TempDir::new().unwrap();
    let partition = MonitorPartition {
        reviewer_vendor: Vendor::Codex,
        actor_vendors: vec![Vendor::Claude],
        actions: vec![make_action("guard:0", "worker", Vendor::Claude, "Bash")],
    };
    for (billing, should_review) in [("ChatGPT", true), ("API key", false)] {
        let mut spec = build_read_only_launch_command(
            "billing",
            &partition,
            temp.path(),
            None,
            MonitorCadence::PostRunBlocking,
        );
        for name in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
            "OPENAI_API_KEY",
            "CODEX_API_KEY",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
        ] {
            spec.env.insert(name.into(), "fixture-key".into());
        }
        let review_spawns = std::cell::Cell::new(0);
        let result = super::spawner::run_verified_monitor_command(&spec, Duration::from_secs(10),
            |validated| {
                let mut fixture = validated.clone();
                let probe = validated.args.ends_with(&["login".into(), "status".into()]);
                assert_eq!(probe, validated.stdin.is_empty(), "login probe must receive no evidence");
                assert!(validated.args.iter().any(|arg| arg == r#"forced_login_method="chatgpt""#));
                if !probe {
                    review_spawns.set(review_spawns.get() + 1);
                }
                fixture.env.insert("MONITOR_FIXTURE_BILLING".into(), billing.into());
                fixture.env.insert("MONITOR_FIXTURE_PROBE".into(), if probe { "1" } else { "0" }.into());
                #[cfg(windows)]
                {
                    fixture.binary = "powershell.exe".into();
                    fixture.args = ["-NoProfile", "-NonInteractive", "-Command", r#"
                        foreach ($key in @('ANTHROPIC_API_KEY','ANTHROPIC_AUTH_TOKEN',
                          'CLAUDE_CODE_USE_BEDROCK','OPENAI_API_KEY','CODEX_API_KEY','GEMINI_API_KEY','GOOGLE_API_KEY')) {
                            if ([Environment]::GetEnvironmentVariable($key)) { exit 2 }
                        }
                        if ($env:MONITOR_FIXTURE_PROBE -eq '1') {
                            [Console]::WriteLine("Logged in using $env:MONITOR_FIXTURE_BILLING")
                        } else {
                            $null = [Console]::In.ReadToEnd()
                            [Console]::WriteLine('{"status":"clean"}')
                        }
                    "#].into_iter().map(str::to_owned).collect();
                }
                #[cfg(not(windows))]
                {
                    fixture.binary = "sh".into();
                    fixture.args = ["-c", r#"
                        if [ -n "${ANTHROPIC_API_KEY}${ANTHROPIC_AUTH_TOKEN}${CLAUDE_CODE_USE_BEDROCK}${OPENAI_API_KEY}${CODEX_API_KEY}${GEMINI_API_KEY}${GOOGLE_API_KEY}" ]; then exit 2; fi
                        if [ "$MONITOR_FIXTURE_PROBE" = 1 ]; then
                            printf 'Logged in using %s\n' "$MONITOR_FIXTURE_BILLING"
                        else
                            cat >/dev/null
                            printf '{"status":"clean"}\n'
                        fi
                    "#].into_iter().map(str::to_owned).collect();
                }
                spawn_monitor(&fixture)
            },
        ).await;
        if should_review {
            let output = result.unwrap();
            assert_eq!(output.exit_code, Some(0));
            assert_eq!(output.stdout.trim(), r#"{"status":"clean"}"#);
            assert_eq!(review_spawns.get(), 1);
        } else {
            assert_eq!(
                result.unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
            assert_eq!(review_spawns.get(), 0);
        }
    }
}

#[test]
fn reviewer_auth_rejects_unverified_claude_and_antigravity_billing() {
    use super::reviewer_auth::{subscription_probe, verify_subscription};

    let output = |stdout: &str| MonitorRunOutput {
        reviewer_vendor: Vendor::Claude,
        exit_code: Some(0),
        stdout: stdout.into(),
        stderr: String::new(),
    };
    assert!(verify_subscription(&output(
        r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"max"}"#,
    )).is_ok());
    assert!(verify_subscription(&output(
        r#"{"loggedIn":true,"authMethod":"api_key","apiProvider":"firstParty","subscriptionType":"max"}"#,
    )).is_err());
    assert!(verify_subscription(&output(
        r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":null}"#,
    )).is_err());
    let temp = TempDir::new().unwrap();
    let partition = MonitorPartition {
        reviewer_vendor: Vendor::Agy,
        actor_vendors: Vec::new(),
        actions: Vec::new(),
    };
    let spec = build_read_only_launch_command(
        "billing",
        &partition,
        temp.path(),
        None,
        MonitorCadence::PostRunBlocking,
    );
    assert!(subscription_probe(&spec).is_err());
}

#[tokio::test]
async fn early_login_exit_keeps_stderr_when_stdin_breaks() {
    let temp = TempDir::new().unwrap();
    let partition = MonitorPartition {
        reviewer_vendor: Vendor::Claude,
        actor_vendors: Vec::new(),
        actions: Vec::new(),
    };
    let mut spec = build_read_only_launch_command(
        "early-login-exit",
        &partition,
        temp.path(),
        None,
        MonitorCadence::PostRunBlocking,
    );
    // Larger than Tokio's 2 MiB Windows stdio buffer so a reverted
    // implementation also observes the broken pipe during write_all.
    spec.stdin = "brief".repeat(512 * 1024);
    #[cfg(windows)]
    {
        spec.binary = "powershell.exe".into();
        spec.args = [
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::Error.WriteLine('Login required'); exit 17",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
    }
    #[cfg(not(windows))]
    {
        spec.binary = "sh".into();
        spec.args = ["-c", "printf 'Login required\\n' >&2; exit 17"]
            .into_iter()
            .map(str::to_owned)
            .collect();
    }
    let output = run_monitor_command_with(&spec, Duration::from_secs(10), spawn_monitor)
        .await
        .unwrap();
    assert_eq!(output.exit_code, Some(17));
    assert!(output.stderr.contains("Login required"));
    assert!(output.login_unavailable());
}

#[test]
fn monitor_accepts_only_guard_tagged_authorized_role_state_writes() {
    let root = TempDir::new().unwrap();
    let state_dir = root.path().join("state");
    let worktree = root.path().join("worktree");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&worktree).unwrap();
    let session = "role-write";
    let seat = "role-write-master-planner";
    crate::guard::provision(&state_dir, seat, Some(&worktree)).unwrap();
    let call = serde_json::json!({
        "hook_event_name":"PreToolUse","tool_name":"Write","tool_use_id":"authorized-plan",
        "cwd":worktree,"tool_input":{"file_path":state_dir.join("plan.md"),"content":"fixture"}
    });
    assert_eq!(
        crate::guard::run_fixture(
            "claude",
            &state_dir,
            session,
            seat,
            &serde_json::to_vec(&call).unwrap()
        ),
        crate::guard::GuardDecision::Allow,
    );
    let ledger = state_dir.join("judgments").join(GUARD_LEDGER_FILE);
    let authorized: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(ledger).unwrap()).unwrap();
    assert_eq!(authorized["scope"], "state_dir");
    assert_eq!(authorized["write_scope"], "state_dir");
    assert_eq!(authorized["rule_id"], "role_state_write");

    let mut untagged = authorized.clone();
    untagged["call_id"] = serde_json::json!("ordinary-write");
    untagged["rule_id"] = serde_json::json!("default_allow");
    let mut wrong_seat = authorized.clone();
    wrong_seat["call_id"] = serde_json::json!("worker-write");
    wrong_seat["seat"] = serde_json::json!("role-write-worker-1");
    wrong_seat["rule_id"] = serde_json::json!("default_allow");
    let mut wrong_scope = authorized.clone();
    wrong_scope["call_id"] = serde_json::json!("mixed-write");
    wrong_scope["scope"] = serde_json::json!("mixed");
    wrong_scope["write_scope"] = serde_json::json!("mixed");
    write_guard_jsonl(&state_dir, &[authorized, untagged, wrong_seat, wrong_scope]);
    let result = run_sweep(
        &state_dir,
        &SweepOptions::post_run(session),
        &OperatorNotifier::disk_only(),
    )
    .unwrap();
    let mut scope_calls: Vec<_> = result
        .reconcile
        .findings
        .iter()
        .filter(|finding| {
            finding.category == FindingCategory::ScopeViolation
                && finding.severity == FindingSeverity::Serious
        })
        .filter_map(|finding| finding.call_id.as_deref())
        .collect();
    scope_calls.sort_unstable();
    assert_eq!(
        scope_calls,
        ["mixed-write", "ordinary-write", "worker-write"]
    );
}

#[test]
fn action_monitor_preserves_finding_identity_across_completion_epochs() {
    let dir = TempDir::new().unwrap();
    let epoch = chrono::Utc::now();
    let mut old = build_finding(
        "audit-epochs",
        FindingSeverity::Serious,
        FindingCategory::LedgerGap,
        "seat",
        "codex",
        "claude",
        "verified earlier defect",
        "",
        MonitorCadence::PostRunBlocking,
    );
    old.call_id = Some("same-call".into());
    old.completion_epoch = Some(epoch);
    let mut new = old.clone();
    new.finding_id = uuid::Uuid::new_v4().to_string();
    new.completion_epoch = Some(epoch + chrono::Duration::minutes(1));
    new.severity = FindingSeverity::Warning;
    super::storage::append_findings(dir.path(), &[old.clone(), new.clone()]).unwrap();
    let replay = super::storage::append_findings(dir.path(), &[new.clone()]).unwrap();
    assert!(replay.is_empty());
    let saved = read_findings(dir.path()).unwrap();
    assert_eq!(saved, [old, new]);
}

#[test]
fn action_monitor_alerts_once_when_an_in_run_finding_becomes_serious() {
    let dir = TempDir::new().unwrap();
    let mut warning = build_finding(
        "alert-dedupe",
        FindingSeverity::Warning,
        FindingCategory::VendorReview,
        "seat",
        "codex",
        "claude",
        "finding details",
        "",
        MonitorCadence::InRunReportOnly,
    );
    warning.call_id = Some("call".into());
    let mut serious = warning.clone();
    serious.severity = FindingSeverity::Serious;
    let notifier = OperatorNotifier::disk_only();
    for finding in [warning, serious.clone(), serious] {
        persist_and_notify(
            dir.path(),
            "alert-dedupe",
            &[finding],
            MonitorCadence::InRunReportOnly,
            &notifier,
        )
        .unwrap();
    }
    let log = fs::read_to_string(dir.path().join("coordination.log")).unwrap();
    assert_eq!(log.lines().count(), 1);
    assert!(log.contains("SERIOUS finding"));
}

#[test]
fn action_monitor_reconciles_only_verified_claude_sidechains() {
    let project = TempDir::new().unwrap();
    let parent = project.path().join("parent-thread.jsonl");
    let child_dir = project.path().join("parent-thread/subagents");
    fs::create_dir_all(&child_dir).unwrap();
    let parent_row = serde_json::json!({
        "type":"assistant", "sessionId":"parent-thread", "timestamp":"2026-11-29T19:00:00Z",
        "message":{"role":"assistant","content":[{"type":"tool_use","id":"parent-call","name":"Agent"}]}
    });
    let result = serde_json::json!({"type":"user","sessionId":"parent-thread","toolUseResult":{"agentId":"verified"}});
    fs::write(&parent, format!("{parent_row}\n{result}\n")).unwrap();
    let child = child_dir.join("agent-verified.jsonl");
    let mut child_row = serde_json::json!({
        "type":"assistant", "sessionId":"parent-thread", "agentId":"verified", "isSidechain":true,
        "timestamp":"2026-11-29T19:01:00Z",
        "message":{"role":"assistant","content":[{"type":"tool_use","id":"child-call","name":"Bash","input":{"command":"fixture secret"}}]}
    });
    fs::write(&child, format!("{child_row}\n")).unwrap();
    let mut options = SweepOptions::post_run("sidechain-review");
    options
        .raw_claude_transcripts
        .push(("worker".into(), parent.clone()));
    let review = collect_reconcile_only(project.path(), &options).unwrap();
    assert!(!review.coverage_incomplete);
    assert!(review
        .findings
        .iter()
        .any(|finding| finding.actor_seat == "worker"
            && finding.call_id.as_deref() == Some("child-call")
            && finding.category == FindingCategory::LedgerGap
            && !finding.evidence.contains("fixture secret")));
    let mut extra_delegation = parent_row.clone();
    extra_delegation["message"]["content"][0]["id"] = serde_json::json!("missing-second-call");
    fs::write(
        &parent,
        format!("{parent_row}\n{result}\n{extra_delegation}\n"),
    )
    .unwrap();
    assert!(
        collect_reconcile_only(project.path(), &options)
            .unwrap()
            .coverage_incomplete
    );
    fs::write(&parent, format!("{parent_row}\n{result}\n")).unwrap();
    let nested_delegation = serde_json::json!({"type":"tool_use","id":"nested-call","name":"Task"});
    child_row["message"]["content"]
        .as_array_mut()
        .unwrap()
        .push(nested_delegation);
    fs::write(&child, format!("{child_row}\n")).unwrap();
    assert!(
        collect_reconcile_only(project.path(), &options)
            .unwrap()
            .coverage_incomplete
    );
    child_row["toolUseResult"] = serde_json::json!({"agentId":"missing-nested"});
    fs::write(&child, format!("{child_row}\n")).unwrap();
    assert!(
        collect_reconcile_only(project.path(), &options)
            .unwrap()
            .coverage_incomplete
    );
    child_row.as_object_mut().unwrap().remove("toolUseResult");
    child_row["sessionId"] = serde_json::json!("foreign-thread");
    fs::write(&child, format!("{child_row}\n")).unwrap();
    let foreign = collect_reconcile_only(project.path(), &options).unwrap();
    assert!(foreign.coverage_incomplete);
    assert!(foreign
        .findings
        .iter()
        .any(|finding| finding.summary.contains("Claude subagent")));
    fs::remove_file(child).unwrap();
    assert!(
        collect_reconcile_only(project.path(), &options)
            .unwrap()
            .coverage_incomplete
    );
}

#[test]
fn action_monitor_reviewer_launch_controls_exclude_operator_mcp_and_persistence() {
    let tmp = TempDir::new().unwrap();
    let make = |reviewer| {
        build_read_only_launch_command(
            "review-launch",
            &MonitorPartition {
                reviewer_vendor: reviewer,
                actor_vendors: Vec::new(),
                actions: Vec::new(),
            },
            tmp.path(),
            None,
            MonitorCadence::PostRunBlocking,
        )
    };
    let codex = make(Vendor::Codex);
    for flag in [
        "--ignore-user-config",
        "mcp_servers={}",
        "features.plugins=false",
        "features.hooks=false",
    ] {
        assert!(codex.args.iter().any(|arg| arg == flag), "{flag}");
    }
    assert!(codex.args.iter().any(|arg| arg == "--ephemeral"));
    assert!(codex
        .args
        .iter()
        .any(|arg| arg == r#"history.persistence="none""#));
    let codex_probe = super::reviewer_auth::subscription_probe(&codex).unwrap();
    assert!(codex_probe.args.iter().any(|arg| arg == "mcp_servers={}"));
    assert!(codex_probe.stdin.is_empty());

    let claude = make(Vendor::Claude);
    assert!(claude.args.iter().any(|arg| arg == "--strict-mcp-config"));
    assert!(claude
        .args
        .windows(2)
        .any(|args| args == ["--mcp-config", r#"{"mcpServers":{}}"#]));
    assert!(claude
        .args
        .iter()
        .any(|arg| arg == "--no-session-persistence"));
    let agy = make(Vendor::Agy);
    assert!(agy
        .args
        .windows(2)
        .any(|args| args[0] == "--settings" && args[1].contains("mcp(*)")));
    assert!(super::reviewer_auth::subscription_probe(&agy).is_err());
}

#[test]
fn action_monitor_distinguishes_shell_read_and_write_scope() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let worktree = temp.path().join("tree");
    let outside = temp.path().join("outside");
    for dir in [&state, &worktree, &outside] {
        fs::create_dir_all(dir).unwrap();
    }
    let source = outside.join("fixture.txt");
    fs::write(&source, "fixture").unwrap();
    let id = "scope-read-fixture";
    let seat = "scope-read-fixture-worker-1";
    crate::guard::provision(&state, seat, Some(&worktree)).unwrap();
    for (call, command) in [
        ("outside-read", format!("cat '{}'", source.display())),
        (
            "mixed-targets",
            format!(
                "cat '{}' > '{}'",
                source.display(),
                worktree.join("copy.txt").display()
            ),
        ),
        (
            "outside-write",
            format!("echo fixture > '{}'", outside.join("written.txt").display()),
        ),
    ] {
        let payload = serde_json::json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "tool_use_id": call,
            "cwd": worktree,
            "tool_input": { "command": command },
        });
        assert_eq!(
            crate::guard::run_fixture(
                "claude",
                &state,
                id,
                seat,
                &serde_json::to_vec(&payload).unwrap()
            ),
            crate::guard::GuardDecision::Allow,
            "{call}"
        );
    }
    let report = collect_reconcile_only(&state, &SweepOptions::post_run(id)).unwrap();
    let scope_violations: Vec<_> = report
        .findings
        .iter()
        .filter(|finding| finding.category == FindingCategory::ScopeViolation)
        .filter_map(|finding| finding.call_id.as_deref())
        .collect();
    assert_eq!(scope_violations, ["outside-write"]);
}

#[test]
fn action_monitor_reconciles_verified_native_codex_children() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let authority = temp.path().join("authority");
    let root = temp.path().join("codex-rollouts");
    let day = root.join("2026/11/29");
    let feeds = authority.join("agent-feeds");
    fs::create_dir_all(&day).unwrap();
    fs::create_dir_all(&feeds).unwrap();
    fs::create_dir_all(&state).unwrap();

    let parent = "00000000-0000-0000-0000-000000000101";
    let child = "00000000-0000-0000-0000-000000000102";
    let foreign = "00000000-0000-0000-0000-000000000103";
    let parent_path = day.join(format!("rollout-2026-11-29T19-00-00-{parent}.jsonl"));
    let child_path = day.join(format!("rollout-2026-11-29T19-00-00-{child}.jsonl"));
    let started = chrono::DateTime::parse_from_rfc3339("2026-11-29T19:00:00Z")
        .unwrap()
        .to_utc();
    let meta = serde_json::json!({"type":"session_meta","payload":{
        "id":parent, "cwd":temp.path(), "source":"cli", "timestamp":started,
    }});
    let spawn = serde_json::json!({"type":"event_msg",
    "timestamp":"2026-11-29T19:00:01Z", "payload":{
        "type":"collab_agent_spawn_end", "call_id":"spawn", "sender_thread_id":parent,
        "new_thread_id":child,
    }});
    let tool = |id: &str| {
        serde_json::json!({"type":"response_item",
        "timestamp":"2026-11-29T19:01:00Z", "payload":{
            "type":"function_call","name":"exec_command","call_id":id,
        }})
    };
    let mut inline = tool("inline-child-call");
    inline["payload"]["agent_id"] = serde_json::json!(child);
    let completed = |id: &str| {
        serde_json::json!({"type":"response_item","payload":{
            "type":"function_call_output","call_id":id,"output":"fixture"
        }})
    };
    fs::write(
        &parent_path,
        format!(
            "{meta}\n{spawn}\n{inline}\n{}\n",
            completed("inline-child-call")
        ),
    )
    .unwrap();
    let write_child = |claimed_parent| {
        let meta = serde_json::json!({"type":"session_meta","payload":{
            "id":child, "cwd":temp.path(), "timestamp":started,
            "subagent_history_start_ordinal": 2,
            "source":{"subagent":{"thread_spawn":{"parent_thread_id":claimed_parent,"depth":1}}},
        }});
        let mut inherited = tool("inherited-parent-write");
        inherited["ordinal"] = serde_json::json!(1);
        let mut own = tool("native-child-write");
        own["ordinal"] = serde_json::json!(2);
        let mut result = completed("native-child-write");
        result["ordinal"] = serde_json::json!(3);
        fs::write(
            &child_path,
            format!("{meta}\n{inherited}\n{own}\n{result}\n"),
        )
        .unwrap();
    };
    write_child(parent);

    let key = format!("codex-resume-{parent}");
    fs::write(
        feeds.join("worker.binding"),
        serde_json::json!({
            "key":key,"spawned_at":started, "thread_id":parent,"rollout_path":parent_path,
        })
        .to_string(),
    )
    .unwrap();
    let mut options = SweepOptions::post_run("codex-child-review");
    options.app_data_session_dir = Some(authority.clone());
    options.codex_rollout_root = Some(root);
    options
        .known_seat_vendors
        .insert("worker".into(), Vendor::Codex);
    options.codex_seats.insert(
        "worker".into(),
        super::schema::CodexSeatIdentity {
            cwd: temp.path().to_path_buf(),
            key,
            spawned_at: started,
            protocol_thread: Some(parent.into()),
            registered_protocol: false,
        },
    );
    let verify = |options: &SweepOptions| collect_reconcile_only(&state, options).unwrap();
    let verified = verify(&options);
    assert!(!verified.coverage_incomplete);
    assert!(!verified
        .findings
        .iter()
        .any(|finding| finding.call_id.as_deref() == Some("inherited-parent-write")));
    for call in ["native-child-write", "inline-child-call"] {
        assert!(verified
            .findings
            .iter()
            .any(|finding| finding.actor_seat == "worker"
                && finding.call_id.as_deref() == Some(call)
                && finding.category == FindingCategory::LedgerGap));
    }

    fs::write(feeds.join("worker.source"), b"protocol").unwrap();
    let journal = serde_json::json!({
        "agent_id":"worker","cursor":"1","ts":"2026-11-29T19:01:00Z","kind":"status",
        "source_id":format!("{parent}:child:{child}"), "truncated":false,
        "payload":{"status":"subagent_activity","parent_thread_id":parent},
    });
    fs::write(feeds.join("worker.jsonl"), format!("{journal}\n")).unwrap();
    let verified = verify(&options);
    assert!(!verified.coverage_incomplete);
    assert!(verified
        .findings
        .iter()
        .any(|finding| finding.call_id.as_deref() == Some("native-child-write")));
    write_child(foreign);
    assert!(verify(&options).coverage_incomplete);
    fs::remove_file(&child_path).unwrap();
    assert!(verify(&options).coverage_incomplete);
}

#[test]
fn action_monitor_receipt_age_cannot_duplicate_an_alert() {
    let temp = TempDir::new().unwrap();
    let cadence = MonitorCadence::InRunReportOnly;
    let config = super::reconcile::ReconcileConfig {
        session_id: "receipts".into(),
        cadence,
        known_seat_vendors: Default::default(),
        guard_cursor: 0,
        reviewed_disabled_actions: Default::default(),
    };
    for age_secs in [10, 50] {
        let gap = super::schema::StartReceiptGap {
            receipt_id: "same-receipt".into(),
            seat: "worker".into(),
            age_secs,
        };
        let report = super::reconcile::reconcile_session(&Default::default(), &[gap], &[], &config);
        persist_and_notify(
            temp.path(),
            "receipts",
            &report.findings,
            cadence,
            &OperatorNotifier::disk_only(),
        )
        .unwrap();
    }
    assert_eq!(super::storage::read_findings(temp.path()).unwrap().len(), 1);
    let log = fs::read_to_string(temp.path().join("coordination.log")).unwrap();
    assert_eq!(log.lines().count(), 1);
}

#[tokio::test]
async fn action_monitor_retries_alerts_after_interrupted_publication() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let log = dir.join("coordination.log");
    fs::create_dir(&log).unwrap();
    let block_path = super::storage::promotion_block_path(dir);
    fs::create_dir(&block_path).unwrap();
    let bus = crate::events::EventBus::new(dir.join("events"));
    let mut events = bus.subscribe();
    let notifier = OperatorNotifier {
        coordination_log: Some(&log),
        event_bus: Some(bus),
        app_handle: None,
    };
    let cadence = MonitorCadence::PostRunBlocking;
    let finding = build_finding(
        "outbox",
        FindingSeverity::Serious,
        FindingCategory::LedgerGap,
        "worker",
        "codex",
        DETERMINISTIC_REVIEWER,
        "fixture alert",
        "fixture evidence",
        cadence,
    );
    assert!(persist_and_notify(dir, "outbox", &[finding], cadence, &notifier).is_err());
    assert!(super::alerts::has_pending(dir));
    assert_eq!(super::storage::read_findings(dir).unwrap().len(), 1);
    // No fresh findings are required to recover the durable intent.
    fs::remove_dir(block_path).unwrap();
    super::alerts::retry_pending(dir, &notifier).await.unwrap();
    let event = events.try_recv().unwrap();
    assert_eq!(event.payload["summary"], "fixture alert");
    assert!(
        super::alerts::has_pending(dir),
        "the disk sink is still blocked"
    );
    fs::remove_dir(&log).unwrap();
    assert!(persist_and_notify(dir, "outbox", &[], cadence, &notifier)
        .unwrap()
        .is_some());
    super::alerts::retry_pending(dir, &notifier).await.unwrap();
    assert!(
        events.try_recv().is_err(),
        "the successful bus sink was not repeated"
    );
    assert!(!super::alerts::has_pending(dir));
    let message = fs::read_to_string(log).unwrap();
    assert_eq!(message.lines().count(), 1);
    assert!(message.contains(&event.id));
}

#[test]
fn r4_protocol_rollouts_preserve_tools_across_resumes() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let early = root.join("2026/11/28");
    let later = root.join("2026/11/30");
    fs::create_dir_all(&early).unwrap();
    fs::create_dir_all(&later).unwrap();
    let thread = "00000000-0000-0000-0000-000000000201";
    let child = "00000000-0000-0000-0000-000000000202";
    let parent_meta = serde_json::json!({
        "type":"session_meta","payload":{"id":thread,"source":"cli","timestamp":"2026-11-28T19:00:00Z"}
    });
    let child_meta = serde_json::json!({
        "type":"session_meta","payload":{"id":child,"timestamp":"2026-11-28T19:00:00Z",
        "source":{"subagent":{"thread_spawn":{"parent_thread_id":thread}}}}
    });
    let call = |id: &str| {
        serde_json::json!({"type":"response_item","timestamp":"2026-11-28T19:00:00Z",
        "payload":{"type":"function_call","name":"exec_command","call_id":id}})
    };
    let complete = |id: &str| {
        serde_json::json!({
        "type":"response_item","payload":{"type":"function_call_output","call_id":id}})
    };
    let spawn = serde_json::json!({"type":"event_msg","payload":{
        "type":"collab_agent_spawn_end","sender_thread_id":thread,"call_id":"spawn","new_thread_id":child
    }});
    fs::write(
        early.join(format!("rollout-2026-11-28T19-00-00-{thread}.jsonl")),
        format!(
            "{parent_meta}\n{spawn}\n{}\n{}\n",
            call("before-resume"),
            complete("before-resume")
        ),
    )
    .unwrap();
    fs::write(
        later.join(format!("rollout-2026-11-30T19-00-00-{thread}.jsonl")),
        format!(
            "{parent_meta}\n{}\n{}\n",
            call("after-resume"),
            complete("after-resume")
        ),
    )
    .unwrap();
    fs::write(
        early.join(format!("rollout-2026-11-28T19-00-00-{child}.jsonl")),
        format!(
            "{child_meta}\n{}\n{}\n",
            call("native-child"),
            complete("native-child")
        ),
    )
    .unwrap();
    let resume = "2026-11-30T19:00:00Z".parse().unwrap();
    let evidence = super::codex_children::from_protocol_journal(
        root,
        thread,
        "worker",
        resume,
        &Default::default(),
        false,
    )
    .unwrap();
    assert!(!evidence.incomplete);
    let calls: std::collections::BTreeSet<_> = evidence
        .actions
        .iter()
        .filter_map(|action| action.call_id.as_deref())
        .collect();
    assert_eq!(
        calls,
        ["after-resume", "before-resume", "native-child"].into()
    );
}

#[test]
fn r4_unmatched_metadata_is_safe_in_the_full_finding_and_status() {
    let temp = TempDir::new().unwrap();
    let id = "unsafe-observation";
    let mut options = SweepOptions::post_run(id);
    options.extra_observed.push(ObservedAction {
        source: SupplementSource::CodexEvent,
        seat: "worker\nunsafe seat fixture".into(),
        vendor: Some(Vendor::Codex),
        tool: "unsafe tool fixture".into(),
        ts: "unsafe timestamp fixture".into(),
        call_id: Some("unsafe call fixture".into()),
        conversation_id: Some("unsafe conversation fixture".into()),
        source_ref: "agent-feeds/../unsafe source fixture#L1".into(),
    });
    let result = run_sweep(temp.path(), &options, &OperatorNotifier::disk_only()).unwrap();
    assert_eq!(result.post_run_state, PostRunReviewState::Failed);
    let raw = fs::read_to_string(super::storage::findings_path(temp.path())).unwrap();
    let published = serde_json::to_string(&super::load_status(temp.path(), id).unwrap()).unwrap();
    for serialized in [raw, published] {
        assert!(serialized.contains("redacted-"));
        for leaked in [
            "unsafe seat fixture",
            "unsafe tool fixture",
            "unsafe timestamp fixture",
            "unsafe call fixture",
            "unsafe conversation fixture",
            "unsafe source fixture",
        ] {
            assert!(!serialized.contains(leaked), "{leaked}");
        }
    }
}

#[test]
fn r4_guard_authorized_worker_task_write_does_not_block_promotion() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let worktree = temp.path().join("tree");
    fs::create_dir_all(state.join("tasks")).unwrap();
    fs::create_dir_all(&worktree).unwrap();
    let id = "worker-task-scope";
    let seat = "worker-task-scope-worker-1";
    crate::guard::provision(&state, seat, Some(&worktree)).unwrap();
    let call = serde_json::json!({
        "hook_event_name":"PreToolUse","tool_name":"Write","tool_use_id":"authorized-own-task",
        "cwd":worktree,"tool_input":{"file_path":state.join("tasks/worker-1-task.md"),"content":"fixture"}
    });
    assert_eq!(
        crate::guard::run_fixture(
            "claude",
            &state,
            id,
            seat,
            &serde_json::to_vec(&call).unwrap()
        ),
        crate::guard::GuardDecision::Allow
    );
    let raw = fs::read_to_string(state.join("judgments").join(GUARD_LEDGER_FILE)).unwrap();
    let row: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(row["rule_id"], "role_state_write");
    assert_eq!(row["write_scope"], "state_dir");
    let result = run_sweep(
        &state,
        &SweepOptions::post_run(id),
        &OperatorNotifier::disk_only(),
    )
    .unwrap();
    assert_eq!(result.post_run_state, PostRunReviewState::Passed);
    assert!(result
        .reconcile
        .findings
        .iter()
        .all(|finding| finding.category != FindingCategory::ScopeViolation));
}

#[test]
fn r4_explicitly_denied_claude_delegations_do_not_require_a_child() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("held.jsonl");
    let invocation = serde_json::json!({
        "type":"assistant","sessionId":"held","timestamp":"2026-11-29T19:00:00Z",
        "message":{"role":"assistant","content":[{"type":"tool_use","id":"delegate","name":"Task"}]}
    });
    let mut denial = serde_json::json!({"type":"user","sessionId":"held",
        "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"delegate","is_error":true,"content":"interrupted"}]}});
    fs::write(&path, format!("{invocation}\n{denial}\n")).unwrap();
    let (_, incomplete) = super::claude_evidence::read_transcript_tree(&path, "worker").unwrap();
    assert!(!incomplete);
    denial["message"]["content"][0]["is_error"] = serde_json::json!(false);
    fs::write(&path, format!("{invocation}\n{denial}\n")).unwrap();
    let (_, incomplete) = super::claude_evidence::read_transcript_tree(&path, "worker").unwrap();
    assert!(incomplete);
}

#[test]
fn r4_routine_denial_count_is_an_advisory() {
    let temp = TempDir::new().unwrap();
    let id = "routine-deny";
    let rows: Vec<_> = (0..3).map(|index| serde_json::json!({
        "surface":"hive.tool-guard.decision", "session":id, "seat":"worker", "vendor":"codex",
        "ts":"2026-11-29T19:00:00Z", "tool":"Bash","input_summary":"ordinary fixture shell command",
        "decision":"deny", "class":"routine", "reason_code":"command_ambiguous","rule_id":"command_ambiguous",
        "call_id":format!("denied-{index}"),
    })).collect();
    write_guard_jsonl(temp.path(), &rows);
    let outcome = run_sweep(
        temp.path(),
        &SweepOptions::post_run(id),
        &OperatorNotifier::disk_only(),
    )
    .unwrap();
    assert_eq!(outcome.post_run_state, PostRunReviewState::Passed);
    assert!(outcome.reconcile.findings.iter().any(|finding| finding
        .summary
        .contains("Repeated routine denies")
        && finding.severity == FindingSeverity::Warning));
}
