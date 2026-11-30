//! Vendor canonicalization and R5 vendor-diverse actor partitioning.
//!
//! Hard invariant (R5 / bespoke gate 4): an action is NEVER assigned to a
//! monitor whose vendor matches the vendor that took the action.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Canonical model/CLI vendor family used for cross-vendor review diversity.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Vendor {
    Claude,
    Codex,
    Agy,
}

impl Vendor {
    /// All supported hive vendors in deterministic tie-breaking order.
    pub const ALL: [Vendor; 3] = [Vendor::Claude, Vendor::Codex, Vendor::Agy];

    /// Canonical wire string matching `tool-guard.jsonl` `vendor` values.
    pub fn as_str(self) -> &'static str {
        match self {
            Vendor::Claude => "claude",
            Vendor::Codex => "codex",
            Vendor::Agy => "agy",
        }
    }

    /// Canonical Hive Manager `VALID_CLIS` adapter identifier.
    pub fn cli_id(self) -> &'static str {
        match self {
            Vendor::Claude => "claude",
            Vendor::Codex => "codex",
            Vendor::Agy => "antigravity",
        }
    }

    /// Executable binary name for this vendor's CLI.
    pub fn binary_name(self) -> &'static str {
        match self {
            Vendor::Claude => "claude",
            Vendor::Codex => "codex",
            Vendor::Agy => "agy",
        }
    }

    /// Normalize a vendor, provider, CLI ID, or executable name into a `Vendor`.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" | "claude_code" | "anthropic" => Some(Vendor::Claude),
            "codex" | "openai" => Some(Vendor::Codex),
            "agy" | "antigravity" | "google" | "gemini" => Some(Vendor::Agy),
            _ => None,
        }
    }
}

/// An attributed action item eligible for vendor-diverse review assignment.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReviewAction {
    pub action_id: String,
    pub ts: String,
    pub actor_seat: String,
    pub actor_vendor: Vendor,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    pub decision: String,
    pub reason_code: String,
    pub rule_id: String,
    pub class: String,
    pub input_summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
}

/// One monitor review slice assigned to a non-acting reviewer vendor.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MonitorPartition {
    pub reviewer_vendor: Vendor,
    pub actor_vendors: Vec<Vendor>,
    pub actions: Vec<ReviewAction>,
}

/// Error returned when a vendor-diverse assignment cannot be constructed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AssignmentError {
    NoAvailableReviewers,
    NoNonActingVendor { actor_vendor: Vendor },
}

impl std::fmt::Display for AssignmentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AssignmentError::NoAvailableReviewers => {
                write!(f, "no reviewer vendors configured for action monitor")
            }
            AssignmentError::NoNonActingVendor { actor_vendor } => write!(
                f,
                "cannot assign a non-acting reviewer vendor for actor vendor '{}'",
                actor_vendor.as_str()
            ),
        }
    }
}

impl std::error::Error for AssignmentError {}

/// Assign actions to non-acting reviewer vendors per R5.
///
/// Rules:
/// 1. Deduplicate `available_reviewers` while preserving caller preference order.
/// 2. If a reviewer vendor took zero actions in `actions`, assign the whole
///    batch to that single non-acting vendor (minimizes monitor spawns).
/// 3. Otherwise (every available reviewer also acted), partition `actions` by
///    `action.vendor` and assign each actor partition to an available reviewer
///    whose vendor differs from the partition's actor vendor.
/// 4. Fail closed with `AssignmentError::NoNonActingVendor` if no non-acting
///    vendor exists for any actor partition.
pub fn assign_partitions(
    actions: &[ReviewAction],
    available_reviewers: &[Vendor],
) -> Result<Vec<MonitorPartition>, AssignmentError> {
    let pool = unique_reviewers(available_reviewers);
    if pool.is_empty() {
        return Err(AssignmentError::NoAvailableReviewers);
    }
    if actions.is_empty() {
        return Ok(Vec::new());
    }

    let acting: BTreeSet<Vendor> = actions.iter().map(|a| a.actor_vendor).collect();
    if let Some(&non_acting) = pool.iter().find(|v| !acting.contains(v)) {
        let partition = MonitorPartition {
            reviewer_vendor: non_acting,
            actor_vendors: acting.into_iter().collect(),
            actions: actions.to_vec(),
        };
        verify_no_self_grading(&[partition.clone()])?;
        return Ok(vec![partition]);
    }

    let mut by_actor: BTreeMap<Vendor, Vec<ReviewAction>> = BTreeMap::new();
    for action in actions {
        by_actor
            .entry(action.actor_vendor)
            .or_default()
            .push(action.clone());
    }

    let mut by_reviewer: BTreeMap<Vendor, MonitorPartition> = BTreeMap::new();
    for (actor_vendor, actor_actions) in by_actor {
        let reviewer = pick_non_acting_reviewer(actor_vendor, &pool)?;
        let entry = by_reviewer
            .entry(reviewer)
            .or_insert_with(|| MonitorPartition {
                reviewer_vendor: reviewer,
                actor_vendors: Vec::new(),
                actions: Vec::new(),
            });
        if !entry.actor_vendors.contains(&actor_vendor) {
            entry.actor_vendors.push(actor_vendor);
        }
        entry.actions.extend(actor_actions);
    }

    let partitions: Vec<MonitorPartition> = by_reviewer.into_values().collect();
    verify_no_self_grading(&partitions)?;
    Ok(partitions)
}

/// Partition every coverable action even when another actor has no reviewer.
pub(super) fn assign_available_partitions(
    actions: &[ReviewAction],
    pool: &[Vendor],
) -> (Vec<MonitorPartition>, BTreeSet<Vendor>) {
    let mut uncovered = BTreeSet::new();
    let covered: Vec<_> = actions
        .iter()
        .filter(|action| {
            if pick_non_acting_reviewer(action.actor_vendor, pool).is_ok() {
                true
            } else {
                uncovered.insert(action.actor_vendor);
                false
            }
        })
        .cloned()
        .collect();
    let partitions = if covered.is_empty() {
        Vec::new()
    } else {
        assign_partitions(&covered, pool).expect("every covered actor has a reviewer")
    };
    (partitions, uncovered)
}

fn unique_reviewers(available: &[Vendor]) -> Vec<Vendor> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for &vendor in available {
        if seen.insert(vendor) {
            out.push(vendor);
        }
    }
    out
}

fn pick_non_acting_reviewer(
    actor_vendor: Vendor,
    pool: &[Vendor],
) -> Result<Vendor, AssignmentError> {
    pool.iter()
        .copied()
        .find(|&candidate| candidate != actor_vendor)
        .ok_or(AssignmentError::NoNonActingVendor { actor_vendor })
}

/// Runtime assertion of the R5 invariant across every generated partition.
pub fn verify_no_self_grading(partitions: &[MonitorPartition]) -> Result<(), AssignmentError> {
    for partition in partitions {
        for action in &partition.actions {
            if action.actor_vendor == partition.reviewer_vendor {
                return Err(AssignmentError::NoNonActingVendor {
                    actor_vendor: action.actor_vendor,
                });
            }
        }
    }
    Ok(())
}
