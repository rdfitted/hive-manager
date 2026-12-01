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

    pub fn local_request(&self, request: &LocalRequest<'_>) -> bool {
        self.role().is_some()
            && request.session == self.session
            && self.may_request(request.method, request.route)
    }

    fn may_request(&self, method: &str, route: &str) -> bool {
        match (method, route) {
            (
                "GET",
                "" | "workers" | "work-graph" | "queue" | "planners" | "evaluators" | "project-dna"
                | "learnings",
            ) => true,
            ("GET", route) => route
                .strip_prefix("conversations/")
                .is_some_and(|id| super::validate_id(id).is_ok()),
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

pub(super) struct LocalRequest<'a> {
    session: &'a str,
    route: &'a str,
    method: &'a str,
    pub body: Option<&'a str>,
    pub bare_noproxy: bool,
}

impl<'a> LocalRequest<'a> {
    pub fn curl(args: &[&'a str]) -> Option<Self> {
        // A request that carries the agent token must provably stay on
        // loopback: `-q` as curl's first argument skips the user's .curlrc, and
        // `--noproxy '*'` keeps proxy settings from routing it elsewhere.
        let config_suppressed = args.first() == Some(&"-q");
        let mut sensitive = false;
        let mut args = args.iter().copied();
        let (mut method, mut url, mut body) = (None, None, None);
        let mut bare_noproxy = false;
        let mut no_proxy = false;
        while let Some(arg) = args.next() {
            match arg {
                "-s" | "-S" | "-f" | "-q" | "-sS" | "-fsS" | "--silent" | "--show-error"
                | "--fail" => {}
                "--noproxy" => {
                    match args.next()? {
                        "*" => bare_noproxy = true,
                        "'*'" | "\"*\"" => {}
                        _ => return None,
                    }
                    no_proxy = true;
                }
                "-X" | "--request" if method.is_none() => method = Some(args.next()?),
                "-H" | "--header" => {
                    let header = args.next()?;
                    if !allowed_header(header) {
                        return None;
                    }
                    sensitive |= header.starts_with("X-Hive-Agent-Token:");
                }
                "-d" | "--data" | "--data-raw" | "--data-binary" if body.is_none() => {
                    let value = args.next()?;
                    if !(json_object(value) || value == "@-" && arg != "--data-raw") {
                        return None;
                    }
                    body = Some(value);
                }
                _ if url.is_none() && arg.starts_with("http://") => url = Some(arg),
                _ => return None,
            }
        }
        if sensitive && !(config_suppressed && no_proxy) {
            return None;
        }
        let mut request = Self::new(url?, method, body)?;
        request.bare_noproxy = bare_noproxy;
        Some(request)
    }

    pub fn powershell(args: &[&'a str]) -> Option<Self> {
        let mut args = args.iter().copied();
        let (mut method, mut url, mut body) = (None, None, None);
        let (mut content_type, mut headers) = (false, false);
        let (mut no_proxy, mut no_redirect) = (false, false);
        while let Some(arg) = args.next() {
            // -NoProxy is a switch: bypass every proxy so the request stays on
            // loopback. -MaximumRedirection 0 keeps a redirect from sending the
            // token and body anywhere else.
            if arg.eq_ignore_ascii_case("-noproxy") && !no_proxy {
                no_proxy = true;
                continue;
            }
            let value = args.next()?;
            match arg.to_ascii_lowercase().as_str() {
                "-maximumredirection" if !no_redirect && value == "0" => no_redirect = true,
                "-uri" if url.is_none() => url = Some(value),
                "-method" if method.is_none() => {
                    method = Some(match value.to_ascii_uppercase().as_str() {
                        "GET" => "GET",
                        "POST" => "POST",
                        "PUT" => "PUT",
                        "DELETE" => "DELETE",
                        _ => return None,
                    });
                }
                "-contenttype" if !content_type && value == "application/json" => {
                    content_type = true
                }
                "-headers" if !headers && token_hashtable(value, &mut args) => headers = true,
                "-body" if body.is_none() && (json_object(value) || body_variable(value)) => {
                    body = Some(value);
                }
                _ => return None,
            }
        }
        if headers && !(no_proxy && no_redirect) {
            return None;
        }
        // PowerShell defaults to GET even when -Body is supplied.
        Self::new(url?, Some(method.unwrap_or("GET")), body)
    }

    fn new(url: &'a str, method: Option<&'a str>, body: Option<&'a str>) -> Option<Self> {
        let method = method.unwrap_or(if body.is_some() { "POST" } else { "GET" });
        if !matches!(method, "GET" | "POST" | "PUT" | "DELETE") || method == "GET" && body.is_some()
        {
            return None;
        }
        let (session, route) = local_session_route(url, method)?;
        Some(Self {
            session,
            route,
            method,
            body,
            bare_noproxy: false,
        })
    }
}

fn allowed_header(value: &str) -> bool {
    matches!(
        value,
        "Content-Type: application/json"
            | "X-Hive-Agent-Token: $HIVE_AGENT_TOKEN"
            | "X-Hive-Agent-Token: $env:HIVE_AGENT_TOKEN"
    )
}

fn token_hashtable<'a>(first: &'a str, args: &mut impl Iterator<Item = &'a str>) -> bool {
    let Some(first) = first.strip_prefix("@{") else {
        return false;
    };
    let mut table = first.to_owned();
    while !table.ends_with('}') {
        let Some(part) = args.next() else {
            return false;
        };
        table.push(' ');
        table.push_str(part);
    }
    table
        .strip_suffix('}')
        .and_then(|table| table.split_once('='))
        .is_some_and(|(key, value)| {
            key.trim().eq_ignore_ascii_case("X-Hive-Agent-Token")
                && value.trim().eq_ignore_ascii_case("$env:HIVE_AGENT_TOKEN")
        })
}

/// True when the arguments name at least one URL and every one of them is the
/// loopback Hive Manager API (`localhost`, `127.0.0.1` or `[::1]` on 18800),
/// with no userinfo. curl accepts several URLs in one call, so a single
/// external URL anywhere makes this false.
pub(super) fn only_local_hive_urls(args: &[&str]) -> bool {
    let urls: Vec<&str> = args
        .iter()
        .map(|arg| arg.trim_matches(|c| c == '"' || c == '\''))
        .filter(|arg| arg.contains("://"))
        .collect();
    !urls.is_empty()
        && urls.iter().all(|url| {
            url.strip_prefix("http://")
                .and_then(|rest| rest.split('/').next())
                .is_some_and(|authority| {
                    matches!(
                        authority,
                        "localhost:18800" | "127.0.0.1:18800" | "[::1]:18800"
                    )
                })
        })
}

pub(super) fn body_variable(value: &str) -> bool {
    value.strip_prefix('$').is_some_and(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
}

pub(super) fn json_object(value: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(value).is_ok_and(|value| value.is_object())
}

pub(super) fn hive_api_port(url: &str) -> bool {
    url.split_once("://").is_some_and(|(_, rest)| {
        rest.trim_start_matches(['/', '\\'])
            .split(['/', '\\', '?', '#'])
            .next()
            .is_some_and(|authority| {
                authority.split('@').any(|part| {
                    part.rsplit_once(':')
                        .is_some_and(|(_, port)| port.parse() == Ok(18800u16))
                })
            })
    })
}

fn local_session_route<'a>(url: &'a str, method: &str) -> Option<(&'a str, &'a str)> {
    let (authority, path) = url.strip_prefix("http://")?.split_once('/')?;
    if !matches!(
        authority,
        "localhost:18800" | "127.0.0.1:18800" | "[::1]:18800"
    ) {
        return None;
    }
    let (path, query) = path
        .split_once('?')
        .map_or((path, None), |(path, query)| (path, Some(query)));
    let path = path.strip_prefix("api/sessions/")?;
    let (session, route) = path.split_once('/').unwrap_or((path, ""));
    super::validate_id(session).ok()?;
    if (!route.is_empty()
        && !route
            .split('/')
            .all(|part| super::validate_id(part).is_ok()))
        || path.ends_with('/')
    {
        return None;
    }
    if let Some(query) = query {
        if method != "GET" || !read_query(route, query) {
            return None;
        }
    }
    Some((session, route))
}

fn read_query(route: &str, query: &str) -> bool {
    query.split('&').all(|item| {
        let Some((key, value)) = item.split_once('=') else {
            return false;
        };
        let allowed = match route {
            "learnings" => matches!(key, "category" | "keywords"),
            route if route.starts_with("conversations/") => key == "since",
            _ => false,
        };
        allowed
            && !value.is_empty()
            && value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(byte, b'-' | b'_' | b',' | b':' | b'.' | b'+')
            })
    })
}

fn is_coordination_route(path: &str) -> bool {
    matches!(path, "heartbeat" | "learnings" | "inject" | "workers")
        || path
            .strip_prefix("conversations/")
            .and_then(|path| path.strip_suffix("/append"))
            .is_some_and(|target| super::validate_id(target).is_ok())
}

/// Only the renderer's single, quoted JSON here-document is data. Keep all
/// other shell lines in the ordinary parser, including any trailing commands.
pub(super) fn rendered_heartbeat_command(command: &str) -> Option<&str> {
    let command = if command.starts_with("# Execute this Bash block using installed Git Bash.") {
        command.split_once('\n')?.1
    } else {
        command
    };
    if !command.starts_with("cat <<'JSON' | curl ")
        && !command.starts_with("cat <<'JSON' | curl.exe ")
    {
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
    let body = command[offset..].trim_end().strip_suffix("\nJSON")?;
    if body.lines().count() != 1 || !json_object(body) {
        return None;
    }
    Some(header)
}
