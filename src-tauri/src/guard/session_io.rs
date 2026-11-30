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
        let Some(role) = self.role() else {
            return false;
        };
        let Some(resolved) = target.resolved() else {
            return false;
        };
        let permit = |path: &Path, root: &Path| self.permits_path(path, root, role);
        permit(target.requested(), self.state_dir)
            && std::fs::canonicalize(self.state_dir).is_ok_and(|root| permit(resolved, &root))
    }

    pub fn can_write_worktree_learning(&self, target: &Target, worktree: &Path) -> bool {
        if !self.role().is_some_and(learning_role) {
            return false;
        }
        let relative = Path::new(".hive-manager")
            .join(self.session)
            .join("learnings.pending.jsonl");
        components(target.requested()) == components(&worktree.join(&relative))
            && target.resolved().is_some_and(|resolved| {
                std::fs::canonicalize(worktree)
                    .is_ok_and(|root| components(resolved) == components(&root.join(relative)))
            })
    }

    pub fn role(&self) -> Option<&str> {
        self.seat.strip_prefix(self.session)?.strip_prefix('-')
    }

    pub fn trusted_broker(&self, executable: &Path) -> bool {
        let record = super::BrokerExecutable::path(self.state_dir, self.seat);
        super::read_bounded(&record)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<super::BrokerExecutable>(&bytes).ok())
            .is_some_and(|broker| broker.matches(executable))
    }

    pub fn local_request(&self, args: &[&str]) -> bool {
        if local_json_post(args, self.session) {
            return true;
        }
        let mut args = args.iter().copied().peekable();
        while let Some("-s" | "-S" | "-sS" | "-f" | "-fsS") = args.peek().copied() {
            args.next();
        }
        if args.next() != Some("-X") {
            return false;
        }
        let Some(method) = args.next() else {
            return false;
        };
        let Some(url) = args.next().and_then(quoted_string) else {
            return false;
        };
        let Some(route) = local_session_route(url, self.session) else {
            return false;
        };
        if !self.may_request(method, route) {
            return false;
        }
        inline_json_options(args)
    }

    fn may_request(&self, method: &str, route: &str) -> bool {
        match (method, route) {
            ("POST", "complete") => self.may_write_milestone(),
            ("PUT", "retirement") => self.role() == Some("queen"),
            ("POST", route) if route.ends_with("/release") => {
                self.role() == Some("queen")
                    && route
                        .strip_prefix("workers/")
                        .and_then(|route| route.strip_suffix("/release"))
                        .is_some_and(|id| {
                            super::validate_id(id).is_ok()
                                && id
                                    .strip_prefix(self.session)
                                    .and_then(|suffix| suffix.strip_prefix('-'))
                                    .is_some_and(|suffix| !suffix.is_empty())
                        })
            }
            ("DELETE", route) => {
                self.role() == Some("queen")
                    && route
                        .strip_prefix("learnings/")
                        .is_some_and(|id| super::validate_id(id).is_ok())
            }
            ("POST", _) => self.may_post(route),
            _ => false,
        }
    }

    fn may_post(&self, route: &str) -> bool {
        match route {
            "qa/verdict" | "qa-workers" => self.role() == Some("evaluator"),
            "prince/verdict" => self.role() == Some("prince"),
            "milestone-ready" => self.may_write_milestone(),
            "planners" | "resolver/launch" => self.role() == Some("queen"),
            _ => is_coordination_route(route),
        }
    }

    fn may_write_milestone(&self) -> bool {
        match self.role() {
            Some("queen") => true,
            Some("worker-1") => {
                let record = self
                    .state_dir
                    .join(super::SEAT_DIR)
                    .join(super::SOLO_MILESTONE_SEAT);
                super::read_bounded(&record).is_ok_and(|bytes| bytes == self.seat.as_bytes())
            }
            _ => false,
        }
    }

    fn permits_path(&self, path: &Path, root: &Path, role: &str) -> bool {
        let root = components(root);
        let path = components(path);
        let Some(relative) = path.strip_prefix(root.as_slice()) else {
            return false;
        };
        match relative {
            [file] if role == "master-planner" => file == "plan.md",
            [file] if role == "queen" => file == "coordination.log",
            [folder, file] if folder == "contracts" && file == "milestone-1.md" => {
                self.may_write_milestone()
            }
            [folder, file] if folder == "peer" && file == "milestone-ready.json" => {
                self.may_write_milestone()
            }
            [folder, _, ..] if role == "queen" => matches!(folder.as_str(), "notes" | "tasks"),
            [folder, file] if folder == "tasks" => owns_task_file(role, file),
            [folder, file] if folder == "evaluation" && role == "judge" => {
                matches!(file.as_str(), "decision.md" | "verdict.md")
            }
            [folder, rounds, round, file] if folder == "debate" && rounds == "rounds" => {
                self.owns_debate_argument(role, round, file)
            }
            [file] if learning_role(role) => file == "learnings.pending.jsonl",
            _ => false,
        }
    }

    fn owns_debate_argument(&self, role: &str, round: &str, file: &str) -> bool {
        let Some((index, seat_round)) = debate_role(role) else {
            return false;
        };
        if round != format!("round-{seat_round}") {
            return false;
        }
        let project_config = self.state_dir.join("debate-config.json");
        super::read_bounded(&project_config)
            .ok()
            .and_then(|data| serde_json::from_slice::<DebateRoster>(&data).ok())
            .is_some_and(|roster| {
                roster.debaters.iter().any(|debater| {
                    debater.index == index
                        && super::validate_id(&debater.slug).is_ok()
                        && file == format!("{}.md", debater.slug)
                })
            })
    }
}

fn learning_role(role: &str) -> bool {
    numbered_role(role, "worker-") || numbered_role(role, "fusion-") || swarm_worker(role)
}

#[derive(serde::Deserialize)]
struct DebateRoster {
    debaters: Vec<DebateSeat>,
}

#[derive(serde::Deserialize)]
struct DebateSeat {
    index: u8,
    slug: String,
}

fn owns_task_file(role: &str, file: &str) -> bool {
    ((["worker-", "qa-worker-", "planner-"]
        .iter()
        .any(|prefix| numbered_role(role, prefix))
        || swarm_worker(role))
        && file == format!("{role}-task.md"))
        || role
            .strip_prefix("fusion-")
            .and_then(number)
            .is_some_and(|index| file == format!("fusion-variant-{index}-task.md"))
        || debate_role(role).is_some_and(|(index, round)| {
            file == format!("debate-debater-{index}-round-{round}-task.md")
        })
}

fn swarm_worker(role: &str) -> bool {
    role.strip_prefix("planner-")
        .and_then(|suffix| suffix.split_once("-worker-"))
        .is_some_and(|(planner, worker)| number(planner).is_some() && number(worker).is_some())
}

fn debate_role(role: &str) -> Option<(u8, u8)> {
    let (index, round) = role.strip_prefix("debate-")?.split_once("-r")?;
    Some((number(index)?, number(round)?))
}

fn numbered_role(role: &str, prefix: &str) -> bool {
    role.strip_prefix(prefix).and_then(number).is_some()
}

fn number(text: &str) -> Option<u8> {
    let number = text.parse::<u8>().ok()?;
    (number > 0 && text == number.to_string()).then_some(number)
}

pub(super) fn local_json_post(args: &[&str], session: &str) -> bool {
    let ["-q", "--noproxy", "'*'" | "\"*\"", "-fsS" | "-sS" | "-s", "-X", "POST", url, "-H", "Content-Type: application/json", "-H", token, "--data-binary", "@-"] =
        args
    else {
        return false;
    };
    let Some(url) = quoted_string(url) else {
        return false;
    };
    matches!(
        *token,
        "X-Hive-Agent-Token: $HIVE_AGENT_TOKEN" | "X-Hive-Agent-Token: $env:HIVE_AGENT_TOKEN"
    ) && local_session_route(url, session).is_some_and(is_coordination_route)
}

fn quoted_string(raw: &str) -> Option<&str> {
    let quote = raw.chars().next()?;
    if matches!(quote, '"' | '\'') {
        raw.strip_prefix(quote)?.strip_suffix(quote)
    } else {
        None
    }
}

fn local_session_route<'a>(url: &'a str, session: &str) -> Option<&'a str> {
    let (authority, path) = url
        .strip_prefix("http://")
        .and_then(|rest| rest.split_once('/'))?;
    if !matches!(
        authority,
        "localhost:18800" | "127.0.0.1:18800" | "[::1]:18800"
    ) {
        return None;
    }
    path.strip_prefix("api/sessions/")?
        .strip_prefix(session)?
        .strip_prefix('/')
}

fn is_coordination_route(path: &str) -> bool {
    matches!(path, "heartbeat" | "learnings" | "inject" | "workers")
        || path
            .strip_prefix("conversations/")
            .and_then(|path| path.strip_suffix("/append"))
            .is_some_and(|target| super::validate_id(target).is_ok())
}

fn inline_json_options<'a>(mut args: impl Iterator<Item = &'a str>) -> bool {
    let mut body = false;
    while let Some(flag) = args.next() {
        match (flag, args.next()) {
            (
                "-H",
                Some(
                    "Content-Type: application/json"
                    | "X-Hive-Agent-Token: $HIVE_AGENT_TOKEN"
                    | "X-Hive-Agent-Token: $env:HIVE_AGENT_TOKEN",
                ),
            ) => {}
            ("-d" | "--data" | "--data-raw", Some(value)) if !body => {
                body = true;
                if !serde_json::from_str::<serde_json::Value>(value)
                    .is_ok_and(|value| value.is_object())
                {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// Only the renderer's single, quoted JSON here-document is data. Keep all
/// other shell lines in the ordinary parser, including any trailing commands.
pub(super) fn rendered_heartbeat_command(command: &str) -> Option<&str> {
    let command = if command.starts_with("# Execute this Bash block using installed Git Bash.") {
        command.split_once('\n')?.1
    } else {
        command
    };
    if !command.starts_with("cat <<'JSON' | curl") {
        return None;
    }
    let mut offset = 0;
    for line in command.split_inclusive('\n') {
        offset += line.len();
        if !line.trim_end().ends_with('\\') {
            break;
        }
    }
    let header = command[..offset].trim_end();
    if !header.ends_with("--data-binary @-") {
        return None;
    }
    let body = command[offset..].trim_end().strip_suffix("\nJSON")?;
    if body.lines().count() != 1
        || !serde_json::from_str::<serde_json::Value>(body)
            .ok()?
            .is_object()
    {
        return None;
    }
    Some(header)
}
