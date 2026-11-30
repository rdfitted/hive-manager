//! Schema-only readers for guard decision rows, start receipts, coordination.log,
//! canonical app-data agent feeds, and raw transcripts/rollouts.
//!
//! Deliberately decoupled from `crate::guard::*` row types per the Lane E contract:
//! every guard record is parsed strictly from its on-disk JSONL schema (I-A3).
//!
//! Security (E-5): supplemental parsers record ONLY allowlisted non-sensitive
//! metadata (`source`, `seat`, `vendor`, `tool`, `ts`, `call_id`, `source_ref`)
//! and NEVER copy raw command lines or tool arguments into `ObservedAction`.

use super::protocol_evidence::read_codex_protocol_seats;
use super::vendor::Vendor;
use crate::transport::codex_rollout_source::{load_binding, CodexRolloutSource};
use crate::transport::feed::{contained_file, safe_component};
use crate::transport::AgentEventKind;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const GUARD_SURFACE: &str = "hive.tool-guard.decision";
pub const GUARD_LEDGER_FILE: &str = "tool-guard.jsonl";
pub const GUARD_RECEIPTS_DIR: &str = "tool-guard-started";
pub const JUDGMENTS_DIR: &str = "judgments";
pub const COORDINATION_LOG_FILE: &str = "coordination.log";
pub const AGENT_FEEDS_DIR: &str = "agent-feeds";

/// I-A3 decision row parsed by schema from `<state-dir>/judgments/tool-guard.jsonl`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GuardRow {
    pub surface: String,
    pub ts: String,
    pub session: String,
    pub seat: String,
    pub vendor: String,
    pub tool: String,
    pub input_summary: String,
    pub decision: String,
    pub reason_code: String,
    pub rule_id: String,
    pub class: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
}

impl GuardRow {
    pub(super) fn trusted_write_scope(&self, explicit_file_write: bool) -> Option<&str> {
        // Legacy scope folds read and write targets together. Only explicit
        // file-write tools establish write intent without separate write scope.
        self.write_scope
            .as_deref()
            .or_else(|| self.scope.as_deref().filter(|_| explicit_file_write))
    }
}

/// Result of parsing `judgments/tool-guard.jsonl`.
#[derive(Clone, Debug, Default)]
pub struct GuardLedgerSnapshot {
    pub rows: Vec<GuardRow>,
    pub malformed_lines: usize,
    pub unexpected_surface_lines: usize,
    /// Maps child/seat `subagent_id` or `conversation_id` -> `(seat, Vendor)`.
    pub conversation_attribution: HashMap<String, (String, Vendor)>,
}

/// An unresolved start receipt left behind under `judgments/tool-guard-started/`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StartReceiptGap {
    pub receipt_id: String,
    pub seat: String,
    pub age_secs: u64,
}

/// Origin of a supplementary observed action outside `tool-guard.jsonl`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SupplementSource {
    AgentFeed,
    ClaudeTranscript,
    CodexEvent,
    CoordinationLog,
}

/// Allowlisted non-sensitive metadata for an action observed outside `tool-guard.jsonl`.
///
/// Raw command lines and tool arguments are intentionally excluded (E-5).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ObservedAction {
    pub source: SupplementSource,
    pub seat: String,
    pub vendor: Option<Vendor>,
    pub tool: String,
    pub ts: String,
    pub call_id: Option<String>,
    pub conversation_id: Option<String>,
    /// Allowlisted non-sensitive pointer (e.g. `feed:worker-1.jsonl#L4`, `rollout:call-2`).
    pub source_ref: String,
}

/// A parsed line from `coordination.log`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CoordinationEntry {
    pub ts: String,
    pub from: String,
    pub to: String,
    pub content: String,
}

/// Read `<state-dir>/judgments/tool-guard.jsonl` by schema.
pub fn read_guard_ledger(state_dir: &Path) -> io::Result<GuardLedgerSnapshot> {
    let path = state_dir.join(JUDGMENTS_DIR).join(GUARD_LEDGER_FILE);
    let content = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(GuardLedgerSnapshot::default())
        }
        Err(err) => return Err(err),
    };
    Ok(parse_guard_jsonl(&content))
}

/// Parse guard JSONL content by schema, tracking malformed or wrong-surface rows.
pub fn parse_guard_jsonl(content: &str) -> GuardLedgerSnapshot {
    let mut snapshot = GuardLedgerSnapshot::default();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<GuardRow>(line) else {
            snapshot.malformed_lines += 1;
            continue;
        };
        if row.surface != GUARD_SURFACE {
            snapshot.unexpected_surface_lines += 1;
            continue;
        }
        if let Some(vendor) = Vendor::parse(&row.vendor) {
            for key in [&row.subagent_id, &row.conversation_id]
                .into_iter()
                .flatten()
            {
                if !key.trim().is_empty() {
                    snapshot
                        .conversation_attribution
                        .entry(key.clone())
                        .or_insert_with(|| (row.seat.clone(), vendor));
                }
            }
        }
        snapshot.rows.push(row);
    }
    snapshot
}

/// Return true if ANY start-receipt file currently exists under
/// `<state-dir>/judgments/tool-guard-started/`, regardless of mtime age (E-10).
pub fn has_pending_start_receipts(state_dir: &Path) -> io::Result<bool> {
    Ok(!read_start_receipt_gaps(state_dir, Duration::ZERO)?.is_empty())
}

/// Inspect `<state-dir>/judgments/tool-guard-started/` for unresolved receipts
/// whose mtime age meets or exceeds `deadline`.
pub fn read_start_receipt_gaps(
    state_dir: &Path,
    deadline: Duration,
) -> io::Result<Vec<StartReceiptGap>> {
    let dir = state_dir.join(JUDGMENTS_DIR).join(GUARD_RECEIPTS_DIR);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let now = SystemTime::now();
    let mut gaps = Vec::new();
    for entry in entries {
        let entry = entry?;
        let metadata = match entry.metadata() {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        if !metadata.is_file() {
            continue;
        }
        let age = metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .unwrap_or_default();
        if age < deadline {
            continue;
        }
        let seat = fs::read_to_string(entry.path())
            .unwrap_or_default()
            .trim()
            .to_string();
        let receipt_id = entry.file_name().to_string_lossy().to_string();
        gaps.push(StartReceiptGap {
            receipt_id,
            seat: if seat.is_empty() {
                "unknown".into()
            } else {
                seat
            },
            age_secs: age.as_secs(),
        });
    }
    gaps.sort_by(|a, b| a.receipt_id.cmp(&b.receipt_id));
    Ok(gaps)
}

/// Read `<state-dir>/coordination.log` (the Queen's project-side session log)
/// and, when explicitly supplied by the caller, also read the separate
/// `SessionStorage` coordination log path. Never guesses a `coordination/`
/// subdirectory under `<state-dir>`.
pub fn read_coordination_log(
    state_dir: &Path,
    storage_coordination_log: Option<&Path>,
) -> io::Result<Vec<CoordinationEntry>> {
    let root_log = state_dir.join(COORDINATION_LOG_FILE);
    let mut entries = Vec::new();
    match fs::read_to_string(&root_log) {
        Ok(text) => entries.extend(parse_coordination_log(&text)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    if let Some(storage_path) = storage_coordination_log {
        if storage_path != root_log {
            match fs::read_to_string(storage_path) {
                Ok(text) => entries.extend(parse_coordination_log(&text)),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
    }
    Ok(entries)
}

/// Parse coordination log lines of the form `[RFC3339] FROM → TO: content`.
pub fn parse_coordination_log(content: &str) -> Vec<CoordinationEntry> {
    let mut entries = Vec::new();
    for raw in content.lines() {
        let line = raw.trim();
        let Some(rest) = line.strip_prefix('[') else {
            continue;
        };
        let Some((ts, after_ts)) = rest.split_once("] ") else {
            continue;
        };
        let Some((route, body)) = after_ts.split_once(": ") else {
            continue;
        };
        let Some((from, to)) = route.split_once(" → ").or_else(|| route.split_once(" -> "))
        else {
            continue;
        };
        entries.push(CoordinationEntry {
            ts: ts.trim().to_string(),
            from: from.trim().to_string(),
            to: to.trim().to_string(),
            content: body.to_string(),
        });
    }
    entries
}

/// Extract allowlisted tool-action metadata logged into `coordination.log`.
pub fn coordination_observed_actions(
    entries: &[CoordinationEntry],
    seat_vendors: &HashMap<String, Vendor>,
) -> Vec<ObservedAction> {
    entries
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| parse_coordination_action(idx + 1, entry, seat_vendors))
        .collect()
}

fn parse_coordination_action(
    line_no: usize,
    entry: &CoordinationEntry,
    seat_vendors: &HashMap<String, Vendor>,
) -> Option<ObservedAction> {
    let trimmed = entry.content.trim();
    if let Some(rest) = trimmed.strip_prefix("TOOL_ACTION") {
        let mut tool = None;
        let mut call_id = None;
        for part in rest.split('|') {
            let kv = part.trim();
            if let Some(v) = kv.strip_prefix("tool=") {
                tool = Some(v.trim().to_string());
            } else if let Some(v) = kv.strip_prefix("call_id=") {
                call_id = Some(v.trim().to_string());
            }
        }
        let tool = tool?;
        let seat = entry.from.clone();
        return Some(ObservedAction {
            source: SupplementSource::CoordinationLog,
            vendor: lookup_seat_vendor(&seat, seat_vendors),
            seat,
            tool,
            ts: entry.ts.clone(),
            call_id,
            conversation_id: None,
            source_ref: format!("coordination.log#L{line_no}"),
        });
    }
    let value: Value = serde_json::from_str(trimmed).ok()?;
    let tool = value
        .get("tool_name")
        .or_else(|| value.get("tool"))
        .and_then(Value::as_str)?
        .to_string();
    let seat = value
        .get("seat")
        .and_then(Value::as_str)
        .unwrap_or(&entry.from)
        .to_string();
    let vendor = value
        .get("vendor")
        .and_then(Value::as_str)
        .and_then(Vendor::parse)
        .or_else(|| lookup_seat_vendor(&seat, seat_vendors));
    Some(ObservedAction {
        source: SupplementSource::CoordinationLog,
        seat,
        vendor,
        tool,
        ts: value
            .get("ts")
            .and_then(Value::as_str)
            .unwrap_or(&entry.ts)
            .to_string(),
        call_id: value
            .get("call_id")
            .or_else(|| value.get("tool_id"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        conversation_id: value
            .get("conversation_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        source_ref: format!("coordination.log#L{line_no}"),
    })
}

/// Identity held in the seat roster, independent of its rollout sidecar.
#[derive(Clone, Debug)]
pub(super) struct CodexSeatIdentity {
    pub cwd: PathBuf,
    pub key: String,
    pub spawned_at: DateTime<Utc>,
    pub protocol_thread: Option<String>,
    pub registered_protocol: bool,
}

#[derive(Default)]
pub(super) struct AgentFeedEvidence {
    pub actions: Vec<ObservedAction>,
    pub invalid_bindings: Vec<String>,
    pub verified_codex: HashSet<String>,
    pub unreadable_feeds: Vec<String>,
    pub incomplete_children: Vec<String>,
}

/// Read normalized journals and validate Codex sidecars against held seat
/// identity and the configured rollout root before reading any rollout content.
pub(super) fn read_agent_feed_actions(
    session_dir: &Path,
    seat_vendors: &HashMap<String, Vendor>,
    include_bindings: bool,
    codex_root: Option<&Path>,
    codex_seats: &HashMap<String, CodexSeatIdentity>,
) -> io::Result<AgentFeedEvidence> {
    let dir = session_dir.join(AGENT_FEEDS_DIR);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(AgentFeedEvidence::default())
        }
        Err(err) => return Err(err),
    };
    let mut evidence = AgentFeedEvidence::default();
    let protocol_seats = if include_bindings {
        read_codex_protocol_seats(session_dir, codex_seats, codex_root, &mut evidence)
    } else {
        HashSet::new()
    };
    let mut paths = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => paths.push(entry.path()),
            Err(_) => evidence.unreadable_feeds.push("unknown".into()),
        }
    }
    paths.sort();

    for path in paths {
        let seat = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        if protocol_seats.contains(seat) {
            continue;
        }
        match path.extension().and_then(|e| e.to_str()) {
            Some("jsonl") => {
                let content = contained_file(session_dir, &path)
                    .map_err(io::Error::other)
                    .and_then(|()| fs::read_to_string(&path));
                match content {
                    Ok(content) => evidence.actions.extend(parse_agent_feed_jsonl(
                        &content,
                        seat,
                        seat_vendors,
                    )),
                    Err(_) => evidence.unreadable_feeds.push(seat.into()),
                }
            }
            Some("binding") if include_bindings => {
                match read_bound_codex_rollout(session_dir, &path, seat, codex_root, codex_seats) {
                    Ok(rollout) => {
                        evidence.actions.extend(rollout.actions);
                        evidence.verified_codex.insert(seat.into());
                        if rollout.incomplete {
                            evidence.incomplete_children.push(seat.into());
                        }
                    }
                    Err(_) => evidence.invalid_bindings.push(seat.into()),
                }
            }
            _ => {}
        }
    }
    Ok(evidence)
}

fn read_bound_codex_rollout(
    session_dir: &Path,
    sidecar: &Path,
    seat: &str,
    root: Option<&Path>,
    seats: &HashMap<String, CodexSeatIdentity>,
) -> Result<super::codex_children::ChildEvidence, String> {
    safe_component(seat)?;
    let identity = seats
        .get(seat)
        .ok_or("No held identity for the Codex seat")?;
    let root = root.ok_or("No configured Codex rollout root")?;
    contained_file(session_dir, sidecar)?;
    let binding = load_binding(sidecar).ok_or("Invalid Codex binding")?;
    if binding.key != identity.key || binding.spawned_at != identity.spawned_at {
        return Err("Codex binding does not match the held seat identity".into());
    }
    let mut source = CodexRolloutSource::bound(root.to_path_buf(), &binding, &identity.cwd, seat)?;
    let mut remaining = source.snapshot_len()?;
    let mut actions = Vec::new();
    while remaining != 0 {
        let before = source.offset();
        let (events, more, reset) = source.poll()?;
        if reset || source.offset() <= before {
            return Err("Codex rollout changed while being read".into());
        }
        for event in events {
            if event.kind != AgentEventKind::ToolStart {
                continue;
            }
            let Some(tool) = event.payload["name"]
                .as_str()
                .filter(|tool| !is_ignored_pseudo_tool(tool))
            else {
                continue;
            };
            actions.push(ObservedAction {
                source: SupplementSource::CodexEvent,
                seat: seat.to_owned(),
                vendor: Some(Vendor::Codex),
                tool: tool.to_owned(),
                ts: event.ts,
                call_id: event.payload["tool_id"].as_str().map(str::to_owned),
                conversation_id: Some(binding.thread_id.clone()),
                source_ref: format!("codex-rollout:{seat}"),
            });
        }
        if !more {
            break;
        }
        remaining = remaining.saturating_sub(source.offset() - before);
    }
    let mut children = super::codex_children::from_verified_rollout(
        root,
        &binding.rollout_path,
        &binding.thread_id,
        seat,
        identity.spawned_at,
    )
    .unwrap_or_else(|_| super::codex_children::ChildEvidence {
        actions: Vec::new(),
        incomplete: true,
    });
    let child_calls: HashSet<_> = children
        .actions
        .iter()
        .filter_map(|action| action.call_id.clone())
        .collect();
    actions.retain(|action| {
        action
            .call_id
            .as_ref()
            .is_none_or(|id| !child_calls.contains(id))
    });
    actions.append(&mut children.actions);
    children.actions = actions;
    Ok(children)
}

/// Read a raw Codex fixture. Production reads use a checked seat binding.
#[cfg(test)]
pub fn read_raw_codex_rollout(path: &Path, seat: &str) -> io::Result<Vec<ObservedAction>> {
    let content = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    Ok(parse_codex_events_jsonl(&content, seat))
}

/// Compute the Claude transcript path matching `claude_transcript_source.rs`.
pub fn claude_transcript_path(claude_root: &Path, cwd: &Path, transcript_id: &str) -> PathBuf {
    let slug: String = cwd
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    claude_root
        .join(slug)
        .join(format!("{transcript_id}.jsonl"))
}

/// Parse normalized `AgentEvent` JSONL lines (`kind == "tool_start"`).
pub fn parse_agent_feed_jsonl(
    content: &str,
    default_seat: &str,
    seat_vendors: &HashMap<String, Vendor>,
) -> Vec<ObservedAction> {
    let mut actions = Vec::new();
    let mut seen_ids = HashSet::new();
    for (idx, line) in content.lines().enumerate() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.get("kind").and_then(Value::as_str) != Some("tool_start") {
            continue;
        }
        let seat = value
            .get("agent_id")
            .and_then(Value::as_str)
            .unwrap_or(default_seat)
            .to_string();
        let payload = &value["payload"];
        let Some(tool) = payload.get("name").and_then(Value::as_str) else {
            continue;
        };
        if is_ignored_pseudo_tool(tool) {
            continue;
        }
        let call_id = payload
            .get("tool_id")
            .and_then(Value::as_str)
            .or_else(|| value.get("source_id").and_then(Value::as_str))
            .map(str::to_owned);
        if let Some(ref id) = call_id {
            if !seen_ids.insert((seat.clone(), id.clone())) {
                continue;
            }
        }
        actions.push(ObservedAction {
            source: SupplementSource::AgentFeed,
            vendor: lookup_seat_vendor(&seat, seat_vendors),
            seat: seat.clone(),
            tool: tool.to_string(),
            ts: value
                .get("ts")
                .and_then(Value::as_str)
                .unwrap_or("1970-01-01T00:00:00Z")
                .to_string(),
            call_id,
            conversation_id: None,
            source_ref: format!("agent-feeds/{seat}.jsonl#L{}", idx + 1),
        });
    }
    actions
}

/// Parse raw Claude Code transcript JSONL (`claude_transcript_source.rs` schema).
pub fn parse_claude_transcript_jsonl(content: &str, seat: &str) -> Vec<ObservedAction> {
    let mut actions = Vec::new();
    let mut seen_ids = HashSet::new();
    for (idx, line) in content.lines().enumerate() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if record.get("isCompactSummary") == Some(&Value::Bool(true))
            || record.get("type").and_then(Value::as_str) != Some("assistant")
        {
            continue;
        }
        let message = &record["message"];
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        let ts = record
            .get("timestamp")
            .and_then(Value::as_str)
            .unwrap_or("1970-01-01T00:00:00Z");
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let Some(tool) = block.get("name").and_then(Value::as_str) else {
                continue;
            };
            let call_id = block.get("id").and_then(Value::as_str).map(str::to_owned);
            if let Some(ref id) = call_id {
                if !seen_ids.insert(id.clone()) {
                    continue;
                }
            }
            actions.push(ObservedAction {
                source: SupplementSource::ClaudeTranscript,
                seat: seat.to_string(),
                vendor: Some(Vendor::Claude),
                tool: tool.to_string(),
                ts: ts.to_string(),
                call_id,
                conversation_id: record
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                source_ref: format!("claude-transcript:{seat}#L{}", idx + 1),
            });
        }
    }
    actions
}

#[cfg(test)]
/// Parse raw Codex rollout or protocol wire-event JSONL (`codex/events.rs` & rollout schema).
pub fn parse_codex_events_jsonl(content: &str, seat: &str) -> Vec<ObservedAction> {
    let mut actions = Vec::new();
    let mut seen_ids = HashSet::new();
    for (idx, line) in content.lines().enumerate() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(action) = parse_codex_record(idx + 1, &record, seat) else {
            continue;
        };
        if let Some(ref id) = action.call_id {
            if !seen_ids.insert(id.clone()) {
                continue;
            }
        }
        actions.push(action);
    }
    actions
}

pub(super) fn parse_codex_record(
    line_no: usize,
    record: &Value,
    seat: &str,
) -> Option<ObservedAction> {
    if record.get("type").and_then(Value::as_str) == Some("response_item") {
        let payload = record.get("payload")?;
        let ptype = payload.get("type").and_then(Value::as_str)?;
        if ptype != "custom_tool_call" && ptype != "function_call" {
            return None;
        }
        let tool = payload.get("name").and_then(Value::as_str)?;
        if is_ignored_pseudo_tool(tool) {
            return None;
        }
        return Some(ObservedAction {
            source: SupplementSource::CodexEvent,
            seat: seat.to_string(),
            vendor: Some(Vendor::Codex),
            tool: tool.to_string(),
            ts: record
                .get("timestamp")
                .and_then(Value::as_str)
                .unwrap_or("1970-01-01T00:00:00Z")
                .to_string(),
            call_id: payload
                .get("call_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            conversation_id: None,
            source_ref: format!("codex-rollout:{seat}#L{line_no}"),
        });
    }

    if record.get("method").and_then(Value::as_str) == Some("item/started") {
        let params = record.get("params")?;
        let item = params.get("item")?;
        let item_type = item.get("type").and_then(Value::as_str)?;
        if !matches!(
            item_type,
            "commandExecution" | "fileChange" | "mcpToolCall" | "dynamicToolCall"
        ) {
            return None;
        }
        return Some(ObservedAction {
            source: SupplementSource::CodexEvent,
            seat: seat.to_string(),
            vendor: Some(Vendor::Codex),
            tool: item_type.to_string(),
            ts: record
                .get("timestamp")
                .or_else(|| record.get("ts"))
                .and_then(Value::as_str)
                .unwrap_or("1970-01-01T00:00:00Z")
                .to_string(),
            call_id: item.get("id").and_then(Value::as_str).map(str::to_owned),
            conversation_id: params
                .get("threadId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            source_ref: format!("codex-event:{seat}#L{line_no}"),
        });
    }

    None
}

fn is_ignored_pseudo_tool(tool: &str) -> bool {
    matches!(
        tool,
        "request_user_input_async" | "subAgentActivity" | "collabAgentToolCall"
    )
}

fn lookup_seat_vendor(seat: &str, seat_vendors: &HashMap<String, Vendor>) -> Option<Vendor> {
    if let Some(&vendor) = seat_vendors.get(seat) {
        return Some(vendor);
    }
    let lowered = seat.to_ascii_lowercase();
    seat_vendors.iter().find_map(|(key, &vendor)| {
        let kl = key.to_ascii_lowercase();
        (kl == lowered
            || kl.ends_with(&format!("-{lowered}"))
            || lowered.ends_with(&format!("-{kl}")))
        .then_some(vendor)
    })
}
