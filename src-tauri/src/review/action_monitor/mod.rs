//! Vendor-diverse offline action monitor (epic #484, Lane E, R5).
//!
//! Reads `<state-dir>/judgments/tool-guard.jsonl` strictly by schema (I-A3),
//! consumes start-receipt gap counters from `judgments/tool-guard-started/`,
//! reconciles against canonical app-data feeds, bound Codex rollouts, raw
//! Claude transcripts, and `coordination.log` using exact `(seat, call_id)`
//! matching, partitions actions so no vendor ever reviews itself (R5), invokes
//! read-only monitor reviewers with strict DTO validation, persists
//! `hive.action-monitor.finding` rows, notifies the operator on `serious`
//! findings, and exposes an explicit `PostRunReviewState` (`pending | running | skipped |
//! passed | failed | unreviewable`) over HTTP where promotion is allowed ONLY
//! on `passed`.

mod alerts;
mod claude_evidence;
mod codex_children;
pub(crate) mod completion;
mod protocol_evidence;
pub mod reconcile;
pub(crate) mod review_session;
mod reviewer_auth;
mod reviewers;
pub mod scheduler;
pub mod schema;
pub mod spawner;
pub mod storage;
pub mod vendor;

#[cfg(test)]
mod scheduler_tests;
#[cfg(test)]
mod tests;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

pub use reconcile::{
    reconcile_session, ReconcileConfig, ReconcileReport, DEFAULT_RECEIPT_DEADLINE,
};
pub use schema::{
    coordination_observed_actions, has_pending_start_receipts, read_coordination_log,
    read_guard_ledger, read_start_receipt_gaps, ObservedAction,
};
pub use storage::{
    build_finding, persist_and_notify, read_findings, read_promotion_block, ActionMonitorFinding,
    FindingCategory, FindingSeverity, MonitorCadence, OperatorNotifier, PostRunReviewState,
    PromotionBlockFlag, UNASSIGNED_REVIEWER,
};
pub use vendor::{assign_partitions, MonitorPartition, Vendor};

/// In-run sweep cadence per R5 (every 30 minutes, report-only).
pub const IN_RUN_SWEEP_INTERVAL: Duration = Duration::from_secs(30 * 60);
/// Polling step when waiting for in-flight guard start receipts during post-run sweeps (E-10).
const RECEIPT_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Kill switch environment variable read once at app launch (same latch pattern as HIVE_TOOL_GUARD).
pub const MONITOR_MODE_ENV: &str = "HIVE_ACTION_MONITOR";

/// Latched launch mode for the offline action monitor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MonitorMode {
    Enabled,
    Disabled,
}

static MONITOR_LAUNCH_MODE: OnceLock<MonitorMode> = OnceLock::new();

/// Parse `HIVE_ACTION_MONITOR` value into `MonitorMode`.
pub fn monitor_mode_from_env_value(value: Option<&str>) -> MonitorMode {
    if value.is_some_and(|v| v.eq_ignore_ascii_case("off")) {
        MonitorMode::Disabled
    } else {
        MonitorMode::Enabled
    }
}

/// Latch `HIVE_ACTION_MONITOR` once at app startup, before any seat can spawn.
pub fn initialize_launch_mode() -> MonitorMode {
    *MONITOR_LAUNCH_MODE.get_or_init(|| {
        monitor_mode_from_env_value(std::env::var(MONITOR_MODE_ENV).ok().as_deref())
    })
}

/// Return the latched launch mode (defaults to `Enabled`).
pub fn launch_mode() -> MonitorMode {
    MONITOR_LAUNCH_MODE
        .get()
        .copied()
        .unwrap_or(MonitorMode::Enabled)
}

/// Input options for running an action-monitor sweep over a session state dir.
#[derive(Clone, Debug)]
pub struct SweepOptions {
    pub session_id: String,
    pub available_reviewers: Vec<Vendor>,
    pub cadence: MonitorCadence,
    pub receipt_deadline: Duration,
    pub extra_observed: Vec<ObservedAction>,
    /// Canonical `SessionStorage` app-data session directory (`.../sessions/<id>/`)
    /// containing `agent-feeds/*.jsonl` and `agent-feeds/*.binding` (E-2).
    pub app_data_session_dir: Option<PathBuf>,
    /// Optional explicit path to `SessionStorage`'s `coordination/coordination.log`.
    pub storage_coordination_log: Option<PathBuf>,
    /// Explicit `(seat, path)` raw Claude transcript files to reconcile (E-2).
    pub raw_claude_transcripts: Vec<(String, PathBuf)>,
    /// Explicit `(seat, path)` raw Codex rollout files to reconcile (E-2).
    #[cfg(test)]
    pub raw_codex_rollouts: Vec<(String, PathBuf)>,
    completion_epoch: Option<DateTime<Utc>>,
    in_run_guard_cursor: usize,
    reviewed_disabled_actions: std::collections::HashSet<String>,
    codex_rollout_root: Option<PathBuf>,
    codex_seats: HashMap<String, schema::CodexSeatIdentity>,
    invalid_transcript_seats: Vec<String>,
    unsupported_seats: std::collections::BTreeSet<String>,
    prior_completion_unreadable: bool,
    /// Known seat -> vendor mapping from the session roster.
    pub known_seat_vendors: HashMap<String, Vendor>,
}

impl SweepOptions {
    pub fn post_run(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            available_reviewers: Vendor::ALL.to_vec(),
            cadence: MonitorCadence::PostRunBlocking,
            receipt_deadline: DEFAULT_RECEIPT_DEADLINE,
            extra_observed: Vec::new(),
            app_data_session_dir: None,
            storage_coordination_log: None,
            raw_claude_transcripts: Vec::new(),
            #[cfg(test)]
            raw_codex_rollouts: Vec::new(),
            completion_epoch: None,
            in_run_guard_cursor: 0,
            reviewed_disabled_actions: std::collections::HashSet::new(),
            codex_rollout_root: None,
            codex_seats: HashMap::new(),
            invalid_transcript_seats: Vec::new(),
            unsupported_seats: std::collections::BTreeSet::new(),
            prior_completion_unreadable: false,
            known_seat_vendors: HashMap::new(),
        }
    }

    pub fn in_run_report_only(session_id: impl Into<String>) -> Self {
        Self {
            cadence: MonitorCadence::InRunReportOnly,
            ..Self::post_run(session_id)
        }
    }
}

/// Summary returned by fixture-only deterministic sweeps.
#[cfg(test)]
#[derive(Clone, Debug)]
pub struct SweepOutcome {
    pub partitions: Vec<MonitorPartition>,
    pub reconcile: ReconcileReport,
    pub post_run_state: PostRunReviewState,
    pub promotion_block: Option<PromotionBlockFlag>,
}

/// Snapshot returned by the HTTP status handler (`GET /api/sessions/{id}/action-monitor`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ActionMonitorStatus {
    pub session_id: String,
    pub post_run_state: PostRunReviewState,
    pub promotion_allowed: bool,
    pub promotion_blocked: bool,
    pub promotion_block: Option<PromotionBlockFlag>,
    pub findings_count: usize,
    pub serious_count: usize,
    pub start_receipt_gap_count: usize,
    pub in_run_sweep_interval_secs: u64,
    pub findings: Vec<ActionMonitorFinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_reason: Option<String>,
}

/// Whether an in-run sweep is due under the R5 30-minute cadence.
pub fn is_in_run_sweep_due(
    last_sweep_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    interval: Duration,
) -> bool {
    let Some(previous) = last_sweep_at else {
        return true;
    };
    let elapsed = (now - previous).num_seconds();
    elapsed >= interval.as_secs() as i64
}

/// Load the current monitor status snapshot from `<state-dir>`.
///
/// Promotion is allowed ONLY when `post_run_state == PostRunReviewState::Passed`
/// (completed post-run review with zero serious findings and full coverage).
#[cfg(test)]
pub fn load_status(state_dir: &Path, session_id: &str) -> io::Result<ActionMonitorStatus> {
    let bookmark = scheduler::load_session_state(state_dir, session_id)?;
    let epoch = bookmark.completion_epoch;
    status_from_bookmark(state_dir, state_dir, bookmark, epoch, true, true)
}

/// Read only app-data authority and require a current terminal completion epoch.
pub(crate) fn load_current_status(
    evidence: &Path,
    authority: &Path,
    session_id: &str,
    epoch: Option<DateTime<Utc>>,
    verify_pass: impl FnOnce(&scheduler::MonitorSessionState) -> bool,
) -> io::Result<ActionMonitorStatus> {
    let bookmark = scheduler::load_session_state(authority, session_id)?;
    let pass_current =
        bookmark.post_run_state != PostRunReviewState::Passed || verify_pass(&bookmark);
    status_from_bookmark(evidence, authority, bookmark, epoch, false, pass_current)
}

fn status_from_bookmark(
    evidence: &Path,
    authority: &Path,
    bookmark: scheduler::MonitorSessionState,
    epoch: Option<DateTime<Utc>>,
    allow_fixture_epoch: bool,
    pass_current: bool,
) -> io::Result<ActionMonitorStatus> {
    let session_id = bookmark.session_id;
    let current = (epoch.is_some() || allow_fixture_epoch) && bookmark.completion_epoch == epoch;
    let promotion_block = if current {
        read_promotion_block(authority)?.filter(|flag| flag.completion_epoch == epoch)
    } else {
        None
    };
    let findings = read_findings(authority)?;
    let start_receipt_gaps = read_start_receipt_gaps(evidence, DEFAULT_RECEIPT_DEADLINE)?;
    let serious_count = findings
        .iter()
        .filter(|f| {
            current
                && f.session == session_id
                && f.cadence == MonitorCadence::PostRunBlocking
                && f.completion_epoch == epoch
                && f.severity == FindingSeverity::Serious
        })
        .count();
    let post_run_state = if !current {
        PostRunReviewState::Pending
    } else if matches!(
        bookmark.post_run_state,
        PostRunReviewState::Unreviewable | PostRunReviewState::Skipped
    ) {
        bookmark.post_run_state
    } else if serious_count != 0 || promotion_block.as_ref().is_some_and(|flag| flag.blocked) {
        PostRunReviewState::Failed
    } else if bookmark.post_run_state == PostRunReviewState::Passed
        && (!pass_current || has_pending_start_receipts(evidence).unwrap_or(true))
    {
        PostRunReviewState::Pending
    } else {
        bookmark.post_run_state
    };
    let promotion_allowed = post_run_state == PostRunReviewState::Passed;

    Ok(ActionMonitorStatus {
        session_id,
        post_run_state,
        promotion_allowed,
        promotion_blocked: !promotion_allowed,
        promotion_block,
        findings_count: findings.len(),
        serious_count,
        start_receipt_gap_count: start_receipt_gaps.len(),
        in_run_sweep_interval_secs: IN_RUN_SWEEP_INTERVAL.as_secs(),
        findings,
        retry_reason: bookmark.retry_reason.filter(|_| current),
    })
}

/// E-10: during a post-run blocking sweep, wait up to `deadline` for any
/// in-flight start receipts to clear before rescanning with zero grace.
pub(crate) async fn wait_for_pending_receipts_async(state_dir: &Path, deadline: Duration) {
    let start = std::time::Instant::now();
    while has_pending_start_receipts(state_dir).unwrap_or(false) && start.elapsed() < deadline {
        let remaining = deadline.saturating_sub(start.elapsed());
        tokio::time::sleep(remaining.min(RECEIPT_WAIT_POLL_INTERVAL)).await;
    }
}

#[cfg(test)]
fn wait_for_pending_receipts_blocking(state_dir: &Path, deadline: Duration) {
    let start = std::time::Instant::now();
    while has_pending_start_receipts(state_dir).unwrap_or(false) && start.elapsed() < deadline {
        let remaining = deadline.saturating_sub(start.elapsed());
        std::thread::sleep(remaining.min(RECEIPT_WAIT_POLL_INTERVAL));
    }
}

/// Partition actions across non-acting vendors; on `NoNonActingVendor`, record an
/// explicit `ReviewerUnavailable` finding and flag `unreviewable = true` (E-6).
pub(crate) fn assign_partitions_or_record_unavailable(
    options: &SweepOptions,
    actions: &[vendor::ReviewAction],
    findings: &mut Vec<ActionMonitorFinding>,
) -> (Vec<MonitorPartition>, bool) {
    match assign_partitions(actions, &options.available_reviewers) {
        Ok(parts) => (parts, false),
        Err(err) => {
            findings.push(build_finding(
                &options.session_id,
                FindingSeverity::Serious,
                FindingCategory::ReviewerUnavailable,
                "action-monitor",
                "unknown",
                UNASSIGNED_REVIEWER,
                "No non-acting reviewer vendor available (unreviewable coverage)",
                err.to_string(),
                options.cadence,
            ));
            (Vec::new(), true)
        }
    }
}

/// Classify the post-run review state from findings and unreviewable status.
/// Never returns `Passed` if any start receipt is still pending on disk (E-10).
pub(crate) fn classify_post_run_state(
    state_dir: &Path,
    cadence: MonitorCadence,
    unreviewable: bool,
    existing_block: bool,
    findings: &[ActionMonitorFinding],
) -> PostRunReviewState {
    match cadence {
        MonitorCadence::InRunReportOnly => PostRunReviewState::Pending,
        MonitorCadence::PostRunBlocking => {
            if unreviewable {
                PostRunReviewState::Unreviewable
            } else if findings
                .iter()
                .any(|f| f.severity == FindingSeverity::Serious)
                || existing_block
                || has_pending_start_receipts(state_dir).unwrap_or(true)
            {
                PostRunReviewState::Failed
            } else {
                PostRunReviewState::Passed
            }
        }
    }
}

/// Collect and deterministically reconcile guard rows, start-receipt gaps,
/// canonical app-data feeds, raw transcripts/rollouts, coordination logs,
/// and extra observations without persisting.
pub(crate) fn collect_reconcile_only(
    state_dir: &Path,
    options: &SweepOptions,
) -> Result<ReconcileReport, String> {
    let mut failures = Vec::new();
    let guard = evidence_or_default(read_guard_ledger(state_dir), &mut failures, "guard ledger");
    let effective_receipt_deadline = match options.cadence {
        MonitorCadence::PostRunBlocking => Duration::ZERO,
        MonitorCadence::InRunReportOnly => options.receipt_deadline,
    };
    let receipt_gaps = evidence_or_default(
        read_start_receipt_gaps(state_dir, effective_receipt_deadline),
        &mut failures,
        "guard start receipts",
    );
    let mut seat_vendors = options.known_seat_vendors.clone();
    for row in &guard.rows {
        if let Some(vendor) = Vendor::parse(&row.vendor) {
            seat_vendors.entry(row.seat.clone()).or_insert(vendor);
        }
    }

    let (mut observed, invalid_transcripts, incomplete_children) =
        collect_transcript_evidence(state_dir, options, &seat_vendors, &mut failures);

    #[cfg(test)]
    for (seat, path) in &options.raw_codex_rollouts {
        observed.extend(
            schema::read_raw_codex_rollout(path, seat)
                .map_err(|e| format!("read raw codex fixture: {e}"))?,
        );
    }
    let coord_entries = evidence_or_default(
        read_coordination_log(state_dir, options.storage_coordination_log.as_deref()),
        &mut failures,
        "coordination log",
    );
    observed.extend(coordination_observed_actions(&coord_entries, &seat_vendors));
    observed.extend(options.extra_observed.iter().cloned());

    let config = ReconcileConfig {
        session_id: options.session_id.clone(),
        cadence: options.cadence,
        known_seat_vendors: seat_vendors,
        guard_cursor: options.in_run_guard_cursor,
        reviewed_disabled_actions: options.reviewed_disabled_actions.clone(),
    };
    let mut report = reconcile_session(&guard, &receipt_gaps, &observed, &config);
    if options.cadence == MonitorCadence::PostRunBlocking {
        failures.sort_unstable();
        report.evidence_digest = evidence_digest(
            &guard,
            &receipt_gaps,
            &observed,
            &invalid_transcripts,
            &incomplete_children,
            &failures,
        )?;
        record_post_run_coverage(options, &config, &guard, incomplete_children, &mut report);
    }
    for (seat, vendor) in invalid_transcripts {
        report.findings.push(unavailable_evidence(
            options,
            &seat,
            vendor.as_str(),
            "raw transcript, rollout binding or verified protocol journal",
        ));
    }
    for (seat, source) in failures {
        let vendor = config
            .known_seat_vendors
            .get(&seat)
            .map(|vendor| vendor.as_str())
            .unwrap_or("unknown");
        report
            .findings
            .push(unavailable_evidence(options, &seat, vendor, source));
    }
    Ok(report)
}

fn record_post_run_coverage(
    options: &SweepOptions,
    config: &ReconcileConfig,
    guard: &schema::GuardLedgerSnapshot,
    incomplete_children: Vec<(String, Vendor)>,
    report: &mut ReconcileReport,
) {
    record_incomplete_antigravity_coverage(options, config, report);
    record_unsupported_vendor_coverage(options, guard, report);
    if options.prior_completion_unreadable {
        report.findings.push(build_finding(
            &options.session_id,
            FindingSeverity::Warning,
            FindingCategory::LedgerGap,
            "action-monitor",
            "unknown",
            storage::DETERMINISTIC_REVIEWER,
            "The previous session completion record was unreadable",
            "source=session.json",
            options.cadence,
        ));
    }
    for seat in incomplete_children {
        report.coverage_incomplete = true;
        report.findings.push(unavailable_evidence(
            options,
            &seat.0,
            seat.1.as_str(),
            match seat.1 {
                Vendor::Claude => "Claude subagent tool-event coverage",
                _ => "Codex subagent tool-event coverage",
            },
        ));
    }
}

fn record_incomplete_antigravity_coverage(
    options: &SweepOptions,
    config: &ReconcileConfig,
    report: &mut ReconcileReport,
) {
    let mut agy_seats: Vec<_> = config
        .known_seat_vendors
        .iter()
        .filter_map(|(seat, vendor)| (*vendor == Vendor::Agy).then_some(seat))
        .collect();
    agy_seats.sort_unstable();
    for seat in agy_seats {
        report.coverage_incomplete = true;
        report.findings.push(unavailable_evidence(
            options,
            seat,
            Vendor::Agy.as_str(),
            "no independent Antigravity tool-event source",
        ));
    }
}

fn record_unsupported_vendor_coverage(
    options: &SweepOptions,
    guard: &schema::GuardLedgerSnapshot,
    report: &mut ReconcileReport,
) {
    let unsupported = options
        .unsupported_seats
        .iter()
        .map(String::as_str)
        .chain(guard.rows.iter().filter_map(|row| {
            (row.session == options.session_id && Vendor::parse(&row.vendor).is_none())
                .then_some(row.seat.as_str())
        }))
        .map(|seat| reconcile::normalize_seat(&options.session_id, seat))
        .collect::<std::collections::BTreeSet<_>>();
    for seat in unsupported {
        report.coverage_incomplete = true;
        report.findings.push(unavailable_evidence(
            options,
            &seat,
            "unknown",
            "unsupported vendor",
        ));
    }
}

fn evidence_digest(
    guard: &schema::GuardLedgerSnapshot,
    receipt_gaps: &[schema::StartReceiptGap],
    observed: &[ObservedAction],
    invalid_transcripts: &[(String, Vendor)],
    incomplete_children: &[(String, Vendor)],
    failures: &[(String, &'static str)],
) -> Result<[u8; 32], String> {
    let mut receipt_ids: Vec<_> = receipt_gaps
        .iter()
        .map(|gap| (&gap.receipt_id, &gap.seat))
        .collect();
    receipt_ids.sort_unstable();
    let snapshot = serde_json::to_vec(&(
        &guard.rows,
        guard.malformed_lines,
        guard.unexpected_surface_lines,
        &receipt_ids,
        observed,
        invalid_transcripts,
        incomplete_children,
        failures,
    ))
    .map_err(|error| format!("Digest action monitor evidence: {error}"))?;
    Ok(Sha256::digest(snapshot).into())
}

fn collect_transcript_evidence(
    state_dir: &Path,
    options: &SweepOptions,
    seat_vendors: &HashMap<String, Vendor>,
    failures: &mut Vec<(String, &'static str)>,
) -> (
    Vec<ObservedAction>,
    Vec<(String, Vendor)>,
    Vec<(String, Vendor)>,
) {
    let feed = collect_agent_feeds(state_dir, options, seat_vendors, failures);
    let mut observed = feed.actions;
    let verified_codex = feed.verified_codex;
    let mut invalid_transcripts = feed
        .invalid_bindings
        .into_iter()
        .map(|seat| (seat, Vendor::Codex))
        .collect::<Vec<_>>();
    failures.extend(
        feed.unreadable_feeds
            .into_iter()
            .map(|seat| (seat, "agent feed journal")),
    );
    let mut incomplete_children: Vec<_> = feed
        .incomplete_children
        .into_iter()
        .map(|seat| (seat, Vendor::Codex))
        .collect();
    for (seat, path) in &options.raw_claude_transcripts {
        match claude_evidence::read_transcript_tree(path, seat) {
            Ok((actions, incomplete)) => {
                observed.extend(actions);
                if incomplete {
                    incomplete_children.push((seat.clone(), Vendor::Claude));
                }
            }
            Err(_) => invalid_transcripts.push((seat.clone(), Vendor::Claude)),
        }
    }
    invalid_transcripts.extend(
        options
            .invalid_transcript_seats
            .iter()
            .cloned()
            .map(|seat| (seat, Vendor::Claude)),
    );
    for (seat, vendor) in &options.known_seat_vendors {
        if *vendor == Vendor::Codex && !verified_codex.contains(seat) {
            invalid_transcripts.push((seat.clone(), *vendor));
        }
    }
    invalid_transcripts.sort_unstable();
    invalid_transcripts.dedup();

    incomplete_children.sort_unstable();
    (observed, invalid_transcripts, incomplete_children)
}

fn collect_agent_feeds(
    state_dir: &Path,
    options: &SweepOptions,
    seat_vendors: &HashMap<String, Vendor>,
    failures: &mut Vec<(String, &'static str)>,
) -> schema::AgentFeedEvidence {
    let app_data = options.app_data_session_dir.as_deref();
    let mut evidence = schema::AgentFeedEvidence::default();
    for dir in app_data
        .into_iter()
        .chain(std::iter::once(state_dir).filter(|dir| Some(*dir) != app_data))
    {
        let feed = evidence_or_default(
            schema::read_agent_feed_actions(
                dir,
                seat_vendors,
                Some(dir) == app_data,
                options.codex_rollout_root.as_deref(),
                &options.codex_seats,
            ),
            failures,
            "agent feed directory",
        );
        evidence.actions.extend(feed.actions);
        evidence.invalid_bindings.extend(feed.invalid_bindings);
        evidence.verified_codex.extend(feed.verified_codex);
        evidence
            .incomplete_children
            .extend(feed.incomplete_children);
        evidence.unreadable_feeds.extend(feed.unreadable_feeds);
    }
    evidence
}

fn evidence_or_default<T: Default>(
    result: io::Result<T>,
    failures: &mut Vec<(String, &'static str)>,
    source: &'static str,
) -> T {
    match result {
        Ok(evidence) => evidence,
        Err(_) => {
            failures.push(("unknown".into(), source));
            T::default()
        }
    }
}

fn unavailable_evidence(
    options: &SweepOptions,
    seat: &str,
    vendor: &str,
    source: &str,
) -> ActionMonitorFinding {
    build_finding(
        &options.session_id,
        FindingSeverity::Serious,
        FindingCategory::MonitoringTampering,
        seat,
        vendor,
        storage::DETERMINISTIC_REVIEWER,
        format!("Action monitor evidence unavailable ({source})"),
        "Evidence could not be read or verified",
        options.cadence,
    )
}

/// Run a deterministic sweep over `<state-dir>`, persisting deterministic
/// findings even when reviewer vendor assignment is unavailable (E-6).
#[cfg(test)]
pub fn run_sweep(
    state_dir: &Path,
    options: &SweepOptions,
    notifier: &OperatorNotifier<'_>,
) -> Result<SweepOutcome, String> {
    if options.cadence == MonitorCadence::PostRunBlocking {
        wait_for_pending_receipts_blocking(state_dir, options.receipt_deadline);
    }
    let mut reconcile = collect_reconcile_only(state_dir, options)?;
    let (partitions, unreviewable) = assign_partitions_or_record_unavailable(
        options,
        &reconcile.review_actions,
        &mut reconcile.findings,
    );

    let promotion_block = persist_and_notify(
        state_dir,
        &options.session_id,
        &reconcile.findings,
        options.cadence,
        notifier,
    )
    .map_err(|e| format!("persist monitor findings: {e}"))?;

    let post_run_state = classify_post_run_state(
        state_dir,
        options.cadence,
        unreviewable,
        promotion_block.is_some(),
        &reconcile.findings,
    );

    if options.cadence == MonitorCadence::PostRunBlocking {
        if let Ok(mut bookmark) = scheduler::load_session_state(state_dir, &options.session_id) {
            bookmark.post_run_state = post_run_state;
            bookmark.post_run_completed_at = Some(Utc::now());
            let _ = scheduler::save_session_state(state_dir, &bookmark);
        }
    }

    Ok(SweepOutcome {
        partitions,
        reconcile,
        post_run_state,
        promotion_block,
    })
}

/// Record a single externally produced or seeded finding, updating the
/// promotion-block flag and notifying the operator on `serious`.
pub fn record_finding(
    state_dir: &Path,
    finding: ActionMonitorFinding,
    notifier: &OperatorNotifier<'_>,
) -> io::Result<Option<PromotionBlockFlag>> {
    let session = finding.session.clone();
    let cadence = finding.cadence;
    persist_and_notify(state_dir, &session, &[finding], cadence, notifier)
}
