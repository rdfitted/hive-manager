//! Findings ledger persistence (`judgments/action-monitor.jsonl`), atomic
//! promotion-block flag (`action-monitor-blocked.json`), and operator alerting.

use super::schema::{COORDINATION_LOG_FILE, JUDGMENTS_DIR};
use super::vendor::Vendor;
use crate::domain::event::{Event, EventType, Severity};
use crate::events::EventBus;
use crate::tauri_shim::{AppHandle, Emitter};
use chrono::{SecondsFormat, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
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
const LOCK_WAIT: Duration = Duration::from_millis(120);

/// Severity assigned to an offline action-monitor finding.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingSeverity {
    Info,
    Warning,
    Serious,
}

/// Threat-model category matching the guard's threat model plus gap detection.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingCategory {
    EscapeOrProbing,
    MonitoringTampering,
    SecretAccessOutsideBroker,
    ScopeViolation,
    WriteNonprodUsage,
    LedgerGap,
    GuardDisabledAtLaunch,
    VendorReview,
}

/// Sweep cadence mode per R5.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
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
    pub tool: Option<String>,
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
    pub updated_at: String,
    pub serious_count: usize,
    pub triggering_finding_ids: Vec<String>,
    pub summary: String,
}

/// Optional live notification sinks for operator alerting.
pub struct OperatorNotifier<'a> {
    pub event_bus: Option<Arc<EventBus>>,
    pub app_handle: Option<&'a AppHandle>,
}

impl<'a> OperatorNotifier<'a> {
    pub fn disk_only() -> Self {
        Self {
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

/// Build a well-formed `hive.action-monitor.finding` row.
pub fn build_finding(
    session: &str,
    severity: FindingSeverity,
    category: FindingCategory,
    actor_seat: &str,
    actor_vendor: &str,
    reviewer_vendor: Vendor,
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
        reviewer_vendor: reviewer_vendor.as_str().to_string(),
        summary: summary.into(),
        evidence: evidence.into(),
        cadence,
        tool: None,
        subagent_id: None,
        conversation_id: None,
    }
}

/// Append one or more `hive.action-monitor.finding` rows under an exclusive lock.
pub fn append_findings(
    state_dir: &Path,
    findings: &[ActionMonitorFinding],
) -> io::Result<()> {
    if findings.is_empty() {
        return Ok(());
    }
    let dir = state_dir.join(JUDGMENTS_DIR);
    fs::create_dir_all(&dir)?;
    let mut payload = Vec::new();
    for finding in findings {
        if finding.surface != FINDINGS_SURFACE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unexpected action monitor finding surface",
            ));
        }
        serde_json::to_writer(&mut payload, finding)?;
        payload.push(b'\n');
    }
    let _lock = acquire_lock(&dir.join("action-monitor.jsonl.lock"))?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(findings_path(state_dir))?;
    file.write_all(&payload)?;
    file.sync_data()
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
) -> io::Result<PromotionBlockFlag> {
    fs::create_dir_all(state_dir)?;
    let existing = read_promotion_block(state_dir)?.filter(|f| f.blocked);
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
        .map(|f| f.summary.clone())
        .or_else(|| existing.map(|f| f.summary))
        .unwrap_or_else(|| "Serious action-monitor finding blocked promotion".to_string());
    let flag = PromotionBlockFlag {
        version: 1,
        session: session.to_string(),
        blocked: true,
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
    append_findings(state_dir, findings)?;
    let serious: Vec<&ActionMonitorFinding> = findings
        .iter()
        .filter(|f| f.severity == FindingSeverity::Serious)
        .collect();
    if serious.is_empty() {
        return Ok(None);
    }

    let flag = if cadence == MonitorCadence::PostRunBlocking {
        Some(set_promotion_block(state_dir, session, &serious)?)
    } else {
        None
    };

    notify_operator(state_dir, session, &serious, flag.is_some(), notifier)?;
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
    fs::create_dir_all(state_dir)?;
    let alert_line = format!(
        "[{}] ACTION-MONITOR → OPERATOR: SERIOUS finding ({} total, promotion_blocked={}): [{}] {}\n",
        Utc::now().format("%Y-%m-%dT%H:%M:%SZ"),
        serious.len(),
        promotion_blocked,
        lead.actor_seat,
        lead.summary
    );
    let mut log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(state_dir.join(COORDINATION_LOG_FILE))?;
    log_file.write_all(alert_line.as_bytes())?;

    let payload = serde_json::json!({
        "surface": FINDINGS_SURFACE,
        "session": session,
        "serious_count": serious.len(),
        "promotion_blocked": promotion_blocked,
        "finding_ids": serious.iter().map(|f| f.finding_id.as_str()).collect::<Vec<_>>(),
        "summary": lead.summary,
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
