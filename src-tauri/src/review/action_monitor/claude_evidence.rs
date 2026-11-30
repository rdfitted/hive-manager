//! Read Claude sidechain tools only from the held parent transcript's directory.

use super::schema::{parse_claude_transcript_jsonl, ObservedAction};
use crate::transport::feed::{contained_file, safe_component};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;

pub(super) fn read_transcript_tree(
    path: &Path,
    seat: &str,
) -> io::Result<(Vec<ObservedAction>, bool)> {
    let root = path.parent().ok_or_else(invalid_data)?;
    let parent = path
        .file_stem()
        .and_then(|id| id.to_str())
        .ok_or_else(invalid_data)?;
    contained_file(root, path).map_err(io::Error::other)?;
    let content = fs::read_to_string(path)?;
    let mut actions = parse_claude_transcript_jsonl(&content, seat);
    let mut expected = expected_children(&content)?;
    let mut incomplete = missing_delegation_receipts(&actions, &expected);
    let child_root = path.with_extension("");
    let child_dir = child_root.join("subagents");
    let children = match fs::symlink_metadata(&child_dir) {
        Ok(info)
            if info.is_dir()
                && fs::symlink_metadata(&child_root)?.is_dir()
                && child_dir.canonicalize()?.starts_with(root.canonicalize()?) =>
        {
            fs::read_dir(&child_dir)
        }
        Ok(_) => return Ok((actions, true)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((actions, incomplete || !expected.is_empty()));
        }
        Err(error) => return Err(error),
    };
    let Ok(children) = children else {
        return Ok((actions, true));
    };
    let mut verified = BTreeSet::new();
    let mut paths = children.collect::<Result<Vec<_>, _>>()?;
    paths.sort_by_key(|entry| entry.file_name());
    for entry in paths {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        match read_child(root, &path, parent, seat) {
            Ok((id, child_actions, nested)) => {
                incomplete |= missing_delegation_receipts(&child_actions, &nested);
                expected.extend(nested);
                verified.insert(id);
                actions.extend(child_actions);
            }
            Err(_) => incomplete = true,
        }
    }
    incomplete |= !expected.is_subset(&verified);
    Ok((actions, incomplete))
}

fn missing_delegation_receipts(actions: &[ObservedAction], children: &BTreeSet<String>) -> bool {
    actions
        .iter()
        .filter(|action| matches!(action.tool.as_str(), "Agent" | "Task"))
        .count()
        > children.len()
}

fn expected_children(content: &str) -> io::Result<BTreeSet<String>> {
    let mut children = BTreeSet::new();
    for line in content.lines().filter(|line| !line.trim().is_empty()) {
        let record: Value = serde_json::from_str(line)?;
        if let Some(id) = record["toolUseResult"]["agentId"].as_str() {
            safe_component(id).map_err(io::Error::other)?;
            children.insert(id.to_owned());
        }
    }
    Ok(children)
}

fn read_child(
    root: &Path,
    path: &Path,
    parent: &str,
    seat: &str,
) -> io::Result<(String, Vec<ObservedAction>, BTreeSet<String>)> {
    let id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.strip_prefix("agent-"))
        .ok_or_else(invalid_data)?;
    safe_component(id).map_err(io::Error::other)?;
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(invalid_data());
    }
    contained_file(root, path).map_err(io::Error::other)?;
    let content = fs::read_to_string(path)?;
    verify_child_identity(&content, parent, id)?;
    let mut actions = parse_claude_transcript_jsonl(&content, seat);
    for action in &mut actions {
        action.conversation_id = Some(id.to_owned());
        action.source_ref =
            action
                .source_ref
                .replacen("claude-transcript:", &format!("claude-subagent:{id}:"), 1);
    }
    Ok((id.to_owned(), actions, expected_children(&content)?))
}

fn verify_child_identity(content: &str, parent: &str, id: &str) -> io::Result<()> {
    let mut verified = false;
    for line in content.lines().filter(|line| !line.trim().is_empty()) {
        let record: Value = serde_json::from_str(line)?;
        let session = record["sessionId"].as_str();
        let agent = record["agentId"].as_str();
        if session.is_some_and(|session| session != parent)
            || agent.is_some_and(|agent| agent != id)
        {
            return Err(invalid_data());
        }
        verified |= session == Some(parent) && agent == Some(id);
    }
    if verified {
        Ok(())
    } else {
        Err(invalid_data())
    }
}

fn invalid_data() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Unverified Claude subagent transcript",
    )
}
