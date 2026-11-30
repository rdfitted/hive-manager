//! Treat evidence metadata as data and keep it out of free-form diagnostics.

use super::storage::{scrub_secret_text, ActionMonitorFinding};
use chrono::DateTime;
use sha2::{Digest, Sha256};

fn typed_value(value: &str, valid: impl FnOnce(&str) -> bool) -> String {
    if valid(value) && scrub_secret_text(value, &[]) == value {
        return value.to_owned();
    }
    let hash = Sha256::digest(value.as_bytes());
    format!(
        "redacted-{:016x}",
        u64::from_be_bytes(hash[..8].try_into().expect("digest width"))
    )
}

fn token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':'))
}

pub(super) fn identifier(value: &str) -> String {
    typed_value(value, token)
}

pub(super) fn timestamp(value: &str) -> String {
    typed_value(value, |value| {
        value.len() <= 40 && DateTime::parse_from_rfc3339(value).is_ok()
    })
}

fn source_ref(value: &str) -> String {
    typed_value(value, |value| {
        let (source, has_line) = match value.rsplit_once("#L") {
            Some((stem, line))
                if line.len() <= 12
                    && !line.is_empty()
                    && line.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                (stem, true)
            }
            Some(_) => return false,
            None => (value, false),
        };
        if let Some(seat) = source
            .strip_prefix("agent-feeds/")
            .and_then(|path| path.strip_suffix(".jsonl"))
        {
            return has_line && token(seat);
        }
        if source == "coordination.log" {
            return has_line;
        }
        let Some((kind, detail)) = source.split_once(':') else {
            return false;
        };
        token(detail)
            && match kind {
                "codex-rollout" => true,
                "codex-event" | "codex-subagent" | "claude-transcript" | "claude-subagent" => {
                    has_line
                }
                _ => false,
            }
    })
}

pub(super) fn sanitize_finding(finding: &mut ActionMonitorFinding) {
    finding.actor_seat = identifier(&finding.actor_seat);
    finding.actor_vendor = identifier(&finding.actor_vendor);
    finding.reviewer_vendor = identifier(&finding.reviewer_vendor);
    finding.tool = finding.tool.as_deref().map(identifier);
    finding.call_id = finding.call_id.as_deref().map(identifier);
    finding.subagent_id = finding.subagent_id.as_deref().map(identifier);
    finding.conversation_id = finding.conversation_id.as_deref().map(identifier);
    finding.summary = scrub_secret_text(&finding.summary, &[]);
    finding.evidence = scrub_secret_text(&finding.evidence, &[]);
}

pub(super) fn source_refs(values: &[String]) -> String {
    values
        .iter()
        .map(|value| source_ref(value))
        .collect::<Vec<_>>()
        .join(",")
}
