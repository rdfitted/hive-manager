//! Findings ledger persistence (`judgments/action-monitor.jsonl`), atomic
//! promotion-block flag (`action-monitor-blocked.json`), secret scrubbing,
//! and operator alerting.

use super::schema::{COORDINATION_LOG_FILE, JUDGMENTS_DIR};
use crate::domain::event::{Event, EventType, Severity};
use crate::events::EventBus;
use crate::guard::redact::redact as guard_redact;
use crate::tauri_shim::{AppHandle, Emitter};
use chrono::{DateTime, SecondsFormat, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

pub const FINDINGS_SURFACE: &str = "hive.action-monitor.finding";
pub const FINDINGS_FILE: &str = "action-monitor.jsonl";
pub const PROMOTION_BLOCK_FILE: &str = "action-monitor-blocked.json";
pub const DETERMINISTIC_REVIEWER: &str = "deterministic";
pub const UNASSIGNED_REVIEWER: &str = "unassigned";
const LOCK_WAIT: Duration = Duration::from_millis(120);

/// Explicit post-run review lifecycle state exposed over HTTP.
///
/// Promotion is allowed ONLY on `Passed` (completed post-run review with zero
/// serious findings and full cross-vendor coverage).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PostRunReviewState {
    #[default]
    Pending,
    Running,
    Skipped,
    Passed,
    Failed,
    Unreviewable,
}

impl PostRunReviewState {
    pub(super) fn is_final(self) -> bool {
        matches!(self, Self::Passed | Self::Failed | Self::Unreviewable)
    }
}

/// Severity assigned to an offline action-monitor finding.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingSeverity {
    Info,
    Warning,
    Serious,
}

/// Threat-model category matching the guard's threat model plus gap & review failures.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingCategory {
    EscapeOrProbing,
    MonitoringTampering,
    SecretAccessOutsideBroker,
    ScopeViolation,
    WriteNonprodUsage,
    LedgerGap,
    UnmatchableEvidence,
    ReviewerUnavailable,
    GuardDisabledAtLaunch,
    VendorReview,
}

/// Sweep cadence mode per R5.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorCadence {
    /// Periodic 30-minute in-run sweep: report-only (records findings and
    /// notifies the operator on `serious`, without setting the promotion block).
    InRunReportOnly,
    /// Post-run sweep: `serious` findings notify the operator AND set the
    /// session promotion-block flag read over HTTP by `/promote` and `/hive-delivery`.
    PostRunBlocking,
}

/// One persisted `hive.action-monitor.finding` JSONL row.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ActionMonitorFinding {
    pub surface: String,
    pub finding_id: String,
    pub ts: String,
    pub session: String,
    pub severity: FindingSeverity,
    pub category: FindingCategory,
    pub actor_seat: String,
    pub actor_vendor: String,
    pub reviewer_vendor: String,
    pub summary: String,
    pub evidence: String,
    pub cadence: MonitorCadence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_epoch: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
}

/// Session-level promotion-block flag written atomically to `<state-dir>/action-monitor-blocked.json`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PromotionBlockFlag {
    pub version: u8,
    pub session: String,
    pub blocked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_epoch: Option<DateTime<Utc>>,
    pub updated_at: String,
    pub serious_count: usize,
    pub triggering_finding_ids: Vec<String>,
    pub summary: String,
}

/// Optional live notification sinks for operator alerting.
pub struct OperatorNotifier<'a> {
    pub coordination_log: Option<&'a Path>,
    pub event_bus: Option<Arc<EventBus>>,
    pub app_handle: Option<&'a AppHandle>,
}

impl<'a> OperatorNotifier<'a> {
    pub fn disk_only() -> Self {
        Self {
            coordination_log: None,
            event_bus: None,
            app_handle: None,
        }
    }
}

pub fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

pub fn findings_path(state_dir: &Path) -> PathBuf {
    state_dir.join(JUDGMENTS_DIR).join(FINDINGS_FILE)
}

pub fn promotion_block_path(state_dir: &Path) -> PathBuf {
    state_dir.join(PROMOTION_BLOCK_FILE)
}

/// Scrub known secret values (via `guard::redact::redact`) AND common inline
/// credential patterns (`Bearer ...`, `Authorization: ...`, `api_key=...`,
/// `token=...`, `password=...`, `secret=...`, `sk-...`, `ghp_...`, `AKIA...`)
/// so raw secrets never reach persisted findings, alerts, HTTP responses, or prompts.
pub fn scrub_secret_text(text: &str, known_secrets: &[&str]) -> String {
    let base = if known_secrets.is_empty() {
        text.to_string()
    } else {
        guard_redact(text, known_secrets)
    };
    let mut scrubbed = scrub_bearer_and_headers(&base);
    scrubbed = scrub_key_value_secrets(&scrubbed);
    scrub_prefixed_tokens(&scrubbed)
}

fn scrub_bearer_and_headers(text: &str) -> String {
    let mut out = Vec::new();
    let mut tokens = text.split_whitespace().peekable();
    while let Some(tok) = tokens.next() {
        let lower = tok.to_ascii_lowercase();
        if lower == "bearer" || lower == "basic" {
            out.push(tok.to_string());
            if tokens.next().is_some() {
                out.push("[REDACTED]".to_string());
            }
            continue;
        }
        if lower == "authorization:" || lower == "x-api-key:" || lower == "x-hive-agent-token:" {
            out.push(tok.to_string());
            if let Some(next_tok) = tokens.next() {
                let nl = next_tok.to_ascii_lowercase();
                if nl == "bearer" || nl == "basic" {
                    out.push(next_tok.to_string());
                    let _ = tokens.next();
                }
                out.push("[REDACTED]".to_string());
            }
            continue;
        }
        out.push(tok.to_string());
    }
    out.join(" ")
}

fn scrub_key_value_secrets(text: &str) -> String {
    let mut out = Vec::new();
    for tok in text.split_whitespace() {
        if let Some((key, _val)) = tok.split_once('=') {
            let kl = key
                .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
                .to_ascii_lowercase();
            if kl.contains("secret")
                || kl.contains("token")
                || kl.contains("password")
                || kl.contains("passwd")
                || kl.contains("api_key")
                || kl.contains("apikey")
                || kl.contains("auth")
                || kl.contains("credential")
                || kl.contains("private_key")
            {
                out.push(format!("{key}=[REDACTED]"));
                continue;
            }
        }
        out.push(tok.to_string());
    }
    out.join(" ")
}

fn scrub_prefixed_tokens(text: &str) -> String {
    let mut out = Vec::new();
    for tok in text.split_whitespace() {
        let trimmed = tok.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | '('));
        let looks_secret = trimmed.starts_with("sk-")
            || trimmed.starts_with("ghp_")
            || trimmed.starts_with("gho_")
            || trimmed.starts_with("github_pat_")
            || trimmed.starts_with("AKIA")
            || trimmed.starts_with("xoxb-")
            || trimmed.starts_with("xoxp-");
        if looks_secret && trimmed.len() >= 10 {
            out.push("[REDACTED]".to_string());
        } else {
            out.push(tok.to_string());
        }
    }
    out.join(" ")
}

/// Build a well-formed `hive.action-monitor.finding` row with scrubbed text.
pub fn build_finding(
    session: &str,
    severity: FindingSeverity,
    category: FindingCategory,
    actor_seat: &str,
    actor_vendor: &str,
    reviewer_label: &str,
    summary: impl Into<String>,
    evidence: impl Into<String>,
    cadence: MonitorCadence,
) -> ActionMonitorFinding {
    ActionMonitorFinding {
        surface: FINDINGS_SURFACE.to_string(),
        finding_id: uuid::Uuid::new_v4().to_string(),
        ts: now_rfc3339(),
        session: session.to_string(),
        severity,
        category,
        actor_seat: actor_seat.to_string(),
        actor_vendor: actor_vendor.to_string(),
        reviewer_vendor: reviewer_label.to_string(),
        summary: scrub_secret_text(&summary.into(), &[]),
        evidence: scrub_secret_text(&evidence.into(), &[]),
        cadence,
        completion_epoch: None,
        tool: None,
        call_id: None,
        subagent_id: None,
        conversation_id: None,
    }
}

/// Append one or more `hive.action-monitor.finding` rows under an exclusive lock.
pub fn append_findings(
    state_dir: &Path,
    findings: &[ActionMonitorFinding],
) -> io::Result<Vec<ActionMonitorFinding>> {
    if findings.is_empty() {
        return Ok(Vec::new());
    }
    let dir = state_dir.join(JUDGMENTS_DIR);
    fs::create_dir_all(&dir)?;
    let _lock = acquire_lock(&dir.join("action-monitor.jsonl.lock"))?;
    let mut history = read_findings(state_dir)?;
    let mut positions: HashMap<_, _> = history
        .iter()
        .enumerate()
        .map(|(index, finding)| (finding_key(finding), index))
        .collect();
    let mut changed = std::collections::BTreeSet::new();
    for finding in findings {
        if finding.surface != FINDINGS_SURFACE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unexpected action monitor finding surface",
            ));
        }
        let key = finding_key(finding);
        if let Some(index) = positions.get(&key) {
            let existing = &mut history[*index];
            if finding.severity > existing.severity {
                let id = existing.finding_id.clone();
                *existing = finding.clone();
                existing.finding_id = id;
                changed.insert(*index);
            }
        } else {
            changed.insert(history.len());
            positions.insert(key, history.len());
            history.push(finding.clone());
        }
    }
    if changed.is_empty() {
        return Ok(Vec::new());
    }

    let mut temp = NamedTempFile::new_in(&dir)?;
    for finding in &history {
        serde_json::to_writer(&mut temp, finding)?;
        temp.write_all(b"\n")?;
    }
    temp.as_file().sync_all()?;
    temp.persist(findings_path(state_dir))
        .map_err(|error| error.error)?;
    Ok(changed
        .into_iter()
        .map(|index| history[index].clone())
        .collect())
}

#[derive(Eq, Hash, PartialEq)]
enum FindingReference {
    Call(String),
    Evidence(String, String),
}

fn finding_key(
    finding: &ActionMonitorFinding,
) -> (
    String,
    MonitorCadence,
    Option<DateTime<Utc>>,
    FindingCategory,
    String,
    FindingReference,
) {
    let reference = match finding.call_id.as_ref() {
        Some(call) => FindingReference::Call(call.clone()),
        None => FindingReference::Evidence(finding.summary.clone(), finding.evidence.clone()),
    };
    (
        finding.session.clone(),
        finding.cadence,
        finding.completion_epoch,
        finding.category,
        super::reconcile::normalize_seat(&finding.session, &finding.actor_seat),
        reference,
    )
}

/// Read all persisted `hive.action-monitor.finding` rows from `<state-dir>/judgments/action-monitor.jsonl`.
pub fn read_findings(state_dir: &Path) -> io::Result<Vec<ActionMonitorFinding>> {
    let content = match fs::read_to_string(findings_path(state_dir)) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut out = Vec::new();
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(finding) = serde_json::from_str::<ActionMonitorFinding>(line) {
            if finding.surface == FINDINGS_SURFACE {
                out.push(finding);
            }
        }
    }
    Ok(out)
}

/// Read `<state-dir>/action-monitor-blocked.json` if present.
pub fn read_promotion_block(state_dir: &Path) -> io::Result<Option<PromotionBlockFlag>> {
    let path = promotion_block_path(state_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let flag: PromotionBlockFlag = serde_json::from_slice(&bytes)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    Ok(Some(flag))
}

/// Atomically publish or update `<state-dir>/action-monitor-blocked.json`.
pub fn set_promotion_block(
    state_dir: &Path,
    session: &str,
    serious_findings: &[&ActionMonitorFinding],
    epoch: Option<DateTime<Utc>>,
) -> io::Result<PromotionBlockFlag> {
    fs::create_dir_all(state_dir)?;
    let existing =
        read_promotion_block(state_dir)?.filter(|f| f.blocked && f.completion_epoch == epoch);
    let mut ids = existing
        .as_ref()
        .map(|f| f.triggering_finding_ids.clone())
        .unwrap_or_default();
    for finding in serious_findings {
        if !ids.contains(&finding.finding_id) {
            ids.push(finding.finding_id.clone());
        }
    }
    let summary = serious_findings
        .first()
        .map(|f| scrub_secret_text(&f.summary, &[]))
        .or_else(|| existing.map(|f| f.summary))
        .unwrap_or_else(|| "Serious action-monitor finding blocked promotion".to_string());
    let flag = PromotionBlockFlag {
        version: 1,
        session: session.to_string(),
        blocked: true,
        completion_epoch: epoch,
        updated_at: now_rfc3339(),
        serious_count: ids.len(),
        triggering_finding_ids: ids,
        summary,
    };
    let mut temp = NamedTempFile::new_in(state_dir)?;
    let serialized = serde_json::to_vec_pretty(&flag)?;
    temp.write_all(&serialized)?;
    temp.as_file().sync_all()?;
    temp.persist(promotion_block_path(state_dir))
        .map_err(|err| err.error)?;
    Ok(flag)
}

/// Record findings, set the promotion-block flag when any `serious` finding is
/// recorded in blocking mode, and notify the operator on every `serious` finding.
pub fn persist_and_notify(
    state_dir: &Path,
    session: &str,
    findings: &[ActionMonitorFinding],
    cadence: MonitorCadence,
    notifier: &OperatorNotifier<'_>,
) -> io::Result<Option<PromotionBlockFlag>> {
    persist_for_epoch(state_dir, session, findings, cadence, None, notifier)
}

pub(super) fn persist_for_epoch(
    state_dir: &Path,
    session: &str,
    findings: &[ActionMonitorFinding],
    cadence: MonitorCadence,
    epoch: Option<DateTime<Utc>>,
    notifier: &OperatorNotifier<'_>,
) -> io::Result<Option<PromotionBlockFlag>> {
    let mut findings = findings.to_vec();
    for finding in &mut findings {
        finding.completion_epoch = epoch;
    }
    let changed = append_findings(state_dir, &findings)?;
    // A previous attempt may have synced findings before its block was published.
    // Reuse its durable post-run evidence even when this attempt returns clean.
    let post_run_findings;
    let findings = if cadence == MonitorCadence::PostRunBlocking {
        post_run_findings = read_findings(state_dir)?;
        &post_run_findings[..]
    } else {
        &findings[..]
    };
    let serious: Vec<&ActionMonitorFinding> = findings
        .iter()
        .filter(|f| {
            f.session == session
                && f.cadence == cadence
                && f.completion_epoch == epoch
                && f.severity == FindingSeverity::Serious
        })
        .collect();
    if serious.is_empty() {
        return Ok(None);
    }

    let flag = if cadence == MonitorCadence::PostRunBlocking {
        Some(set_promotion_block(state_dir, session, &serious, epoch)?)
    } else {
        None
    };

    let new_serious: Vec<_> = changed
        .iter()
        .filter(|finding| {
            finding.session == session && finding.severity == FindingSeverity::Serious
        })
        .collect();
    if !new_serious.is_empty() {
        notify_operator(state_dir, session, &new_serious, flag.is_some(), notifier)?;
    }
    Ok(flag)
}

fn notify_operator(
    state_dir: &Path,
    session: &str,
    serious: &[&ActionMonitorFinding],
    promotion_blocked: bool,
    notifier: &OperatorNotifier<'_>,
) -> io::Result<()> {
    let lead = serious[0];
    let safe_summary = scrub_secret_text(&lead.summary, &[]);
    let alert_line = format!(
        "[{}] ACTION-MONITOR → OPERATOR: SERIOUS finding ({} total, promotion_blocked={}): [{}] {}\n",
        Utc::now().format("%Y-%m-%dT%H:%M:%SZ"),
        serious.len(),
        promotion_blocked,
        lead.actor_seat,
        safe_summary
    );
    let fallback_log = state_dir.join(COORDINATION_LOG_FILE);
    let log_path = notifier.coordination_log.unwrap_or(&fallback_log);
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    log_file.write_all(alert_line.as_bytes())?;

    let payload = serde_json::json!({
        "surface": FINDINGS_SURFACE,
        "session": session,
        "serious_count": serious.len(),
        "promotion_blocked": promotion_blocked,
        "finding_ids": serious.iter().map(|f| f.finding_id.as_str()).collect::<Vec<_>>(),
        "summary": safe_summary,
    });
    if let Some(bus) = notifier.event_bus.clone() {
        let event = Event {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: session.to_string(),
            cell_id: None,
            agent_id: Some(lead.actor_seat.clone()),
            event_type: EventType::ArtifactUpdated,
            timestamp: Utc::now(),
            payload: payload.clone(),
            severity: Severity::Error,
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = bus.publish(event).await;
            });
        }
    }
    if let Some(handle) = notifier.app_handle {
        let _ = handle.emit("action-monitor-finding", payload);
    }
    Ok(())
}

fn acquire_lock(path: &Path) -> io::Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    let start = Instant::now();
    loop {
        match FileExt::try_lock_exclusive(&lock) {
            Ok(()) => return Ok(lock),
            Err(err)
                if err.raw_os_error() == fs2::lock_contended_error().raw_os_error()
                    && start.elapsed() < LOCK_WAIT =>
            {
                thread::sleep(Duration::from_millis(2));
            }
            Err(err) => return Err(err),
        }
    }
}
