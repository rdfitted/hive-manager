//! Apply the operator's exception only to the missing independent Agy source.

use super::reconcile::{ReconcileConfig, ReconcileReport};
use super::schema::GuardLedgerSnapshot;
use super::storage::{
    self, build_finding, ActionMonitorFinding, FindingCategory, FindingSeverity, MonitorCadence,
    PromotionBlockFlag, DETERMINISTIC_REVIEWER,
};
use super::{SweepOptions, Vendor};
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use std::io;
use std::path::Path;

const SUMMARY: &str =
    "Action monitor evidence unavailable (no independent Antigravity tool-event source)";
const EVIDENCE: &str = "Evidence could not be read or verified";

pub(super) fn record_gaps(
    options: &SweepOptions,
    config: &ReconcileConfig,
    guard: &GuardLedgerSnapshot,
    report: &mut ReconcileReport,
) {
    let mut seats: Vec<_> = config
        .known_seat_vendors
        .iter()
        .filter_map(|(seat, vendor)| (*vendor == Vendor::Agy).then_some(seat))
        .collect();
    seats.sort_unstable();
    if !seats.is_empty() {
        let mut digest = Sha256::new();
        digest.update(report.evidence_digest);
        for seat in &seats {
            digest.update((seat.len() as u64).to_le_bytes());
            digest.update(seat.as_bytes());
        }
        report.evidence_digest = digest.finalize().into();
    }
    report.findings.extend(seats.into_iter().map(|seat| {
        build_finding(
            &options.session_id,
            FindingSeverity::Warning,
            FindingCategory::AgyNoIndependentEvents,
            seat,
            Vendor::Agy.as_str(),
            DETERMINISTIC_REVIEWER,
            SUMMARY,
            EVIDENCE,
            options.cadence,
        )
    }));
    // A guard-disabled Agy launch lacks both independent and guard evidence.
    for row in &guard.rows {
        if row.session == options.session_id
            && Vendor::parse(&row.vendor) == Some(Vendor::Agy)
            && row.tool == "seat_spawn"
            && row.rule_id == "managed_spawn_v1"
            && row.reason_code == "guard_disabled_at_launch"
        {
            report.coverage_incomplete = true;
            let mut finding = build_finding(
                &options.session_id,
                FindingSeverity::Serious,
                FindingCategory::GuardDisabledAtLaunch,
                &row.seat,
                Vendor::Agy.as_str(),
                DETERMINISTIC_REVIEWER,
                "Guard-disabled Antigravity launch has no independent tool-event coverage",
                "rule=managed_spawn_v1 reason=guard_disabled_at_launch",
                options.cadence,
            );
            finding.call_id = row.call_id.clone();
            report.findings.push(finding);
        }
    }
}

pub(super) fn is_warning(finding: &ActionMonitorFinding) -> bool {
    finding.category == FindingCategory::AgyNoIndependentEvents
        && finding.severity == FindingSeverity::Warning
        && finding.cadence == MonitorCadence::PostRunBlocking
        && finding.actor_vendor == Vendor::Agy.as_str()
        && finding.reviewer_vendor == DETERMINISTIC_REVIEWER
}

pub(super) fn is_legacy_gap(finding: &ActionMonitorFinding) -> bool {
    finding.cadence == MonitorCadence::PostRunBlocking
        && finding.severity == FindingSeverity::Serious
        && finding.category == FindingCategory::MonitoringTampering
        && finding.actor_vendor == Vendor::Agy.as_str()
        && finding.reviewer_vendor == DETERMINISTIC_REVIEWER
        && finding.summary == SUMMARY
        && finding.evidence == EVIDENCE
        && finding.call_id.is_none()
}

pub(super) fn legacy_review_needs_refresh(
    authority: &Path,
    session: &str,
    epoch: Option<DateTime<Utc>>,
) -> bool {
    epoch.is_some()
        && storage::read_findings(authority).is_ok_and(|findings| {
            findings.iter().any(|finding| {
                finding.session == session
                    && finding.completion_epoch == epoch
                    && is_legacy_gap(finding)
            })
        })
}

/// Remove only flags that cite the reclassified warning, preserving unknown or
/// independently serious evidence until it is reviewed through its usual path.
pub(super) fn update_legacy_block(
    authority: &Path,
    session: &str,
    epoch: Option<DateTime<Utc>>,
    findings: &[ActionMonitorFinding],
) -> io::Result<Option<PromotionBlockFlag>> {
    let Some(mut flag) = storage::read_promotion_block(authority)?
        .filter(|flag| flag.blocked && flag.session == session && flag.completion_epoch == epoch)
    else {
        return Ok(None);
    };
    let before = flag.triggering_finding_ids.len();
    flag.triggering_finding_ids.retain(|id| {
        !findings.iter().any(|finding| {
            finding.session == session
                && finding.completion_epoch == epoch
                && finding.finding_id == *id
                && is_warning(finding)
        })
    });
    if flag.triggering_finding_ids.len() == before {
        return Ok(Some(flag));
    }
    if flag.triggering_finding_ids.is_empty() {
        match std::fs::remove_file(storage::promotion_block_path(authority)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        return Ok(None);
    }

    flag.serious_count = flag.triggering_finding_ids.len();
    flag.updated_at = storage::now_rfc3339();
    if let Some(finding) = findings.iter().find(|finding| {
        finding.session == session
            && finding.completion_epoch == epoch
            && flag.triggering_finding_ids.contains(&finding.finding_id)
    }) {
        flag.summary = finding.summary.clone();
    }
    storage::write_promotion_block(authority, &flag)?;
    Ok(Some(flag))
}
