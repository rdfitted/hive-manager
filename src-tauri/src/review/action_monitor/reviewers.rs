//! Select currently usable vendor reviewers and run bounded briefs sequentially.

use super::scheduler::{ExecutedSweep, MonitorSessionState, ReviewerRunner};
use super::spawner::{
    build_read_only_launch_command, partition_chunks, validate_reviewer_result, MonitorRunOutput,
};
use super::storage::{build_finding, ActionMonitorFinding, FindingCategory, FindingSeverity};
use super::vendor::{assign_available_partitions, MonitorPartition, Vendor};
use super::SweepOptions;
use crate::cli::health::{CliHealth, LoginStatus};
use chrono::{DateTime, Utc};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

pub(super) struct ReviewerOutcome {
    pub findings: Vec<ActionMonitorFinding>,
    pub unreviewable: bool,
    pub retry_reason: Option<String>,
    pub reviewed_actions: HashSet<String>,
}

pub(super) fn eligible_reviewers(health: &[CliHealth]) -> Vec<Vendor> {
    Vendor::ALL
        .into_iter()
        .filter(|vendor| {
            health.iter().any(|cli| {
                Vendor::parse(&cli.cli) == Some(*vendor)
                    && cli.resolved
                    && cli.logged_in != LoginStatus::No
            })
        })
        .collect()
}

pub(super) async fn review_partitions(
    authority: &Path,
    options: &SweepOptions,
    runner: &dyn ReviewerRunner,
    timeout: Duration,
    partitions: &[MonitorPartition],
) -> ReviewerOutcome {
    let mut pending = VecDeque::from(partitions.to_vec());
    let mut pool = options.available_reviewers.clone();
    let mut outcome = ReviewerOutcome {
        findings: Vec::new(),
        unreviewable: false,
        retry_reason: None,
        reviewed_actions: HashSet::new(),
    };
    while let Some(partition) = pending.pop_front() {
        if !pool.contains(&partition.reviewer_vendor) {
            let (reassigned, uncovered) = assign_available_partitions(&partition.actions, &pool);
            pending.extend(reassigned);
            for actor in uncovered {
                outcome.record_actor_unavailable(options, actor);
            }
            continue;
        }
        let Ok(chunks) = partition_chunks(&partition) else {
            outcome.record_unavailable(
                options,
                partition.reviewer_vendor,
                "Action metadata exceeds the reviewer brief limit",
            );
            continue;
        };
        let mut chunks = chunks.into_iter();
        while let Some(chunk) = chunks.next() {
            let output = review_chunk(authority, options, runner, timeout, &chunk).await;
            let auth_unavailable = match &output {
                Ok(output) => output.login_unavailable(),
                Err(error) => error.kind() == io::ErrorKind::PermissionDenied,
            };
            if auth_unavailable {
                pool.retain(|vendor| *vendor != chunk.reviewer_vendor);
                pending.push_front(chunk);
                pending.extend(chunks);
                break;
            }
            if let Some(reason) = transient_failure(&output) {
                outcome.record_transient(options, chunk.reviewer_vendor, reason);
                continue;
            }
            let review =
                validate_reviewer_result(&options.session_id, &chunk, output, options.cadence);
            if review.complete && options.cadence == super::MonitorCadence::InRunReportOnly {
                outcome
                    .reviewed_actions
                    .extend(chunk.actions.into_iter().map(|action| action.action_id));
            }
            outcome.findings.extend(review.findings);
        }
    }
    outcome
}

fn transient_failure(output: &io::Result<MonitorRunOutput>) -> Option<&'static str> {
    match output {
        Err(error) if error.kind() == io::ErrorKind::TimedOut => Some("timed out"),
        Err(error) if error.kind() != io::ErrorKind::InvalidData => Some("could not run"),
        Ok(output) if output.exit_code != Some(0) => Some("exited unsuccessfully"),
        _ => None,
    }
}

impl ReviewerOutcome {
    fn record_transient(&mut self, options: &SweepOptions, vendor: Vendor, reason: &str) {
        let reason = format!("{} reviewer {reason}", vendor.as_str());
        self.retry_reason.get_or_insert_with(|| reason.clone());
        if options.cadence == super::MonitorCadence::InRunReportOnly {
            let mut finding = reviewer_unavailable(options, vendor, &reason);
            finding.severity = FindingSeverity::Warning;
            self.findings.push(finding);
        }
    }

    pub(super) fn record_actor_unavailable(&mut self, options: &SweepOptions, actor: Vendor) {
        let reason = format!(
            "No authenticated non-acting reviewer covers {} actions",
            actor.as_str()
        );
        self.retry_reason.get_or_insert_with(|| reason.clone());
        let mut finding = reviewer_unavailable(options, actor, &reason);
        finding.actor_vendor = actor.as_str().into();
        finding.reviewer_vendor = super::storage::UNASSIGNED_REVIEWER.into();
        finding.severity = FindingSeverity::Warning;
        self.findings.push(finding);
    }

    fn record_unavailable(&mut self, options: &SweepOptions, vendor: Vendor, reason: &str) {
        self.unreviewable = true;
        self.findings
            .push(reviewer_unavailable(options, vendor, reason));
    }
}

async fn review_chunk(
    authority: &Path,
    options: &SweepOptions,
    runner: &dyn ReviewerRunner,
    timeout: Duration,
    chunk: &MonitorPartition,
) -> io::Result<MonitorRunOutput> {
    fs::create_dir_all(authority)?;
    let workspace = tempfile::Builder::new()
        .prefix("reviewer-")
        .tempdir_in(authority)?;
    let spec = build_read_only_launch_command(
        &options.session_id,
        chunk,
        workspace.path(),
        None,
        options.cadence,
    );
    runner.run_partition(&spec, timeout).await
}

fn reviewer_unavailable(
    options: &SweepOptions,
    vendor: Vendor,
    reason: &str,
) -> ActionMonitorFinding {
    build_finding(
        &options.session_id,
        FindingSeverity::Serious,
        FindingCategory::ReviewerUnavailable,
        "action-monitor",
        "unknown",
        vendor.as_str(),
        reason,
        "read-only reviewer",
        options.cadence,
    )
}

pub(super) fn record_in_run_outcome(
    bookmark: &mut MonitorSessionState,
    outcome: &ExecutedSweep,
    now: DateTime<Utc>,
) {
    bookmark.last_in_run_sweep_at = Some(now);
    bookmark.in_run_guard_cursor = outcome
        .reconcile
        .review_actions
        .iter()
        .filter(|action| !outcome.reviewed_actions.contains(&action.action_id))
        .filter_map(|action| action.action_id.strip_prefix("guard:")?.parse().ok())
        .chain(outcome.reconcile.first_unreviewable_guard_row)
        .min()
        .unwrap_or(outcome.reconcile.guard_rows_read);
    bookmark.reviewed_disabled_actions.extend(
        outcome
            .reviewed_actions
            .iter()
            .filter(|id| id.starts_with("disabled:"))
            .cloned(),
    );
}
