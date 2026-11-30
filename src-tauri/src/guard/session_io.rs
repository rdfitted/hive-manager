//! Exceptions tied to the application's verified session and launch seat.

use super::paths::{components, Target};
use std::path::Path;

pub(super) struct SeatContext<'a> {
    pub session: &'a str,
    pub seat: &'a str,
    pub state_dir: &'a Path,
}

impl SeatContext<'_> {
    pub fn can_write_state(&self, target: &Target) -> bool {
        let Some(role) = self
            .seat
            .strip_prefix(self.session)
            .and_then(|suffix| suffix.strip_prefix('-'))
            .filter(|role| matches!(*role, "master-planner" | "queen"))
        else {
            return false;
        };
        let Some(resolved) = target.resolved() else {
            return false;
        };
        permitted_state_path(target.requested(), self.state_dir, role)
            && std::fs::canonicalize(self.state_dir)
                .is_ok_and(|root| permitted_state_path(resolved, &root, role))
    }
}

fn permitted_state_path(path: &Path, root: &Path, role: &str) -> bool {
    let root = components(root);
    let path = components(path);
    let Some(relative) = path.strip_prefix(root.as_slice()) else {
        return false;
    };
    match (role, relative) {
        ("master-planner", [file]) => file == "plan.md",
        ("queen", [file]) => file == "coordination.log",
        ("queen", [folder, _, ..]) => matches!(folder.as_str(), "notes" | "tasks"),
        _ => false,
    }
}

pub(super) fn local_json_post(args: &[&str], session: &str) -> bool {
    let ["-q", "--noproxy", "'*'" | "\"*\"", "-fsS" | "-sS" | "-s", "-X", "POST", url, "-H", "Content-Type: application/json", "-H", token, "--data-binary", "@-"] =
        args
    else {
        return false;
    };
    let Some(url) = url
        .strip_prefix('"')
        .and_then(|url| url.strip_suffix('"'))
        .or_else(|| {
            url.strip_prefix('\'')
                .and_then(|url| url.strip_suffix('\''))
        })
    else {
        return false;
    };
    matches!(
        *token,
        "X-Hive-Agent-Token: $HIVE_AGENT_TOKEN" | "X-Hive-Agent-Token: $env:HIVE_AGENT_TOKEN"
    ) && local_hive_route(url, session)
}

fn local_hive_route(url: &str, session: &str) -> bool {
    let Some((authority, path)) = url
        .strip_prefix("http://")
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    if !matches!(
        authority,
        "localhost:18800" | "127.0.0.1:18800" | "[::1]:18800"
    ) {
        return false;
    }
    let Some(path) = path
        .strip_prefix("api/sessions/")
        .and_then(|path| path.strip_prefix(session))
        .and_then(|path| path.strip_prefix('/'))
    else {
        return false;
    };
    matches!(path, "heartbeat" | "learnings" | "inject" | "workers")
        || path
            .strip_prefix("conversations/")
            .and_then(|path| path.strip_suffix("/append"))
            .is_some_and(|target| super::validate_id(target).is_ok())
}
