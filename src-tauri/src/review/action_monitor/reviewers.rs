//! Select currently usable vendor reviewers and run bounded briefs sequentially.

use super::scheduler::ReviewerRunner;
use super::spawner::{
    build_read_only_launch_command, partition_chunks, validate_reviewer_result, MonitorRunOutput,
};
use super::storage::{build_finding, ActionMonitorFinding, FindingCategory, FindingSeverity};
use super::vendor::{assign_partitions, MonitorPartition, Vendor};
use super::SweepOptions;
use crate::cli::health::{CliHealth, LoginStatus};
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

pub(super) struct ReviewerOutcome {
    pub findings: Vec<ActionMonitorFinding>,
    pub unreviewable: bool,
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
    };
    while let Some(partition) = pending.pop_front() {
        if !pool.contains(&partition.reviewer_vendor) {
            match assign_partitions(&partition.actions, &pool) {
                Ok(reassigned) => pending.extend(reassigned),
                Err(_) => outcome.record_unavailable(
                    options,
                    partition.reviewer_vendor,
                    "No authenticated non-acting reviewer covers these actions",
                ),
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
            outcome.findings.extend(validate_reviewer_result(
                &options.session_id,
                &chunk,
                output,
                options.cadence,
            ));
        }
    }
    outcome
}

impl ReviewerOutcome {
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
