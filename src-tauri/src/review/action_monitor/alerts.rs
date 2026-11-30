//! Persist notification intent with findings and reconcile delivery per sink.

use super::schema::{COORDINATION_LOG_FILE, JUDGMENTS_DIR};
use super::storage::{
    lock_findings, read_stored_findings, scrub_secret_text, ActionMonitorFinding, FindingSeverity,
    MonitorCadence, OperatorNotifier, FINDINGS_SURFACE,
};
use crate::domain::event::{Event, EventType, Severity};
use crate::http::state::AppState;
use crate::tauri_shim::Emitter;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::NamedTempFile;

const PENDING: &str = "action-monitor-alerts.pending";
const DELIVERY: &str = "action-monitor-alert-delivery.json";

#[derive(Serialize, Deserialize)]
pub(super) struct StoredFinding {
    #[serde(flatten)]
    pub finding: ActionMonitorFinding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alert_id: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Delivery {
    coordination: bool,
    app: bool,
    bus: bool,
}

pub(super) fn record_intent<'a>(
    state_dir: &Path,
    changed: impl Iterator<Item = &'a mut StoredFinding>,
) -> io::Result<()> {
    let mut serious = None;
    let mut warnings = None;
    for entry in changed {
        let batch = if entry.finding.severity == FindingSeverity::Serious {
            &mut serious
        } else if super::agy_coverage::is_warning(&entry.finding) {
            &mut warnings
        } else {
            continue;
        };
        let id = batch.get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
        entry.alert_id = Some(id.clone());
    }
    if serious.is_none() && warnings.is_none() {
        return Ok(());
    }
    // The marker makes crash recovery cheap. The complete intent is committed
    // atomically with its findings before any sink can publish it.
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path(state_dir, PENDING))?
        .sync_all()?;
    Ok(())
}

pub(super) fn has_pending(state_dir: &Path) -> bool {
    path(state_dir, PENDING).exists()
}

pub(super) fn deliver_local(state_dir: &Path, notifier: &OperatorNotifier<'_>) -> io::Result<()> {
    reconcile_delivery(state_dir, notifier).map(|_| ())
}

pub(super) async fn retry_pending(
    state_dir: &Path,
    notifier: &OperatorNotifier<'_>,
) -> io::Result<()> {
    let events = reconcile_delivery(state_dir, notifier)?;
    let Some(bus) = notifier.event_bus.as_ref() else {
        return Ok(());
    };
    let mut updated = false;
    for event in events {
        let id = event.id.clone();
        let journal = bus.data_dir().join(&event.session_id).join("events.jsonl");
        let journaled = has_line(&journal, |line| {
            serde_json::from_str::<Event>(line).is_ok_and(|saved| saved.id == id)
        })?;
        if !journaled {
            if let Err(error) = bus.publish(event).await {
                tracing::warn!(%id, %error, "Action monitor event delivery pending");
                continue;
            }
        }
        let _lock = lock_findings(state_dir)?;
        let mut delivery = load_delivery(state_dir)?;
        delivery.entry(id).or_default().bus = true;
        store_delivery(state_dir, &delivery)?;
        updated = true;
    }
    if updated {
        deliver_local(state_dir, notifier)?;
    }
    Ok(())
}

fn reconcile_delivery(state_dir: &Path, notifier: &OperatorNotifier<'_>) -> io::Result<Vec<Event>> {
    if !has_pending(state_dir) {
        return Ok(Vec::new());
    }
    let _lock = lock_findings(state_dir)?;
    if !has_pending(state_dir) {
        return Ok(Vec::new());
    }
    let mut grouped = BTreeMap::<_, Vec<_>>::new();
    for entry in read_stored_findings(state_dir)? {
        if let Some(id) = entry.alert_id {
            grouped.entry(id).or_default().push(entry.finding);
        }
    }

    let mut delivery = load_delivery(state_dir)?;
    let mut events = Vec::new();
    let mut outstanding = false;
    for (id, findings) in grouped {
        let progress = delivery.entry(id.clone()).or_default();
        let event = build_event(&id, &findings);
        if !progress.coordination {
            let result = append_alert(state_dir, notifier, &event);
            if let Err(error) = result {
                tracing::warn!(%id, %error, "Action monitor coordination alert delivery pending");
            } else {
                progress.coordination = true;
            }
        }
        if !progress.app {
            progress.app = notifier.app_handle.is_none_or(|handle| {
                handle
                    .emit("action-monitor-finding", &event.payload)
                    .is_ok()
            });
        }
        if notifier.event_bus.is_none() {
            progress.bus = true;
        }
        if !progress.bus {
            events.push(event);
        }
        outstanding |= !(progress.coordination && progress.app && progress.bus);
    }
    store_delivery(state_dir, &delivery)?;
    if !outstanding {
        fs::remove_file(path(state_dir, PENDING))?;
    }
    Ok(events)
}

fn build_event(id: &str, findings: &[ActionMonitorFinding]) -> Event {
    let lead = &findings[0];
    let serious = lead.severity == FindingSeverity::Serious;
    let summary = scrub_secret_text(&lead.summary, &[]);
    Event {
        id: id.to_owned(),
        session_id: lead.session.clone(),
        cell_id: None,
        agent_id: Some(lead.actor_seat.clone()),
        event_type: EventType::ArtifactUpdated,
        timestamp: Utc::now(),
        payload: serde_json::json!({
            "surface": FINDINGS_SURFACE,
            "session": lead.session,
            "alert_id": id,
            "serious_count": if serious { findings.len() } else { 0 },
            "warning_count": if serious { 0 } else { findings.len() },
            "promotion_blocked": serious && lead.cadence == MonitorCadence::PostRunBlocking,
            "category": lead.category,
            "finding_ids": findings.iter().map(|f| f.finding_id.as_str()).collect::<Vec<_>>(),
            "summary": summary,
        }),
        severity: if serious {
            Severity::Error
        } else {
            Severity::Warning
        },
    }
}

fn append_alert(
    state_dir: &Path,
    notifier: &OperatorNotifier<'_>,
    event: &Event,
) -> io::Result<()> {
    let fallback = state_dir.join(COORDINATION_LOG_FILE);
    let log_path = notifier.coordination_log.unwrap_or(&fallback);
    let reference = format!("[alert_id={}]", event.id);
    if has_line(log_path, |line| line.ends_with(&reference))? {
        return Ok(());
    }
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let summary = event.payload["summary"].as_str().unwrap_or_default();
    let (severity, count) = if event.severity == Severity::Warning {
        ("WARNING", &event.payload["warning_count"])
    } else {
        ("SERIOUS", &event.payload["serious_count"])
    };
    let line = format!(
        "[{}] ACTION-MONITOR → OPERATOR: {severity} finding ({count} total, promotion_blocked={}): [{}] {summary} {reference}\n",
        event.timestamp.format("%Y-%m-%dT%H:%M:%SZ"),
        event.payload["promotion_blocked"],
        event.agent_id.as_deref().unwrap_or_default(),
    );
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    log.write_all(line.as_bytes())?;
    log.sync_data()
}

fn has_line(path: &Path, predicate: impl Fn(&str) -> bool) -> io::Result<bool> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    for line in BufReader::new(file).lines() {
        if predicate(&line?) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn path(state_dir: &Path, filename: &str) -> PathBuf {
    state_dir.join(JUDGMENTS_DIR).join(filename)
}

fn load_delivery(state_dir: &Path) -> io::Result<BTreeMap<String, Delivery>> {
    match fs::read(path(state_dir, DELIVERY)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error),
    }
}

fn store_delivery(state_dir: &Path, delivery: &BTreeMap<String, Delivery>) -> io::Result<()> {
    let mut temp = NamedTempFile::new_in(state_dir.join(JUDGMENTS_DIR))?;
    serde_json::to_writer(&mut temp, delivery)?;
    temp.as_file().sync_all()?;
    temp.persist(path(state_dir, DELIVERY))
        .map_err(|error| error.error)?;
    Ok(())
}

pub(super) async fn retry_operator_alerts(state: &AppState, authority: &Path, session: &str) {
    let coordination_log = authority.join("coordination/coordination.log");
    let notifier = OperatorNotifier {
        coordination_log: Some(&coordination_log),
        event_bus: Some(Arc::clone(&state.event_bus)),
        app_handle: state.app_handle.as_ref(),
    };
    if let Err(error) = retry_pending(authority, &notifier).await {
        tracing::warn!(%session, %error, "Could not retry action monitor alerts");
    }
}
