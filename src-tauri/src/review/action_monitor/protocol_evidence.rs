//! Validate canonical Codex app-server journal coverage against held seat identity.

use super::schema::{
    parse_agent_feed_jsonl, AgentFeedEvidence, CodexSeatIdentity, AGENT_FEEDS_DIR,
};
use super::vendor::Vendor;
use crate::transport::feed::{contained_file, safe_component};
use crate::transport::{AgentEvent, AgentEventKind};
use chrono::DateTime;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;

pub(super) fn read_codex_protocol_seats(
    session_dir: &Path,
    seats: &HashMap<String, CodexSeatIdentity>,
    codex_root: Option<&Path>,
    evidence: &mut AgentFeedEvidence,
) -> HashSet<String> {
    let mut protocol_seats = HashSet::new();
    let mut ordered_seats: Vec<_> = seats.iter().collect();
    ordered_seats.sort_unstable_by_key(|(seat, _)| *seat);
    for (seat, identity) in ordered_seats {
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
        match read_codex_protocol_journal(session_dir, seat, identity, mode, codex_root) {
            Ok(journal) => {
                evidence.actions.extend(journal.actions);
                evidence.verified_codex.insert(seat.clone());
                if journal.incomplete {
                    evidence.incomplete_children.push(seat.clone());
                }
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
    codex_root: Option<&Path>,
) -> io::Result<super::codex_children::ChildEvidence> {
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
    let mut delegated = false;
    let child_prefix = format!("{thread}:child:");
    let mut observed_children = BTreeSet::new();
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
        // The journal signals child activity but does not record each child's tools.
        if event.payload["status"] == "subagent_activity" {
            if !held_event {
                return Err(invalid());
            }
            delegated = true;
            if let Some(child) = event
                .source_id
                .as_deref()
                .and_then(|id| id.strip_prefix(&child_prefix))
            {
                observed_children.insert(child.to_owned());
            }
        }
        has_held_event |= held_event;
    }
    if !has_held_event {
        return Err(invalid());
    }
    let mut result = if delegated {
        codex_root
            .and_then(|root| {
                super::codex_children::from_protocol_journal(
                    root,
                    thread,
                    seat,
                    identity.spawned_at,
                    &observed_children,
                )
                .ok()
            })
            .unwrap_or_else(|| super::codex_children::ChildEvidence {
                actions: Vec::new(),
                incomplete: true,
            })
    } else {
        super::codex_children::ChildEvidence::default()
    };
    result.actions.extend(parse_agent_feed_jsonl(
        &content,
        seat,
        &HashMap::from([(seat.to_owned(), Vendor::Codex)]),
    ));
    Ok(result)
}
