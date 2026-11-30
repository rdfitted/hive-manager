//! Discover native Codex child rollouts from held parent delegation records.

use super::schema::{parse_codex_record, ObservedAction};
use crate::transport::feed::contained_file;
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use uuid::Uuid;

const MAX_ROLLOUT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CHILDREN: usize = 128;

#[derive(Default)]
pub(super) struct ChildEvidence {
    pub actions: Vec<ObservedAction>,
    pub incomplete: bool,
}

pub(super) fn from_verified_rollout(
    root: &Path,
    path: &Path,
    thread: &str,
    seat: &str,
    spawned_at: DateTime<Utc>,
) -> Result<ChildEvidence, String> {
    let evidence = scan(root, path, thread, None, seat)?;
    if evidence.children.is_empty() {
        return Ok(ChildEvidence {
            actions: evidence.actions,
            incomplete: evidence.incomplete,
        });
    }
    let index = rollout_index(root, first_day(spawned_at))?;
    Ok(walk_children(
        root,
        &index,
        thread,
        seat,
        evidence,
        &BTreeSet::new(),
    ))
}

pub(super) fn from_protocol_journal(
    root: &Path,
    thread: &str,
    seat: &str,
    spawned_at: DateTime<Utc>,
    observed_children: &BTreeSet<String>,
) -> Result<ChildEvidence, String> {
    let index = rollout_index(root, first_day(spawned_at))?;
    let path = find_rollout(&index, thread)?;
    let parent = scan(root, path, thread, None, seat)?;
    if parent.children.is_empty() {
        return Err("Codex journal delegation has no verified child rollout identity".into());
    }
    Ok(walk_children(
        root,
        &index,
        thread,
        seat,
        parent,
        observed_children,
    ))
}

#[derive(Default)]
struct Rollout {
    actions: Vec<ObservedAction>,
    children: BTreeSet<String>,
    incomplete: bool,
}

fn walk_children(
    root: &Path,
    index: &RolloutIndex,
    parent: &str,
    seat: &str,
    entry: Rollout,
    observed_children: &BTreeSet<String>,
) -> ChildEvidence {
    let mut result = ChildEvidence {
        actions: entry.actions,
        incomplete: entry.incomplete,
    };
    let mut pending: VecDeque<_> = entry
        .children
        .into_iter()
        .map(|child| (parent.to_owned(), child))
        .collect();
    let mut visited = BTreeSet::from([parent.to_owned()]);
    while let Some((parent, child)) = pending.pop_front() {
        if visited.len() > MAX_CHILDREN || visited.contains(&child) {
            result.incomplete = true;
            continue;
        }
        let verified = find_rollout(index, &child)
            .and_then(|path| scan(root, path, &child, Some(&parent), seat));
        let Ok(verified) = verified else {
            result.incomplete = true;
            continue;
        };
        visited.insert(child.clone());
        result.actions.extend(verified.actions);
        result.incomplete |= verified.incomplete;
        pending.extend(
            verified
                .children
                .into_iter()
                .map(|nested| (child.clone(), nested)),
        );
    }
    result.incomplete |= !observed_children.is_subset(&visited);
    result
}

fn scan(
    root: &Path,
    path: &Path,
    thread: &str,
    parent: Option<&str>,
    seat: &str,
) -> Result<Rollout, String> {
    contained_file(root, path)?;
    let file = File::open(path).map_err(io_error)?;
    let mut reader = BufReader::new(file.take(MAX_ROLLOUT_BYTES + 1));
    let mut line = String::new();
    let mut used = reader.read_line(&mut line).map_err(io_error)? as u64;
    let meta = parse_line(&line)?;
    let metadata = &meta["payload"];
    let actual_parent = metadata["source"]["subagent"]["thread_spawn"]["parent_thread_id"].as_str();
    if meta["type"] != "session_meta"
        || metadata["id"] != thread
        || actual_parent != parent
        || filename_thread(path) != Some(thread)
    {
        return Err("Codex rollout does not match the held native child identity".into());
    }

    let own_history = metadata["subagent_history_start_ordinal"].as_u64();
    let mut evidence = Rollout::default();
    let mut calls = BTreeSet::new();
    let mut receipts = BTreeMap::new();
    let mut inline = BTreeSet::new();
    let mut line_no = 1;
    loop {
        line.clear();
        let count = reader.read_line(&mut line).map_err(io_error)? as u64;
        if count == 0 {
            break;
        }
        used += count;
        line_no += 1;
        if used > MAX_ROLLOUT_BYTES {
            return Err("Codex rollout evidence exceeds the supported snapshot size".into());
        }
        let record = parse_line(&line)?;
        if let Some(first) = own_history {
            let ordinal = record["ordinal"]
                .as_u64()
                .ok_or("Codex child rollout ordinal missing")?;
            if ordinal < first {
                continue;
            }
        }
        note_delegation(&record, thread, &mut calls, &mut receipts)?;
        if let Some(action) = child_action(&record, line_no, thread, parent, seat, &mut inline)? {
            evidence.actions.push(action);
        }
    }
    evidence.incomplete = calls.iter().any(|call| !receipts.contains_key(call));
    evidence.children.extend(receipts.into_values().flatten());
    evidence.incomplete |= !inline.is_subset(&evidence.children);
    Ok(evidence)
}

fn note_delegation(
    record: &Value,
    thread: &str,
    calls: &mut BTreeSet<String>,
    receipts: &mut BTreeMap<String, Option<String>>,
) -> Result<(), String> {
    let payload = &record["payload"];
    let Some(kind) = payload["type"].as_str() else {
        return Ok(());
    };
    let spawn_call = matches!(kind, "function_call" | "custom_tool_call")
        && payload["name"]
            .as_str()
            .is_some_and(|name| name.rsplit('.').next() == Some("spawn_agent"));
    let spawn_event = record["type"] == "event_msg"
        && matches!(kind, "collab_agent_spawn_begin" | "collab_agent_spawn_end");
    if !spawn_call && !spawn_event {
        return Ok(());
    }
    let id = payload["call_id"]
        .as_str()
        .ok_or("Codex delegation missing a call identity")?;
    if spawn_event && payload["sender_thread_id"] != thread {
        return Err("Codex delegation sender does not match the held thread".into());
    }
    calls.insert(id.to_owned());
    if kind == "collab_agent_spawn_end" {
        let child = payload["new_thread_id"]
            .as_str()
            .map(verified_uuid)
            .transpose()?;
        receipts.insert(id.to_owned(), child);
    }
    Ok(())
}

fn child_action(
    record: &Value,
    line_no: usize,
    thread: &str,
    parent: Option<&str>,
    seat: &str,
    inline: &mut BTreeSet<String>,
) -> Result<Option<ObservedAction>, String> {
    let Some(mut action) = parse_codex_record(line_no, record, seat) else {
        return Ok(None);
    };
    let agent = record["agent_id"]
        .as_str()
        .or_else(|| record["payload"]["agent_id"].as_str());
    let child = match agent {
        Some(id) if id != thread => {
            let id = verified_uuid(id)?;
            inline.insert(id.clone());
            id
        }
        _ if parent.is_some() => thread.to_owned(),
        _ => return Ok(None),
    };
    action.conversation_id = Some(child.clone());
    action.source_ref = format!("codex-subagent:{child}#L{line_no}");
    Ok(Some(action))
}

fn parse_line(line: &str) -> Result<Value, String> {
    serde_json::from_str(line).map_err(|_| "Malformed Codex rollout record".into())
}

fn verified_uuid(id: &str) -> Result<String, String> {
    Uuid::parse_str(id).map_err(|_| "Invalid Codex thread identity".to_owned())?;
    Ok(id.to_owned())
}

fn filename_thread(path: &Path) -> Option<&str> {
    let name = path.file_stem()?.to_str()?.strip_prefix("rollout-")?;
    let id = name.get(name.len().checked_sub(36)?..)?;
    Uuid::parse_str(id).ok()?;
    Some(id)
}

type RolloutIndex = BTreeMap<String, Vec<PathBuf>>;

fn first_day(started: DateTime<Utc>) -> NaiveDate {
    started
        .date_naive()
        .pred_opt()
        .unwrap_or(started.date_naive())
}

fn rollout_index(root: &Path, since: NaiveDate) -> Result<RolloutIndex, String> {
    let mut index = BTreeMap::<_, Vec<_>>::new();
    for year in date_folders(root, 4)? {
        for month in date_folders(&year, 2)? {
            for day in date_folders(&month, 2)? {
                let Ok(relative) = day.strip_prefix(root) else {
                    continue;
                };
                let key = relative
                    .iter()
                    .map(|part| part.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("-");
                if !NaiveDate::parse_from_str(&key, "%Y-%m-%d").is_ok_and(|date| date >= since) {
                    continue;
                }
                for entry in fs::read_dir(day).map_err(io_error)? {
                    let entry = entry.map_err(io_error)?;
                    let file = entry.path();
                    if file.extension().is_some_and(|ext| ext == "jsonl") {
                        if let Some(id) = filename_thread(&file) {
                            index.entry(id.to_owned()).or_default().push(file);
                        }
                    }
                }
            }
        }
    }
    Ok(index)
}

fn date_folders(root: &Path, length: usize) -> Result<Vec<PathBuf>, String> {
    fs::read_dir(root)
        .map_err(io_error)?
        .filter_map(|entry| match entry {
            Ok(entry)
                if entry.file_name().to_str().is_some_and(|name| {
                    name.len() == length && name.bytes().all(|byte| byte.is_ascii_digit())
                }) =>
            {
                Some(
                    entry
                        .file_type()
                        .map_err(io_error)
                        .map(|kind| kind.is_dir().then(|| entry.path())),
                )
            }
            Ok(_) => None,
            Err(error) => Some(Err(io_error(error))),
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|dirs| dirs.into_iter().flatten().collect())
}

fn find_rollout<'a>(index: &'a RolloutIndex, id: &str) -> Result<&'a Path, String> {
    match index.get(id).map(Vec::as_slice) {
        Some([path]) => Ok(path),
        _ => Err("Codex child rollout is missing or ambiguous".into()),
    }
}

fn io_error(error: io::Error) -> String {
    error.to_string()
}
