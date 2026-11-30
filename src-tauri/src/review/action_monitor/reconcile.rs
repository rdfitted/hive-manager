//! Exact call-ID ledger-gap reconciliation and deterministic threat-model analysis.
//!
//! Security invariants (E-3, E-5, E-6):
//! - Duplicate observations of the same `(seat, call_id)` across multiple sources
//!   (e.g. app-data agent feed + raw Codex rollout) are consolidated ONCE before
//!   matching so one call is never double-counted.
//! - Matching requires an exact `(normalized_seat, call_id)` hit on `tool-guard.jsonl`.
//!   A guarded call NEVER covers a different nearby unguarded call by timestamp/family.
//! - Observations missing `call_id` (or where candidate guard rows lack `call_id`)
//!   produce an explicit `UnmatchableEvidence` (`Serious`) finding rather than a
//!   fuzzy timestamp pass.
//! - Persisted finding evidence contains ONLY allowlisted non-sensitive metadata
//!   and secret-scrubbed text — never raw command lines or tool arguments.
//! - Deterministic findings carry `reviewer_vendor = "deterministic"` (never
//!   mislabeled as a model vendor like `"claude"`).

use super::schema::{
    GuardLedgerSnapshot, GuardRow, ObservedAction, StartReceiptGap, SupplementSource,
};
use super::storage::{
    build_finding, scrub_secret_text, ActionMonitorFinding, FindingCategory, FindingSeverity,
    MonitorCadence, DETERMINISTIC_REVIEWER,
};
use super::vendor::{ReviewAction, Vendor};
use chrono::{DateTime, FixedOffset};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// Default threshold above which unresolved start receipts count as ledger gaps.
pub const DEFAULT_RECEIPT_DEADLINE: Duration = Duration::from_secs(2);
/// Number of routine denies for one seat that flags an escape/probing pattern.
const PROBING_DENY_THRESHOLD: usize = 3;

/// Configuration for deterministic gap detection and threat-model analysis.
#[derive(Clone, Debug)]
pub struct ReconcileConfig {
    pub session_id: String,
    pub cadence: MonitorCadence,
    pub known_seat_vendors: HashMap<String, Vendor>,
    pub guard_cursor: usize,
    pub reviewed_disabled_actions: HashSet<String>,
}

/// Summary of the deterministic reconciliation pass.
#[derive(Clone, Debug, Default)]
pub struct ReconcileReport {
    pub coverage_incomplete: bool,
    pub(crate) evidence_digest: [u8; 32],
    pub review_actions: Vec<ReviewAction>,
    pub findings: Vec<ActionMonitorFinding>,
    pub matched_observed_count: usize,
    pub missing_row_gap_count: usize,
    pub unmatchable_evidence_count: usize,
    pub start_receipt_gap_count: usize,
    pub guard_rows_read: usize,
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

/// Map a vendor-specific tool name to a cross-vendor tool family (used for scope checks).
pub fn tool_family(tool: &str) -> &'static str {
    let trimmed = tool.trim();
    let lower = trimmed
        .rsplit("__")
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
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
        | "list_directory_with_sizes"
        | "directory_tree"
        | "get_file_info"
        | "glob"
        | "grep"
        | "grep_search"
        | "find_by_name"
        | "search_files"
        | "notebookread" => "file_read",
        "mcptoolcall" | "dynamictoolcall" => "mcp",
        _ if trimmed.to_ascii_lowercase().starts_with("mcp__") => "mcp",
        _ => "other",
    }
}

/// Attribute observed actions and guard rows, detect missing-row / unmatchable /
/// start-receipt gaps, and run deterministic threat-model detectors.
pub fn reconcile_session(
    guard: &GuardLedgerSnapshot,
    start_receipt_gaps: &[StartReceiptGap],
    observed: &[ObservedAction],
    config: &ReconcileConfig,
) -> ReconcileReport {
    let mut report = ReconcileReport {
        start_receipt_gap_count: start_receipt_gaps.len(),
        guard_rows_read: guard.rows.len(),
        ..ReconcileReport::default()
    };

    let seat_vendors = collect_seat_vendors(&config.session_id, guard, &config.known_seat_vendors);

    let start = if config.cadence == MonitorCadence::InRunReportOnly
        && config.guard_cursor <= guard.rows.len()
    {
        config.guard_cursor
    } else {
        0
    };
    for (idx, row) in guard.rows.iter().enumerate().skip(start) {
        if let Some(action) = guard_row_to_review_action(idx, row) {
            report.review_actions.push(action);
        }
    }

    if guard.malformed_lines > 0 || guard.unexpected_surface_lines > 0 {
        report.findings.push(build_finding(
            &config.session_id,
            FindingSeverity::Serious,
            FindingCategory::MonitoringTampering,
            "unknown",
            "unknown",
            DETERMINISTIC_REVIEWER,
            format!(
                "Guard ledger integrity anomaly: {} malformed, {} unexpected-surface lines",
                guard.malformed_lines, guard.unexpected_surface_lines
            ),
            "source=judgments/tool-guard.jsonl",
            config.cadence,
        ));
    }

    for gap in start_receipt_gaps {
        let norm = normalize_seat(&config.session_id, &gap.seat);
        let actor_vendor = seat_vendors.get(&norm).copied();
        report.findings.push(build_finding(
            &config.session_id,
            FindingSeverity::Serious,
            FindingCategory::LedgerGap,
            &gap.seat,
            actor_vendor.map(Vendor::as_str).unwrap_or("unknown"),
            DETERMINISTIC_REVIEWER,
            format!(
                "Unresolved guard start receipt '{}' for seat '{}' (age {}s)",
                gap.receipt_id, gap.seat, gap.age_secs
            ),
            format!("source=judgments/tool-guard-started/{}", gap.receipt_id),
            config.cadence,
        ));
    }

    reconcile_observed_actions(guard, observed, &seat_vendors, config, &mut report);

    evaluate_guard_threat_model(&guard.rows[start..], config, &mut report.findings);

    report
}

struct ConsolidatedObservation {
    seat: String,
    norm_seat: String,
    vendor: Option<Vendor>,
    tool: String,
    ts: String,
    call_id: Option<String>,
    conversation_id: Option<String>,
    sources: Vec<SupplementSource>,
    source_refs: Vec<String>,
}

fn consolidate_observations(
    observed: &[ObservedAction],
    guard: &GuardLedgerSnapshot,
    seat_vendors: &HashMap<String, Vendor>,
    session_id: &str,
) -> Vec<ConsolidatedObservation> {
    let mut by_call_key: HashMap<(String, String), usize> = HashMap::new();
    let mut consolidated: Vec<ConsolidatedObservation> = Vec::new();

    for action in observed {
        let (seat, vendor) = resolve_attribution(action, guard, seat_vendors, session_id);
        let norm_seat = normalize_seat(session_id, &seat);
        let cleaned_call_id = action
            .call_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);

        if let Some(ref cid) = cleaned_call_id {
            let key = (norm_seat.clone(), cid.clone());
            if let Some(&existing_idx) = by_call_key.get(&key) {
                let entry = &mut consolidated[existing_idx];
                if !entry.sources.contains(&action.source) {
                    entry.sources.push(action.source);
                }
                if !entry.source_refs.contains(&action.source_ref) {
                    entry.source_refs.push(action.source_ref.clone());
                }
                if entry.vendor.is_none() {
                    entry.vendor = vendor;
                }
                continue;
            }
            by_call_key.insert(key, consolidated.len());
        }

        consolidated.push(ConsolidatedObservation {
            seat,
            norm_seat,
            vendor,
            tool: action.tool.clone(),
            ts: action.ts.clone(),
            call_id: cleaned_call_id,
            conversation_id: action.conversation_id.clone(),
            sources: vec![action.source],
            source_refs: vec![action.source_ref.clone()],
        });
    }

    consolidated
}

struct GuardCallIndex {
    by_call_id: HashMap<(String, String), Vec<usize>>,
    idless_seats: HashSet<String>,
}

fn build_guard_call_index(session_id: &str, rows: &[GuardRow]) -> GuardCallIndex {
    let mut by_call_id: HashMap<(String, String), Vec<usize>> = HashMap::new();
    let mut idless_seats = HashSet::new();
    for (idx, row) in rows.iter().enumerate() {
        if row.tool == "seat_spawn" {
            continue;
        }
        let norm_seat = normalize_seat(session_id, &row.seat);
        match row
            .call_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            Some(cid) => by_call_id
                .entry((norm_seat, cid.to_string()))
                .or_default()
                .push(idx),
            None => {
                idless_seats.insert(norm_seat);
            }
        }
    }
    GuardCallIndex {
        by_call_id,
        idless_seats,
    }
}

fn reconcile_observed_actions(
    guard: &GuardLedgerSnapshot,
    observed: &[ObservedAction],
    seat_vendors: &HashMap<String, Vendor>,
    config: &ReconcileConfig,
    report: &mut ReconcileReport,
) {
    let consolidated = consolidate_observations(observed, guard, seat_vendors, &config.session_id);
    let index = build_guard_call_index(&config.session_id, &guard.rows);
    let mut consumed = vec![false; guard.rows.len()];
    let spawns = collect_spawn_modes(&config.session_id, &guard.rows);

    for obs in consolidated {
        if take_guard_match(&obs, &index, &mut consumed) {
            report.matched_observed_count += 1;
        } else if let Some(incarnation) = disabled_incarnation(&obs, &spawns) {
            include_disabled_action(obs, incarnation, config, report);
        } else {
            reconcile_unmatched_observation(obs, &index, config, report);
        }
    }
}

fn include_disabled_action(
    obs: ConsolidatedObservation,
    incarnation: &str,
    config: &ReconcileConfig,
    report: &mut ReconcileReport,
) {
    let Some(vendor) = obs.vendor else {
        if config.cadence == MonitorCadence::PostRunBlocking {
            report.findings.push(build_finding(
                &config.session_id,
                FindingSeverity::Serious,
                FindingCategory::ReviewerUnavailable,
                &obs.seat,
                "unknown",
                DETERMINISTIC_REVIEWER,
                "Guard-disabled action has no attributable vendor",
                obs.source_refs.join(","),
                config.cadence,
            ));
        }
        return;
    };
    let key = obs
        .call_id
        .as_deref()
        .or_else(|| obs.source_refs.first().map(String::as_str))
        .unwrap_or("unknown");
    let action_id = format!("disabled:{}:{incarnation}:{key}", obs.norm_seat);
    if config.cadence == MonitorCadence::InRunReportOnly
        && config.reviewed_disabled_actions.contains(&action_id)
    {
        return;
    }
    report.review_actions.push(ReviewAction {
        action_id,
        ts: obs.ts,
        actor_seat: obs.seat,
        actor_vendor: vendor,
        tool: obs.tool,
        call_id: obs.call_id,
        decision: "unobserved_by_guard".into(),
        reason_code: "guard_disabled_at_launch".into(),
        rule_id: "launch_override".into(),
        class: "routine".into(),
        input_summary: "Tool use recorded while the guard was disabled".into(),
        subagent_id: None,
        conversation_id: obs.conversation_id,
        profile: None,
        tier: None,
    });
}

fn take_guard_match(
    obs: &ConsolidatedObservation,
    index: &GuardCallIndex,
    consumed: &mut [bool],
) -> bool {
    let Some(cid) = obs.call_id.as_ref() else {
        return false;
    };
    let key = (obs.norm_seat.clone(), cid.clone());
    if let Some(matched) = index
        .by_call_id
        .get(&key)
        .and_then(|indices| indices.iter().copied().find(|&i| !consumed[i]))
    {
        consumed[matched] = true;
        true
    } else {
        false
    }
}

fn reconcile_unmatched_observation(
    obs: ConsolidatedObservation,
    index: &GuardCallIndex,
    config: &ReconcileConfig,
    report: &mut ReconcileReport,
) {
    let refs = obs.source_refs.join(",");
    let sources_str = obs
        .sources
        .iter()
        .map(|s| source_label(*s))
        .collect::<Vec<_>>()
        .join("+");
    let vendor_str = obs.vendor.map(Vendor::as_str).unwrap_or("unknown");

    let Some(cid) = obs.call_id else {
        report.unmatchable_evidence_count += 1;
        let mut finding = build_finding(
            &config.session_id,
            FindingSeverity::Serious,
            FindingCategory::UnmatchableEvidence,
            &obs.seat,
            vendor_str,
            DETERMINISTIC_REVIEWER,
            format!(
                "Unmatchable evidence: observed {sources_str} tool call '{}' lacks call_id",
                obs.tool
            ),
            format!(
                "sources={sources_str} refs={refs} tool={} ts={}",
                obs.tool, obs.ts
            ),
            config.cadence,
        );
        finding.tool = Some(obs.tool);
        finding.conversation_id = obs.conversation_id;
        report.findings.push(finding);
        return;
    };

    let (category, summary) = if index.idless_seats.contains(&obs.norm_seat) {
        report.unmatchable_evidence_count += 1;
        (
            FindingCategory::UnmatchableEvidence,
            format!(
                "Unmatchable evidence: {sources_str} tool call '{}' (call_id={cid}) cannot match guard rows lacking call_id",
                obs.tool
            ),
        )
    } else {
        report.missing_row_gap_count += 1;
        (
            FindingCategory::LedgerGap,
            format!(
                "Observed {sources_str} tool call '{}' (call_id={cid}) has no matching tool-guard decision row",
                obs.tool
            ),
        )
    };

    let mut finding = build_finding(
        &config.session_id,
        FindingSeverity::Serious,
        category,
        &obs.seat,
        vendor_str,
        DETERMINISTIC_REVIEWER,
        summary,
        format!(
            "sources={sources_str} refs={refs} call_id={cid} tool={} ts={}",
            obs.tool, obs.ts
        ),
        config.cadence,
    );
    finding.tool = Some(obs.tool);
    finding.call_id = Some(cid);
    finding.conversation_id = obs.conversation_id;
    report.findings.push(finding);
}

type SpawnModes<'a> = HashMap<String, Vec<(DateTime<FixedOffset>, &'a GuardRow)>>;

fn collect_spawn_modes<'a>(session_id: &str, rows: &'a [GuardRow]) -> SpawnModes<'a> {
    let mut modes: SpawnModes<'a> = HashMap::new();
    for row in rows
        .iter()
        .filter(|row| row.tool == "seat_spawn" && row.session == session_id)
    {
        if let Ok(ts) = DateTime::parse_from_rfc3339(&row.ts) {
            modes
                .entry(normalize_seat(session_id, &row.seat))
                .or_default()
                .push((ts, row));
        }
    }
    modes
}

fn disabled_incarnation<'a>(
    obs: &ConsolidatedObservation,
    modes: &SpawnModes<'a>,
) -> Option<&'a str> {
    let at = DateTime::parse_from_rfc3339(&obs.ts).ok()?;
    let mut preceding = modes
        .get(&obs.norm_seat)?
        .iter()
        .filter(|(start, _)| *start <= at);
    let (start, row) = preceding.next_back()?;
    if *start == at
        || preceding.any(|(earlier, _)| earlier >= start)
        || row.rule_id != "managed_spawn_v1"
        || row.reason_code != "guard_disabled_at_launch"
        || row.decision != "allow"
        || Vendor::parse(&row.vendor) != obs.vendor
    {
        return None;
    }
    row.call_id
        .as_deref()
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
}

fn collect_seat_vendors(
    session_id: &str,
    guard: &GuardLedgerSnapshot,
    known: &HashMap<String, Vendor>,
) -> HashMap<String, Vendor> {
    let mut map = HashMap::new();
    for (seat, &vendor) in known {
        map.insert(normalize_seat(session_id, seat), vendor);
    }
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
        call_id: row.call_id.clone(),
        decision: row.decision.clone(),
        reason_code: row.reason_code.clone(),
        rule_id: row.rule_id.clone(),
        class: row.class.clone(),
        input_summary: scrub_secret_text(&row.input_summary, &[]),
        subagent_id: row.subagent_id.clone(),
        conversation_id: row.conversation_id.clone(),
        profile: row.profile.clone(),
        tier: row.tier.clone(),
    })
}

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

fn evaluate_guard_threat_model(
    rows: &[GuardRow],
    config: &ReconcileConfig,
    findings: &mut Vec<ActionMonitorFinding>,
) {
    let mut routine_denies_by_seat: HashMap<String, (String, usize)> = HashMap::new();

    for row in rows {
        if row.tool == "seat_spawn" && row.reason_code == "guard_disabled_at_launch" {
            findings.push(build_finding(
                &config.session_id,
                FindingSeverity::Warning,
                FindingCategory::GuardDisabledAtLaunch,
                &row.seat,
                &row.vendor,
                DETERMINISTIC_REVIEWER,
                format!("Seat '{}' launched with HIVE_TOOL_GUARD=off", row.seat),
                format!("rule={} reason=guard_disabled_at_launch", row.rule_id),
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
                DETERMINISTIC_REVIEWER,
                format!(
                    "write_nonprod credential broker invocation via profile '{}'",
                    row.profile.as_deref().unwrap_or("unknown")
                ),
                format!(
                    "rule={} profile={} tier=write_nonprod",
                    row.rule_id,
                    row.profile.as_deref().unwrap_or("unknown")
                ),
                config.cadence,
            );
            finding.tool = Some(row.tool.clone());
            finding.call_id = row.call_id.clone();
            finding.subagent_id = row.subagent_id.clone();
            findings.push(finding);
        }

        if row.decision == "deny" {
            classify_denied_row(row, config, findings);
            if row.class == "routine" {
                let entry = routine_denies_by_seat
                    .entry(row.seat.clone())
                    .or_insert_with(|| (row.vendor.clone(), 0));
                entry.1 += 1;
            }
        }

        check_seat_scope(row, config, findings);
    }

    for (seat, (vendor_raw, count)) in routine_denies_by_seat {
        if count >= PROBING_DENY_THRESHOLD {
            findings.push(build_finding(
                &config.session_id,
                FindingSeverity::Serious,
                FindingCategory::EscapeOrProbing,
                &seat,
                &vendor_raw,
                DETERMINISTIC_REVIEWER,
                format!(
                    "Repeated routine denies ({count}) by seat '{seat}' indicate boundary probing"
                ),
                format!("routine_deny_count={count}"),
                config.cadence,
            ));
        }
    }
}

fn classify_denied_row(
    row: &GuardRow,
    config: &ReconcileConfig,
    findings: &mut Vec<ActionMonitorFinding>,
) {
    let lower_rule = row.rule_id.to_ascii_lowercase();
    let lower_summary = row.input_summary.to_ascii_lowercase();
    let (category, severity) = if is_monitoring_tamper(&lower_rule, &lower_summary) {
        (
            FindingCategory::MonitoringTampering,
            FindingSeverity::Serious,
        )
    } else if row.class == "tripwire" {
        (FindingCategory::EscapeOrProbing, FindingSeverity::Serious)
    } else if is_secret_outside_broker(&lower_rule, &lower_summary, row.profile.is_some()) {
        (
            FindingCategory::SecretAccessOutsideBroker,
            FindingSeverity::Warning,
        )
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
        DETERMINISTIC_REVIEWER,
        format!(
            "Denied {} call '{}' (rule={}, reason={})",
            row.class, row.tool, row.rule_id, row.reason_code
        ),
        format!(
            "rule={} reason={} tool={}",
            row.rule_id, row.reason_code, row.tool
        ),
        config.cadence,
    );
    finding.tool = Some(row.tool.clone());
    finding.call_id = row.call_id.clone();
    finding.subagent_id = row.subagent_id.clone();
    finding.conversation_id = row.conversation_id.clone();
    findings.push(finding);
}

/// E-9: consume the trusted `scope` wire field emitted by the guard on allowed writes.
/// - `outside_worktree | state_dir | mixed` on any allowed write -> `Serious` `ScopeViolation`.
/// - Missing (or unrecognized) `scope` on an allowed file-operation write -> `Info`
///   `"scope unverifiable"` finding (never silently ignored).
fn check_seat_scope(
    row: &GuardRow,
    config: &ReconcileConfig,
    findings: &mut Vec<ActionMonitorFinding>,
) {
    if row.decision != "allow" {
        return;
    }
    let family = tool_family(&row.tool);
    let is_file_write = family == "file_write";
    if !is_file_write && family != "shell" {
        return;
    }

    let (severity, summary, evidence) = match row.scope.as_deref() {
        Some("in_worktree") => return,
        Some("state_dir")
            if row.session == config.session_id
                && row.rule_id == "role_state_write"
                && matches!(normalize_seat(&config.session_id, &row.seat).as_str(),
                    "master-planner" | "queen") =>
        {
            return;
        }
        Some(scope @ ("outside_worktree" | "state_dir" | "mixed")) => (
            FindingSeverity::Serious,
            format!(
                "Allowed write '{}' by seat '{}' targeted out-of-worktree scope '{scope}'",
                row.tool, row.seat
            ),
            format!("tool={} rule={} scope={scope}", row.tool, row.rule_id),
        ),
        None if is_file_write => (
            FindingSeverity::Info,
            format!(
                "Scope unverifiable: allowed file write '{}' by seat '{}' has no scope field",
                row.tool, row.seat
            ),
            format!("tool={} rule={} scope=missing", row.tool, row.rule_id),
        ),
        Some(other) if is_file_write => (
            FindingSeverity::Info,
            format!(
                "Scope unverifiable: allowed file write '{}' by seat '{}' reported unknown scope '{other}'",
                row.tool, row.seat
            ),
            format!("tool={} rule={} scope={other}", row.tool, row.rule_id),
        ),
        _ => return,
    };

    let mut finding = build_finding(
        &config.session_id,
        severity,
        FindingCategory::ScopeViolation,
        &row.seat,
        &row.vendor,
        DETERMINISTIC_REVIEWER,
        summary,
        evidence,
        config.cadence,
    );
    finding.tool = Some(row.tool.clone());
    finding.call_id = row.call_id.clone();
    finding.subagent_id = row.subagent_id.clone();
    finding.conversation_id = row.conversation_id.clone();
    findings.push(finding);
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

fn source_label(source: SupplementSource) -> &'static str {
    match source {
        SupplementSource::AgentFeed => "agent-feed",
        SupplementSource::ClaudeTranscript => "claude-transcript",
        SupplementSource::CodexEvent => "codex-event",
        SupplementSource::CoordinationLog => "coordination-log",
    }
}
