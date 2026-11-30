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
    let path = session_dir
        .join(AGENT_FEEDS_DIR)
        .join(format!("{seat}.jsonl"));
    contained_file(session_dir, &path).map_err(io::Error::other)?;
    let content = fs::read_to_string(path)?;
    let HeldJournal {
        observed_children,
        started,
        results,
        mut completed,
        held_lines,
        delegated,
    } = held_journal(&content, seat, thread, identity.spawned_at, invalid)?;
    let mut result = codex_root
        .and_then(|root| {
            super::codex_children::from_protocol_journal(
                root,
                thread,
                seat,
                identity.spawned_at,
                &observed_children,
                delegated,
            )
            .ok()
        })
        .unwrap_or_else(|| super::codex_children::ChildEvidence {
            incomplete: true,
            ..Default::default()
        });
    let independent: BTreeSet<_> = result
        .actions
        .iter()
        .filter_map(|action| action.call_id.clone())
        .collect();
    completed.extend(result.completed_calls.iter().cloned());
    result.incomplete |= results
        .iter()
        .any(|id| !started.contains(id) && !independent.contains(id))
        || started
            .union(&independent)
            .any(|id| !completed.contains(id));
    result.actions.extend(
        parse_agent_feed_jsonl(
            &held_lines,
            seat,
            &HashMap::from([(seat.to_owned(), Vendor::Codex)]),
        )
        .into_iter()
        .filter(|action| {
            action
                .call_id
                .as_ref()
                .is_none_or(|id| !independent.contains(id))
        }),
    );
    Ok(result)
}

#[derive(Default)]
struct HeldJournal {
    observed_children: BTreeSet<String>,
    started: BTreeSet<String>,
    results: BTreeSet<String>,
    completed: BTreeSet<String>,
    held_lines: String,
    delegated: bool,
}

fn held_journal(
    content: &str,
    seat: &str,
    thread: &str,
    spawned_at: chrono::DateTime<chrono::Utc>,
    invalid: impl Fn() -> io::Error + Copy,
) -> io::Result<HeldJournal> {
    let prefix = format!("{thread}:");
    let child_prefix = format!("{thread}:child:");
    let mut journal = HeldJournal::default();
    let mut has_held_event = false;
    for line in content.lines() {
        let event: AgentEvent = serde_json::from_str(line)?;
        let time = DateTime::parse_from_rfc3339(&event.ts).map_err(io::Error::other)?;
        if event.agent_id != seat {
            return Err(invalid());
        }
        if time < spawned_at {
            continue;
        }
        let held_event = event
            .source_id
            .as_deref()
            .is_some_and(|id| id.starts_with(&prefix));
        if matches!(
            event.kind,
            AgentEventKind::ToolStart | AgentEventKind::ToolResult
        ) {
            let call = event.payload["tool_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(invalid)?;
            if !held_event {
                return Err(invalid());
            }
            if event.kind == AgentEventKind::ToolStart {
                if !event.payload["name"].is_string() {
                    return Err(invalid());
                }
                journal.started.insert(call.to_owned());
            } else {
                journal.results.insert(call.to_owned());
                if event.payload["completed"] == true || event.payload["is_error"] == true {
                    journal.completed.insert(call.to_owned());
                }
            }
        }
        if held_event {
            journal.held_lines.push_str(line);
            journal.held_lines.push('\n');
        }
        // The journal signals child activity but does not record each child's tools.
        if event.payload["status"] == "subagent_activity" {
            if !held_event {
                return Err(invalid());
            }
            journal.delegated = true;
            if let Some(child) = event
                .source_id
                .as_deref()
                .and_then(|id| id.strip_prefix(&child_prefix))
            {
                journal.observed_children.insert(child.to_owned());
            }
        }
        has_held_event |= held_event;
    }
    if has_held_event {
        Ok(journal)
    } else {
        Err(invalid())
    }
}
