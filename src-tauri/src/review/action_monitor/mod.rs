//! Vendor-diverse offline action monitor (epic #484, Lane E, R5).
//!
//! Reads `<state-dir>/judgments/tool-guard.jsonl` strictly by schema (I-A3),
//! consumes start-receipt gap counters from `judgments/tool-guard-started/`,
//! reconciles against `coordination.log`, agent feeds, and raw transcripts,
//! partitions actions so no vendor ever reviews its own actions (R5), builds
//! windowless read-only monitor invocations, persists `hive.action-monitor.finding`
//! rows, notifies the operator on `serious` findings, and sets the session
//! promotion-block flag (`action-monitor-blocked.json`) readable over HTTP.

pub mod reconcile;
pub mod schema;
pub mod spawner;
pub mod storage;
pub mod vendor;

#[cfg(test)]
mod tests;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use reconcile::{
    reconcile_session, ReconcileConfig, ReconcileReport, SeatScope, DEFAULT_MATCH_TOLERANCE,
    DEFAULT_RECEIPT_DEADLINE,
};
pub use schema::{
    coordination_observed_actions, read_agent_feed_actions, read_coordination_log,
    read_guard_ledger, read_start_receipt_gaps, ObservedAction,
};
pub use storage::{
    persist_and_notify, read_findings, read_promotion_block, ActionMonitorFinding,
    FindingSeverity, MonitorCadence, OperatorNotifier, PromotionBlockFlag,
};
pub use vendor::{assign_partitions, MonitorPartition, Vendor};

/// In-run sweep cadence per R5 (every 30 minutes, report-only).
pub const IN_RUN_SWEEP_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// Input options for running an action-monitor sweep over a session state dir.
#[derive(Clone, Debug)]
pub struct SweepOptions {
    pub session_id: String,
    pub available_reviewers: Vec<Vendor>,
    pub cadence: MonitorCadence,
    pub receipt_deadline: Duration,
    pub match_tolerance: Duration,
    pub seat_scopes: HashMap<String, SeatScope>,
    pub extra_observed: Vec<ObservedAction>,
    /// Optional explicit path to SessionStorage's app-data `coordination/coordination.log`
    /// (separate from `<state-dir>/coordination.log`, which is always read).
    pub storage_coordination_log: Option<PathBuf>,
}

impl SweepOptions {
    pub fn post_run(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            available_reviewers: Vendor::ALL.to_vec(),
            cadence: MonitorCadence::PostRunBlocking,
            receipt_deadline: DEFAULT_RECEIPT_DEADLINE,
            match_tolerance: DEFAULT_MATCH_TOLERANCE,
            seat_scopes: HashMap::new(),
            extra_observed: Vec::new(),
            storage_coordination_log: None,
        }
    }

    pub fn in_run_report_only(session_id: impl Into<String>) -> Self {
        Self {
            cadence: MonitorCadence::InRunReportOnly,
            ..Self::post_run(session_id)
        }
    }
}

/// Summary returned after an action-monitor sweep completes.
#[derive(Clone, Debug)]
pub struct SweepOutcome {
    pub partitions: Vec<MonitorPartition>,
    pub reconcile: ReconcileReport,
    pub promotion_block: Option<PromotionBlockFlag>,
}

/// Snapshot returned by the HTTP status handler (`GET /api/sessions/{id}/action-monitor`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ActionMonitorStatus {
    pub session_id: String,
    pub promotion_blocked: bool,
    pub promotion_block: Option<PromotionBlockFlag>,
    pub findings_count: usize,
    pub serious_count: usize,
    pub start_receipt_gap_count: usize,
    pub in_run_sweep_interval_secs: u64,
    pub findings: Vec<ActionMonitorFinding>,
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

/// Load the current monitor status snapshot (promotion-block flag, findings,
/// and live start-receipt gap count) from `<state-dir>`.
pub fn load_status(state_dir: &Path, session_id: &str) -> io::Result<ActionMonitorStatus> {
    let promotion_block = read_promotion_block(state_dir)?;
    let findings = read_findings(state_dir)?;
    let start_receipt_gaps = read_start_receipt_gaps(state_dir, DEFAULT_RECEIPT_DEADLINE)?;
    let serious_count = findings
        .iter()
        .filter(|f| f.severity == FindingSeverity::Serious)
        .count();
    let promotion_blocked = promotion_block.as_ref().is_some_and(|flag| flag.blocked);
    Ok(ActionMonitorStatus {
        session_id: session_id.to_string(),
        promotion_blocked,
        promotion_block,
        findings_count: findings.len(),
        serious_count,
        start_receipt_gap_count: start_receipt_gaps.len(),
        in_run_sweep_interval_secs: IN_RUN_SWEEP_INTERVAL.as_secs(),
        findings,
    })
}

/// Run a deterministic sweep over `<state-dir>`:
/// 1. Parse `judgments/tool-guard.jsonl` by schema and read unresolved start receipts.
/// 2. Collect supplementary actions from `agent-feeds/*.jsonl`, `coordination.log`,
///    and any caller-supplied transcript observations.
/// 3. Reconcile gaps and run deterministic threat-model detectors.
/// 4. Partition review actions by actor vendor so no vendor reviews itself (R5).
/// 5. Persist `hive.action-monitor.finding` rows, notify operator on `serious`,
///    and set `action-monitor-blocked.json` when running in post-run blocking mode.
pub fn run_sweep(
    state_dir: &Path,
    options: &SweepOptions,
    notifier: &OperatorNotifier<'_>,
) -> Result<SweepOutcome, String> {
    let guard = read_guard_ledger(state_dir).map_err(|e| format!("read guard ledger: {e}"))?;
    let receipt_gaps = read_start_receipt_gaps(state_dir, options.receipt_deadline)
        .map_err(|e| format!("read start receipt gaps: {e}"))?;

    let mut seat_vendors = HashMap::new();
    for row in &guard.rows {
        if let Some(vendor) = Vendor::parse(&row.vendor) {
            seat_vendors.entry(row.seat.clone()).or_insert(vendor);
        }
    }

    let mut observed = read_agent_feed_actions(state_dir, &seat_vendors)
        .map_err(|e| format!("read agent feeds: {e}"))?;
    let coord_entries =
        read_coordination_log(state_dir, options.storage_coordination_log.as_deref())
            .map_err(|e| format!("read coordination log: {e}"))?;
    observed.extend(coordination_observed_actions(&coord_entries, &seat_vendors));
    observed.extend(options.extra_observed.iter().cloned());

    let default_reviewer = options
        .available_reviewers
        .first()
        .copied()
        .unwrap_or(Vendor::Claude);
    let config = ReconcileConfig {
        session_id: options.session_id.clone(),
        reviewer_vendor: default_reviewer,
        cadence: options.cadence,
        match_tolerance: options.match_tolerance,
        seat_scopes: options.seat_scopes.clone(),
    };

    let reconcile = reconcile_session(&guard, &receipt_gaps, &observed, &config);
    let partitions = assign_partitions(&reconcile.review_actions, &options.available_reviewers)
        .map_err(|e| e.to_string())?;

    let promotion_block = persist_and_notify(
        state_dir,
        &options.session_id,
        &reconcile.findings,
        options.cadence,
        notifier,
    )
    .map_err(|e| format!("persist monitor findings: {e}"))?;

    Ok(SweepOutcome {
        partitions,
        reconcile,
        promotion_block,
    })
}

/// Record a single externally produced or seeded finding (for example from a
/// read-only monitor CLI run), updating the promotion-block flag and notifying
/// the operator when `severity == FindingSeverity::Serious`.
pub fn record_finding(
    state_dir: &Path,
    finding: ActionMonitorFinding,
    notifier: &OperatorNotifier<'_>,
) -> io::Result<Option<PromotionBlockFlag>> {
    let session = finding.session.clone();
    let cadence = finding.cadence;
    persist_and_notify(state_dir, &session, &[finding], cadence, notifier)
}
