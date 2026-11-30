//! Validate canonical Codex app-server journal coverage against held seat identity.

use super::schema::{
    parse_agent_feed_jsonl, AgentFeedEvidence, CodexSeatIdentity, ObservedAction, AGENT_FEEDS_DIR,
};
use super::vendor::Vendor;
use crate::transport::feed::{contained_file, safe_component};
use crate::transport::{AgentEvent, AgentEventKind};
use chrono::DateTime;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;

pub(super) fn read_codex_protocol_seats(
    session_dir: &Path,
    seats: &HashMap<String, CodexSeatIdentity>,
    evidence: &mut AgentFeedEvidence,
) -> HashSet<String> {
    let mut protocol_seats = HashSet::new();
    for (seat, identity) in seats {
        if safe_component(seat).is_err() {
            continue;
        }
        let source = session_dir
            .join(AGENT_FEEDS_DIR)
            .join(format!("{seat}.source"));
        let mode = match fs::symlink_metadata(&source) {
            Ok(_) => contained_file(session_dir, &source)
                .map_err(io::Error::other)
                .and_then(|()| fs::read(&source)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error),
        };
        // A known protocol seat cannot silently fall back to an old rollout.
        if !identity.registered_protocol && mode.as_deref().is_ok_and(|mode| mode != b"protocol") {
            continue;
        }
        protocol_seats.insert(seat.clone());
        match read_codex_protocol_journal(session_dir, seat, identity, mode) {
            Ok(actions) => {
                evidence.actions.extend(actions);
                evidence.verified_codex.insert(seat.clone());
            }
            Err(_) => evidence.invalid_bindings.push(seat.clone()),
        }
    }
    protocol_seats
}

fn read_codex_protocol_journal(
    session_dir: &Path,
    seat: &str,
    identity: &CodexSeatIdentity,
    mode: io::Result<Vec<u8>>,
) -> io::Result<Vec<ObservedAction>> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Unverified Codex protocol journal",
        )
    };
    if mode? != b"protocol" {
        return Err(invalid());
    }
    let thread = identity.protocol_thread.as_deref().ok_or_else(invalid)?;
    let prefix = format!("{thread}:");
    let path = session_dir
        .join(AGENT_FEEDS_DIR)
        .join(format!("{seat}.jsonl"));
    contained_file(session_dir, &path).map_err(io::Error::other)?;
    let content = fs::read_to_string(path)?;
    let mut has_held_event = false;
    for line in content.lines() {
        let event: AgentEvent = serde_json::from_str(line)?;
        let time = DateTime::parse_from_rfc3339(&event.ts).map_err(io::Error::other)?;
        if event.agent_id != seat {
            return Err(invalid());
        }
        if time < identity.spawned_at {
            continue;
        }
        let held_event = event
            .source_id
            .as_deref()
            .is_some_and(|id| id.starts_with(&prefix));
        if event.kind == AgentEventKind::ToolStart
            && (!held_event
                || !event.payload["name"].is_string()
                || !event.payload["tool_id"].is_string())
        {
            return Err(invalid());
        }
        // The normalizer records child activity as status only; it cannot
        // independently account for the child's individual tool calls.
        if event.payload["status"] == "subagent_activity" {
            return Err(invalid());
        }
        has_held_event |= held_event;
    }
    if !has_held_event {
        return Err(invalid());
    }
    Ok(parse_agent_feed_jsonl(
        &content,
        seat,
        &HashMap::from([(seat.to_owned(), Vendor::Codex)]),
    ))
}
