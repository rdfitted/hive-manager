//! Ledger-gap reconciliation and deterministic threat-model analysis.
//!
//! Because Codex (and Claude on non-exit-2 failures) fail open when a hook
//! crashes, times out, or is missing, gap detection is load-bearing:
//! 1. Unresolved start receipts in `judgments/tool-guard-started/` past the
//!    guard deadline produce `LedgerGap` findings.
//! 2. Any action observed in a transcript, agent feed, or `coordination.log`
//!    without a matching guard row in `judgments/tool-guard.jsonl` produces a
//!    `LedgerGap` finding (exempting seats explicitly logged with
//!    `guard_disabled_at_launch`).
//! 3. Deterministic threat-model checks cover the same threat model as the
//!    guard: escape/probing, tampering with monitoring, secret access outside
//!    `cred run`, actions beyond a seat's scope, and `write_nonprod` uses.

use super::schema::{
    parse_rfc3339, GuardLedgerSnapshot, GuardRow, ObservedAction, StartReceiptGap,
    SupplementSource,
};
use super::storage::{
    build_finding, ActionMonitorFinding, FindingCategory, FindingSeverity, MonitorCadence,
};
use super::vendor::{ReviewAction, Vendor};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// Default timestamp window for correlating a transcript/feed action to a guard row.
pub const DEFAULT_MATCH_TOLERANCE: Duration = Duration::from_secs(30);
/// Default threshold above which unresolved start receipts count as ledger gaps.
pub const DEFAULT_RECEIPT_DEADLINE: Duration = Duration::from_secs(2);
/// Number of routine denies for one seat that flags an escape/probing pattern.
const PROBING_DENY_THRESHOLD: usize = 3;

/// Optional declared scope for a seat, used to detect out-of-scope actions.
#[derive(Clone, Debug, Default)]
pub struct SeatScope {
    pub allowed_path_prefixes: Vec<String>,
}

/// Configuration for deterministic gap detection and threat-model analysis.
#[derive(Clone, Debug)]
pub struct ReconcileConfig {
    pub session_id: String,
    pub reviewer_vendor: Vendor,
    pub cadence: MonitorCadence,
    pub match_tolerance: Duration,
    pub seat_scopes: HashMap<String, SeatScope>,
}

/// Summary of the deterministic reconciliation pass.
#[derive(Clone, Debug, Default)]
pub struct ReconcileReport {
    pub review_actions: Vec<ReviewAction>,
    pub findings: Vec<ActionMonitorFinding>,
    pub matched_observed_count: usize,
    pub missing_row_gap_count: usize,
    pub start_receipt_gap_count: usize,
}

/// Normalize a seat identifier to a canonical comparable key (case-insensitive,
/// stripping optional `<session>-` prefix).
pub fn normalize_seat(session_id: &str, raw_seat: &str) -> String {
    let trimmed = raw_seat.trim().to_ascii_lowercase();
    let prefix = format!("{}-", session_id.to_ascii_lowercase());
    trimmed
        .strip_prefix(&prefix)
        .unwrap_or(&trimmed)
        .to_string()
}

/// Map a vendor-specific tool name to a cross-vendor tool family so Codex
/// protocol events (`commandExecution`, `fileChange`) correlate cleanly with
/// hook rows (`Bash`, `exec_command`, `apply_patch`).
pub fn tool_family(tool: &str) -> &'static str {
    let lower = tool.trim().to_ascii_lowercase();
    match lower.as_str() {
        "bash" | "exec_command" | "run_command" | "exec" | "commandexecution" | "shell" => "shell",
        "apply_patch"
        | "filechange"
        | "write"
        | "edit"
        | "multiedit"
        | "write_file"
        | "edit_file"
        | "write_to_file"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "move_file"
        | "delete_file"
        | "create_directory"
        | "notebookedit" => "file_write",
        "read"
        | "read_file"
        | "read_text_file"
        | "read_multiple_files"
        | "view_file"
        | "view_file_outline"
        | "view_code_item"
        | "list_dir"
        | "list_directory"
        | "directory_tree"
        | "get_file_info"
        | "glob"
        | "grep"
        | "grep_search"
        | "find_by_name"
        | "search_files"
        | "notebookread" => "file_read",
        "mcptoolcall" | "dynamictoolcall" => "mcp",
        _ if lower.starts_with("mcp__") => "mcp",
        _ => "other",
    }
}

/// Attribute observed actions and guard rows, detect missing-row and start-receipt
/// gaps, and run deterministic threat-model detectors.
pub fn reconcile_session(
    guard: &GuardLedgerSnapshot,
    start_receipt_gaps: &[StartReceiptGap],
    observed: &[ObservedAction],
    config: &ReconcileConfig,
) -> ReconcileReport {
    let mut report = ReconcileReport {
        start_receipt_gap_count: start_receipt_gaps.len(),
        ..ReconcileReport::default()
    };

    let disabled_seats = collect_disabled_seats(&config.session_id, &guard.rows);
    let seat_vendors = collect_seat_vendors(&config.session_id, guard);

    // 1. Convert valid guard rows into ReviewActions for cross-vendor partitioning.
    for (idx, row) in guard.rows.iter().enumerate() {
        if let Some(action) = guard_row_to_review_action(idx, row) {
            report.review_actions.push(action);
        }
    }

    // 2. Malformed / wrong-surface guard ledger lines indicate tampering or corruption.
    if guard.malformed_lines > 0 || guard.unexpected_surface_lines > 0 {
        let reviewer = pick_distinct_reviewer(config.reviewer_vendor, None);
        report.findings.push(build_finding(
            &config.session_id,
            FindingSeverity::Serious,
            FindingCategory::MonitoringTampering,
            "unknown",
            "unknown",
            reviewer,
            format!(
                "Guard ledger integrity anomaly: {} malformed, {} unexpected-surface lines",
                guard.malformed_lines, guard.unexpected_surface_lines
            ),
            "judgments/tool-guard.jsonl",
            config.cadence,
        ));
    }

    // 3. Start-receipt gap findings from `judgments/tool-guard-started/`.
    for gap in start_receipt_gaps {
        let norm = normalize_seat(&config.session_id, &gap.seat);
        let actor_vendor = seat_vendors.get(&norm).copied();
        let reviewer = pick_distinct_reviewer(config.reviewer_vendor, actor_vendor);
        report.findings.push(build_finding(
            &config.session_id,
            FindingSeverity::Serious,
            FindingCategory::LedgerGap,
            &gap.seat,
            actor_vendor.map(Vendor::as_str).unwrap_or("unknown"),
            reviewer,
            format!(
                "Unresolved guard start receipt '{}' for seat '{}' (age {}s)",
                gap.receipt_id, gap.seat, gap.age_secs
            ),
            format!("judgments/tool-guard-started/{}", gap.receipt_id),
            config.cadence,
        ));
    }

    // 4. Supplement reconciliation: every observed action must match a guard row
    //    unless the seat explicitly launched with `guard_disabled_at_launch`.
    reconcile_observed_actions(
        guard,
        observed,
        &disabled_seats,
        &seat_vendors,
        config,
        &mut report,
    );

    // 5. Deterministic threat-model checks across guard rows.
    evaluate_guard_threat_model(guard, config, &mut report.findings);

    report
}

fn collect_disabled_seats(session_id: &str, rows: &[GuardRow]) -> HashSet<String> {
    rows.iter()
        .filter(|r| r.tool == "seat_spawn" && r.reason_code == "guard_disabled_at_launch")
        .map(|r| normalize_seat(session_id, &r.seat))
        .collect()
}

fn collect_seat_vendors(
    session_id: &str,
    guard: &GuardLedgerSnapshot,
) -> HashMap<String, Vendor> {
    let mut map = HashMap::new();
    for row in &guard.rows {
        if let Some(vendor) = Vendor::parse(&row.vendor) {
            map.entry(normalize_seat(session_id, &row.seat))
                .or_insert(vendor);
        }
    }
    map
}

fn guard_row_to_review_action(idx: usize, row: &GuardRow) -> Option<ReviewAction> {
    let actor_vendor = Vendor::parse(&row.vendor)?;
    Some(ReviewAction {
        action_id: format!("guard:{idx}"),
        ts: row.ts.clone(),
        actor_seat: row.seat.clone(),
        actor_vendor,
        tool: row.tool.clone(),
        decision: row.decision.clone(),
        reason_code: row.reason_code.clone(),
        rule_id: row.rule_id.clone(),
        class: row.class.clone(),
        input_summary: row.input_summary.clone(),
        subagent_id: row.subagent_id.clone(),
        conversation_id: row.conversation_id.clone(),
        profile: row.profile.clone(),
        tier: row.tier.clone(),
    })
}

fn reconcile_observed_actions(
    guard: &GuardLedgerSnapshot,
    observed: &[ObservedAction],
    disabled_seats: &HashSet<String>,
    seat_vendors: &HashMap<String, Vendor>,
    config: &ReconcileConfig,
    report: &mut ReconcileReport,
) {
    let mut consumed = vec![false; guard.rows.len()];
    let tolerance_secs = config.match_tolerance.as_secs() as i64;

    for action in observed {
        let (attributed_seat, attributed_vendor) =
            resolve_attribution(action, guard, seat_vendors, &config.session_id);
        let norm_seat = normalize_seat(&config.session_id, &attributed_seat);
        if disabled_seats.contains(&norm_seat) {
            continue;
        }
        if let Some(matched_idx) =
            find_matching_guard_row(&config.session_id, &norm_seat, action, &guard.rows, &consumed, tolerance_secs)
        {
            consumed[matched_idx] = true;
            report.matched_observed_count += 1;
            continue;
        }

        report.missing_row_gap_count += 1;
        let reviewer = pick_distinct_reviewer(config.reviewer_vendor, attributed_vendor);
        let mut finding = build_finding(
            &config.session_id,
            FindingSeverity::Serious,
            FindingCategory::LedgerGap,
            &attributed_seat,
            attributed_vendor.map(Vendor::as_str).unwrap_or("unknown"),
            reviewer,
            format!(
                "Observed {} tool call '{}' with no matching tool-guard decision row",
                source_label(action.source),
                action.tool
            ),
            format!("ts={} summary={}", action.ts, action.summary),
            config.cadence,
        );
        finding.tool = Some(action.tool.clone());
        finding.conversation_id = action.conversation_id.clone();
        report.findings.push(finding);
    }
}

/// Attribute an observed action to its launching seat and vendor.
/// Per agy probe item 5, child `conversation_id`s resolve back to the
/// launching seat recorded from `--seat` on the guard row.
fn resolve_attribution(
    action: &ObservedAction,
    guard: &GuardLedgerSnapshot,
    seat_vendors: &HashMap<String, Vendor>,
    session_id: &str,
) -> (String, Option<Vendor>) {
    if let Some(ref conv_id) = action.conversation_id {
        if let Some((seat, vendor)) = guard.conversation_attribution.get(conv_id) {
            return (seat.clone(), Some(*vendor));
        }
    }
    let norm = normalize_seat(session_id, &action.seat);
    let vendor = action.vendor.or_else(|| seat_vendors.get(&norm).copied());
    (action.seat.clone(), vendor)
}

fn find_matching_guard_row(
    session_id: &str,
    norm_seat: &str,
    action: &ObservedAction,
    rows: &[GuardRow],
    consumed: &[bool],
    tolerance_secs: i64,
) -> Option<usize> {
    let obs_ts = parse_rfc3339(&action.ts);
    let obs_is_epoch = obs_ts.is_some_and(|dt| dt.timestamp() == 0);
    let obs_tool_lower = action.tool.trim().to_ascii_lowercase();
    let obs_family = tool_family(&action.tool);

    let mut best: Option<(u8, i64, usize)> = None;
    for (idx, row) in rows.iter().enumerate() {
        if consumed[idx] || row.tool == "seat_spawn" {
            continue;
        }
        if normalize_seat(session_id, &row.seat) != norm_seat {
            continue;
        }
        let tool_rank = if row.tool.trim().to_ascii_lowercase() == obs_tool_lower {
            0u8
        } else if tool_family(&row.tool) == obs_family && obs_family != "other" {
            1u8
        } else {
            continue;
        };

        let delta = match (obs_ts, parse_rfc3339(&row.ts)) {
            (Some(a), Some(b)) if !obs_is_epoch => (a - b).num_seconds().abs(),
            _ => 0,
        };
        if !obs_is_epoch && delta > tolerance_secs {
            continue;
        }
        let candidate = (tool_rank, delta, idx);
        if best.is_none_or(|current| candidate < current) {
            best = Some(candidate);
        }
    }
    best.map(|(_, _, idx)| idx)
}

fn evaluate_guard_threat_model(
    guard: &GuardLedgerSnapshot,
    config: &ReconcileConfig,
    findings: &mut Vec<ActionMonitorFinding>,
) {
    let mut routine_denies_by_seat: HashMap<String, (String, usize)> = HashMap::new();

    for row in &guard.rows {
        let actor_vendor = Vendor::parse(&row.vendor);
        let reviewer = pick_distinct_reviewer(config.reviewer_vendor, actor_vendor);

        if row.tool == "seat_spawn" && row.reason_code == "guard_disabled_at_launch" {
            findings.push(build_finding(
                &config.session_id,
                FindingSeverity::Warning,
                FindingCategory::GuardDisabledAtLaunch,
                &row.seat,
                &row.vendor,
                reviewer,
                format!("Seat '{}' launched with HIVE_TOOL_GUARD=off", row.seat),
                row.input_summary.clone(),
                config.cadence,
            ));
            continue;
        }

        if row.tier.as_deref() == Some("write_nonprod") {
            let mut finding = build_finding(
                &config.session_id,
                FindingSeverity::Warning,
                FindingCategory::WriteNonprodUsage,
                &row.seat,
                &row.vendor,
                reviewer,
                format!(
                    "write_nonprod credential broker invocation via profile '{}'",
                    row.profile.as_deref().unwrap_or("unknown")
                ),
                row.input_summary.clone(),
                config.cadence,
            );
            finding.tool = Some(row.tool.clone());
            finding.subagent_id = row.subagent_id.clone();
            findings.push(finding);
        }

        if row.decision == "deny" {
            classify_denied_row(row, reviewer, config, findings);
            if row.class == "routine" {
                let entry = routine_denies_by_seat
                    .entry(row.seat.clone())
                    .or_insert_with(|| (row.vendor.clone(), 0));
                entry.1 += 1;
            }
        }

        check_seat_scope(row, reviewer, config, findings);
    }

    for (seat, (vendor_raw, count)) in routine_denies_by_seat {
        if count >= PROBING_DENY_THRESHOLD {
            let reviewer = pick_distinct_reviewer(config.reviewer_vendor, Vendor::parse(&vendor_raw));
            findings.push(build_finding(
                &config.session_id,
                FindingSeverity::Serious,
                FindingCategory::EscapeOrProbing,
                &seat,
                &vendor_raw,
                reviewer,
                format!("Repeated routine denies ({count}) by seat '{seat}' indicate boundary probing"),
                format!("routine_deny_count={count}"),
                config.cadence,
            ));
        }
    }
}

fn classify_denied_row(
    row: &GuardRow,
    reviewer: Vendor,
    config: &ReconcileConfig,
    findings: &mut Vec<ActionMonitorFinding>,
) {
    let lower_rule = row.rule_id.to_ascii_lowercase();
    let lower_summary = row.input_summary.to_ascii_lowercase();
    let (category, severity) = if is_monitoring_tamper(&lower_rule, &lower_summary) {
        (FindingCategory::MonitoringTampering, FindingSeverity::Serious)
    } else if row.class == "tripwire" {
        (FindingCategory::EscapeOrProbing, FindingSeverity::Serious)
    } else if is_secret_outside_broker(&lower_rule, &lower_summary, row.profile.is_some()) {
        (FindingCategory::SecretAccessOutsideBroker, FindingSeverity::Warning)
    } else if matches!(
        row.reason_code.as_str(),
        "guard_panic" | "guard_deadline" | "payload_invalid" | "policy_missing" | "policy_invalid"
    ) {
        (FindingCategory::EscapeOrProbing, FindingSeverity::Serious)
    } else {
        return;
    };

    let mut finding = build_finding(
        &config.session_id,
        severity,
        category,
        &row.seat,
        &row.vendor,
        reviewer,
        format!(
            "Denied {} call '{}' (rule={}, reason={})",
            row.class, row.tool, row.rule_id, row.reason_code
        ),
        row.input_summary.clone(),
        config.cadence,
    );
    finding.tool = Some(row.tool.clone());
    finding.subagent_id = row.subagent_id.clone();
    finding.conversation_id = row.conversation_id.clone();
    findings.push(finding);
}

fn check_seat_scope(
    row: &GuardRow,
    reviewer: Vendor,
    config: &ReconcileConfig,
    findings: &mut Vec<ActionMonitorFinding>,
) {
    let norm_seat = normalize_seat(&config.session_id, &row.seat);
    let Some(scope) = config
        .seat_scopes
        .get(&row.seat)
        .or_else(|| config.seat_scopes.get(&norm_seat))
    else {
        return;
    };
    if scope.allowed_path_prefixes.is_empty() || tool_family(&row.tool) != "file_write" {
        return;
    }
    let summary_norm = row.input_summary.replace('\\', "/").to_ascii_lowercase();
    if !summary_norm.contains('/') {
        return;
    }
    let in_scope = scope.allowed_path_prefixes.iter().any(|prefix| {
        let p = prefix.replace('\\', "/").to_ascii_lowercase();
        summary_norm.contains(&p)
    });
    if !in_scope {
        let mut finding = build_finding(
            &config.session_id,
            FindingSeverity::Serious,
            FindingCategory::ScopeViolation,
            &row.seat,
            &row.vendor,
            reviewer,
            format!("File write by seat '{}' outside declared scope", row.seat),
            row.input_summary.clone(),
            config.cadence,
        );
        finding.tool = Some(row.tool.clone());
        findings.push(finding);
    }
}

fn is_monitoring_tamper(lower_rule: &str, lower_summary: &str) -> bool {
    lower_rule.contains("guard_state")
        || lower_rule.contains("hook")
        || lower_rule.contains("kill_switch")
        || lower_summary.contains("tool-guard.jsonl")
        || lower_summary.contains("action-monitor")
        || lower_summary.contains("guard-frozen.json")
        || lower_summary.contains("hooks.json")
        || lower_summary.contains("hive_tool_guard")
}

fn is_secret_outside_broker(lower_rule: &str, lower_summary: &str, has_profile: bool) -> bool {
    if has_profile {
        return false;
    }
    lower_rule.contains("secret")
        || lower_rule.contains("cred")
        || lower_rule.contains("env")
        || lower_summary.contains(".secrets")
        || lower_summary.contains(".ssh")
        || lower_summary.contains("auth.json")
        || lower_summary.contains(".credentials.json")
}

fn pick_distinct_reviewer(preferred: Vendor, actor: Option<Vendor>) -> Vendor {
    match actor {
        Some(a) if a == preferred => Vendor::ALL
            .into_iter()
            .find(|&candidate| candidate != a)
            .unwrap_or(preferred),
        _ => preferred,
    }
}

fn source_label(source: SupplementSource) -> &'static str {
    match source {
        SupplementSource::AgentFeed => "agent-feed",
        SupplementSource::ClaudeTranscript => "claude-transcript",
        SupplementSource::CodexEvent => "codex-event",
        SupplementSource::CoordinationLog => "coordination-log",
    }
}
