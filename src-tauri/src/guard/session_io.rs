//! Exceptions tied to the application's verified session and launch seat.

use super::paths::{components, long_spelling, reserved_component, within_protected, Target};
use std::path::{Path, PathBuf};

pub(super) const DEFAULT_HIVE_API_PORT: u16 = 18800;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WorktreeSessionWrite {
    NotOwnWorktreeSession,
    Allowed,
    RoutineDeny,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WorktreeDirOp {
    Default,
    Create,
    Delete,
}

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

    /// Classifies a write against `<own worktree>/.hive-manager/<own session id>/...`.
    /// Requires both requested and resolved paths inside the seat's own worktree session
    /// folder, disjoint from `state_dir`, and never downgrades reserved guard/verdict names.
    pub fn classify_worktree_session_write(
        &self,
        target: &Target,
        cwd: &Path,
        worktree: &Path,
        dir_op: WorktreeDirOp,
    ) -> WorktreeSessionWrite {
        let Some(role) = self.role() else {
            return WorktreeSessionWrite::NotOwnWorktreeSession;
        };
        if self.session.is_empty() || super::validate_id(self.session).is_err() {
            return WorktreeSessionWrite::NotOwnWorktreeSession;
        }
        let req_path = components(target.requested());
        if !req_path.windows(2).any(|pair| {
            pair[0].eq_ignore_ascii_case(".hive-manager")
                && pair[1].eq_ignore_ascii_case(self.session)
        }) {
            return WorktreeSessionWrite::NotOwnWorktreeSession;
        }
        let Some(resolved) = target.resolved() else {
            return WorktreeSessionWrite::NotOwnWorktreeSession;
        };
        if !dotdot_prefixes_are_real_dirs(target.raw(), cwd) {
            return WorktreeSessionWrite::NotOwnWorktreeSession;
        }
        let Ok(canonical_worktree) = std::fs::canonicalize(worktree) else {
            return WorktreeSessionWrite::NotOwnWorktreeSession;
        };
        let requested_worktree =
            long_spelling(worktree).unwrap_or_else(|_| worktree.to_path_buf());
        let session_suffix = Path::new(".hive-manager").join(self.session);
        let req_root = components(&requested_worktree.join(&session_suffix));
        let res_root = components(&canonical_worktree.join(&session_suffix));
        let res_path = components(resolved);
        let (Some(req_rel), Some(res_rel)) = (
            req_path.strip_prefix(req_root.as_slice()),
            res_path.strip_prefix(res_root.as_slice()),
        ) else {
            return WorktreeSessionWrite::NotOwnWorktreeSession;
        };
        if target.either(|path| within_protected(path, self.state_dir)) {
            return WorktreeSessionWrite::NotOwnWorktreeSession;
        }
        if is_reserved_guard_or_verdict_relative(req_rel)
            || is_reserved_guard_or_verdict_relative(res_rel)
        {
            return WorktreeSessionWrite::NotOwnWorktreeSession;
        }
        match dir_op {
            WorktreeDirOp::Create => {
                if permits_worktree_evidence_dir(req_rel) && permits_worktree_evidence_dir(res_rel)
                {
                    return WorktreeSessionWrite::Allowed;
                }
            }
            WorktreeDirOp::Default if !is_directory_target(target, resolved) => {
                if learning_role(role)
                    && req_rel == ["learnings.pending.jsonl"]
                    && res_rel == ["learnings.pending.jsonl"]
                {
                    return WorktreeSessionWrite::Allowed;
                }
                if permits_worktree_session_file(req_rel)
                    && permits_worktree_session_file(res_rel)
                {
                    return WorktreeSessionWrite::Allowed;
                }
            }
            WorktreeDirOp::Default | WorktreeDirOp::Delete => {}
        }
        WorktreeSessionWrite::RoutineDeny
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
            // The maintain-check protocol (session/maintain_gate.rs) tells every
            // seat to write its own verdict under `evidence/maintain-check/` and to
            // append to `state/maintain-check.jsonl`. `<agent>-app.json` is the
            // app's verdict, which gates completion, so no seat may write it.
            // Only these files: the folders themselves stay protected, since a
            // path-only rule can't tell `mkdir` from `rm -rf` of a folder holding
            // the app's verdicts. `provision` creates the folders instead.
            [folder, sub, file] if folder == "evidence" && sub == "maintain-check" => {
                maintain_evidence_name(file)
            }
            [folder, file] if folder == "state" && file == "maintain-check.jsonl" => true,
            [file] if role == "master-planner" => file == "plan.md",
            // The Queen keeps review notes under `notes/`, and her protocol
            // creates the folder (`mkdir -p notes`) before the first note (#499).
            [file] if role == "queen" => file == "coordination.log" || file == "notes",
            [folder, file] if folder == "contracts" && file == "milestone-1.md" => {
                self.may_write_milestone()
            }
            [folder, file] if folder == "peer" && file == "milestone-ready.json" => {
                self.may_write_milestone()
            }
            [folder, _, ..] if folder == "reports" && matches!(role, "queen" | "master-planner") => {
                true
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
    pub body_file: Option<&'a str>,
    pub bare_noproxy: bool,
    pub direct_flags: bool,
}

impl<'a> LocalRequest<'a> {
    pub fn curl(args: &[&'a str], hive_api_port: u16) -> Option<Self> {
        let saw_q = args.first() == Some(&"-q");
        let mut args = args.iter().copied();
        let (mut method, mut url, mut body, mut body_file) = (None, None, None, None);
        let mut bare_noproxy = false;
        let mut no_proxy = false;
        while let Some(arg) = args.next() {
            match arg {
                "-s" | "-S" | "-f" | "-q" | "-sS" | "-fsS" | "-sSf" | "-fs" | "-sf" | "-i"
                | "-g" | "-4" | "-6" | "--silent" | "--show-error" | "--fail"
                | "--fail-with-body" | "--include" | "--globoff" | "--no-progress-meter"
                | "--http1.1" | "--http2" | "--ipv4" | "--ipv6" => {}
                "-m" | "--max-time" | "--connect-timeout" => {
                    let value = args.next()?;
                    if !is_timeout_number(value) {
                        return None;
                    }
                }
                _ if arg.starts_with("--max-time=") || arg.starts_with("--connect-timeout=") => {
                    let (_, value) = arg.split_once('=')?;
                    if !is_timeout_number(value) {
                        return None;
                    }
                }
                "--noproxy" => {
                    match args.next()? {
                        "*" => bare_noproxy = true,
                        "'*'" | "\"*\"" => {}
                        _ => return None,
                    }
                    no_proxy = true;
                }
                _ if arg.starts_with("--noproxy=") => {
                    let (_, value) = arg.split_once('=')?;
                    match value {
                        "*" => bare_noproxy = true,
                        "'*'" | "\"*\"" => {}
                        _ => return None,
                    }
                    no_proxy = true;
                }
                "-X" | "--request" if method.is_none() => method = Some(args.next()?),
                _ if method.is_none()
                    && (arg.starts_with("--request=") || arg.starts_with("-X") && arg.len() > 2) =>
                {
                    let value = arg
                        .strip_prefix("--request=")
                        .or_else(|| arg.strip_prefix("-X"))?;
                    method = Some(value);
                }
                "-H" | "--header" if allowed_header(args.next()?) => {}
                _ if arg.starts_with("--header=") => {
                    let (_, value) = arg.split_once('=')?;
                    if !allowed_header(value) {
                        return None;
                    }
                }
                "-d" | "--data" | "--data-raw" | "--data-binary" | "--json" if body.is_none() => {
                    let value = args.next()?;
                    let (parsed_body, parsed_file) =
                        parse_curl_body(value, arg == "--data-raw")?;
                    body = Some(parsed_body);
                    body_file = parsed_file;
                }
                _ if body.is_none()
                    && (arg.starts_with("--data=")
                        || arg.starts_with("--data-raw=")
                        || arg.starts_with("--data-binary=")
                        || arg.starts_with("--json=")
                        || (arg.starts_with("-d") && arg.len() > 2)) =>
                {
                    let is_raw = arg.starts_with("--data-raw=");
                    let value = arg
                        .strip_prefix("--data=")
                        .or_else(|| arg.strip_prefix("--data-raw="))
                        .or_else(|| arg.strip_prefix("--data-binary="))
                        .or_else(|| arg.strip_prefix("--json="))
                        .or_else(|| arg.strip_prefix("-d"))?;
                    let (parsed_body, parsed_file) = parse_curl_body(value, is_raw)?;
                    body = Some(parsed_body);
                    body_file = parsed_file;
                }
                "--url" if url.is_none() => url = Some(args.next()?),
                _ if url.is_none() && arg.starts_with("--url=") => {
                    url = Some(arg.strip_prefix("--url=")?);
                }
                _ if url.is_none() && strip_http_scheme(arg).is_some() => url = Some(arg),
                _ => return None,
            }
        }
        // curl expands `{a,b}` and `[1-3]` in URLs, which could address other
        // sessions' routes. Local requests take a literal path only.
        if url.is_some_and(url_has_glob) {
            return None;
        }
        let mut request = Self::new(url?, method, body, body_file, hive_api_port)?;
        request.bare_noproxy = bare_noproxy;
        request.direct_flags = saw_q && no_proxy;
        Some(request)
    }

    pub fn powershell(args: &[&'a str], hive_api_port: u16) -> Option<Self> {
        let mut args = args.iter().copied();
        let (mut method, mut url, mut body) = (None, None, None);
        let (mut content_type, mut headers) = (false, false);
        let (mut no_proxy, mut no_redirect) = (false, false);
        while let Some(arg) = args.next() {
            if !arg.starts_with('-') {
                if url.is_none() && strip_http_scheme(arg).is_some() {
                    url = Some(arg);
                    continue;
                }
                return None;
            }
            let (param, attached) = match arg.split_once(':') {
                Some((name, value)) => (name, Some(value)),
                None => (arg, None),
            };
            match param.to_ascii_lowercase().as_str() {
                "-noproxy" if attached.is_none() && !no_proxy => {
                    no_proxy = true;
                }
                "-usebasicparsing" | "-skiphttperrorcheck" if attached.is_none() => {}
                "-maximumredirection" => {
                    let value = attached.or_else(|| args.next())?;
                    if no_redirect || value != "0" {
                        return None;
                    }
                    no_redirect = true;
                }
                "-uri" if url.is_none() => {
                    url = Some(attached.or_else(|| args.next())?);
                }
                "-method" if method.is_none() => {
                    let value = attached.or_else(|| args.next())?;
                    method = Some(match value.to_ascii_uppercase().as_str() {
                        "GET" => "GET",
                        "POST" => "POST",
                        "PUT" => "PUT",
                        "DELETE" => "DELETE",
                        _ => return None,
                    });
                }
                "-contenttype" if !content_type => {
                    let value = attached.or_else(|| args.next())?;
                    if !value.eq_ignore_ascii_case("application/json") {
                        return None;
                    }
                    content_type = true;
                }
                "-headers" if !headers => {
                    let value = attached.or_else(|| args.next())?;
                    if !token_hashtable(value, &mut args) {
                        return None;
                    }
                    headers = true;
                }
                "-body" if body.is_none() => {
                    let value = attached.or_else(|| args.next())?;
                    if !(json_object(value) || body_variable(value)) {
                        return None;
                    }
                    body = Some(value);
                }
                "-timeoutsec" => {
                    let value = attached.or_else(|| args.next())?;
                    if !is_timeout_number(value) {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        // PowerShell defaults to GET even when -Body is supplied.
        let mut request = Self::new(url?, Some(method.unwrap_or("GET")), body, None, hive_api_port)?;
        request.direct_flags = no_proxy && no_redirect;
        Some(request)
    }

    fn new(
        url: &'a str,
        method: Option<&'a str>,
        body: Option<&'a str>,
        body_file: Option<&'a str>,
        hive_api_port: u16,
    ) -> Option<Self> {
        let method = method.unwrap_or(if body.is_some() { "POST" } else { "GET" });
        if !matches!(method, "GET" | "POST" | "PUT" | "DELETE") || method == "GET" && body.is_some()
        {
            return None;
        }
        let (session, route) = local_session_route(url, method, hive_api_port)?;
        Some(Self {
            session,
            route,
            method,
            body,
            body_file,
            bare_noproxy: false,
            direct_flags: false,
        })
    }
}

fn is_timeout_number(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 8
        && value.bytes().all(|byte| byte.is_ascii_digit() || byte == b'.')
        && value.parse::<f64>().is_ok_and(|seconds| seconds > 0.0)
}

fn parse_curl_body<'a>(value: &'a str, is_raw: bool) -> Option<(&'a str, Option<&'a str>)> {
    if json_object(value) || (!is_raw && value == "@-") {
        return Some((value, None));
    }
    if !is_raw {
        if let Some(path) = value.strip_prefix('@') {
            if safe_local_body_file(path) {
                return Some((value, Some(path)));
            }
        }
    }
    None
}

fn safe_local_body_file(path: &str) -> bool {
    if !super::command::safe_worktree_relative_script(path) {
        return false;
    }
    !path.replace('\\', "/").split('/').any(|part| {
        let lower = part.to_ascii_lowercase();
        lower.starts_with(".env")
            || matches!(
                lower.as_str(),
                ".secrets" | ".ssh" | ".codex" | ".claude" | ".gemini" | ".git" | ".agents"
            )
            || lower.ends_with(".pem")
    })
}

fn allowed_header(value: &str) -> bool {
    let Some((name, raw_val)) = value.split_once(':') else {
        return false;
    };
    let name = name.trim();
    let val = raw_val.trim();
    if name.eq_ignore_ascii_case("content-type") || name.eq_ignore_ascii_case("accept") {
        return val.eq_ignore_ascii_case("application/json");
    }
    if name.eq_ignore_ascii_case("x-hive-agent-token") {
        return val == "$HIVE_AGENT_TOKEN"
            || val.eq_ignore_ascii_case("$env:HIVE_AGENT_TOKEN")
            || is_literal_agent_token(val);
    }
    false
}

fn is_literal_agent_token(val: &str) -> bool {
    !val.is_empty()
        && val.len() <= 256
        && val.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
        })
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
            let key = key.trim().trim_matches(|c| c == '\'' || c == '"');
            let value = value.trim().trim_matches(|c| c == '\'' || c == '"');
            key.eq_ignore_ascii_case("X-Hive-Agent-Token")
                && (value.eq_ignore_ascii_case("$env:HIVE_AGENT_TOKEN")
                    || is_literal_agent_token(value))
        })
}

fn strip_http_scheme(url: &str) -> Option<&str> {
    url.get(..7)
        .filter(|prefix| prefix.eq_ignore_ascii_case("http://"))
        .map(|_| &url[7..])
}

fn is_loopback_hive_authority(authority: &str, hive_api_port: u16) -> bool {
    if authority.contains('@') {
        return false;
    }
    let lower = authority.to_ascii_lowercase();
    let Some((host, raw_port)) = lower.rsplit_once(':') else {
        return false;
    };
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
        && raw_port.parse::<u16>() == Ok(hive_api_port)
}

/// True when the URL's path or query (after the authority, which may be the
/// bracketed IPv6 loopback `[::1]`) contains curl glob characters.
fn url_has_glob(url: &str) -> bool {
    let url = url.trim_matches(|c| c == '"' || c == '\'');
    let rest = strip_http_scheme(url).unwrap_or(url);
    let path = rest.split_once('/').map_or("", |(_, path)| path);
    path.contains(['{', '}', '[', ']'])
}

fn local_hive_url(url: &str, hive_api_port: u16) -> bool {
    let url = url.trim_matches(|c| c == '"' || c == '\'');
    if url_has_glob(url) {
        return false;
    }
    strip_http_scheme(url)
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .is_some_and(|authority| is_loopback_hive_authority(authority, hive_api_port))
}

/// True only when a client-specific parse accounts for every argument and every
/// destination is the loopback Hive API on `hive_api_port`. Any unknown option,
/// proxy setting, redirect to a non-Hive target, or positional argument that
/// isn't a local Hive URL (curl accepts hosts without a scheme) makes this
/// false, so the upload classifier stays in control.
pub(super) fn only_local_hive_destinations(
    program: &str,
    args: &[&str],
    hive_api_port: u16,
) -> bool {
    match program {
        "curl" => curl_destinations_local(args, hive_api_port),
        "invoke-webrequest" | "invoke-restmethod" | "iwr" | "irm" => {
            powershell_destination_local(args, hive_api_port)
        }
        _ => false,
    }
}

fn curl_destinations_local(args: &[&str], hive_api_port: u16) -> bool {
    const LONG_VALUE: &[&str] = &[
        "--header",
        "--data",
        "--data-raw",
        "--data-binary",
        "--data-ascii",
        "--data-urlencode",
        "--json",
        "--request",
        "--noproxy",
        "--output",
        "--form",
        "--form-string",
        "--upload-file",
        "--user-agent",
        "--referer",
        "--max-time",
        "--connect-timeout",
        "--write-out",
        "--max-redirs",
        "--retry",
        "--retry-delay",
        "--retry-max-time",
    ];
    const LONG_FLAG: &[&str] = &[
        "--silent",
        "--show-error",
        "--fail",
        "--fail-with-body",
        "--location",
        "--include",
        "--verbose",
        "--compressed",
        "--insecure",
        "--globoff",
        "--no-buffer",
        "--no-progress-meter",
        "--http1.1",
        "--http2",
        "--get",
        "--ipv4",
        "--ipv6",
    ];
    let mut urls = 0usize;
    let mut end_of_options = false;
    let mut args = args.iter().copied();
    while let Some(arg) = args.next() {
        if end_of_options {
            if !local_hive_url(arg, hive_api_port) {
                return false;
            }
            urls += 1;
            continue;
        }
        if arg == "--" {
            end_of_options = true;
        } else if let Some(url) = arg.strip_prefix("--url=") {
            if !local_hive_url(url, hive_api_port) {
                return false;
            }
            urls += 1;
        } else if arg == "--url" {
            if !args
                .next()
                .is_some_and(|url| local_hive_url(url, hive_api_port))
            {
                return false;
            }
            urls += 1;
        } else if arg.starts_with("--") {
            if let Some((flag, _value)) = arg.split_once('=') {
                if !LONG_VALUE.contains(&flag) {
                    return false;
                }
            } else if LONG_VALUE.contains(&arg) {
                if args.next().is_none() {
                    return false;
                }
            } else if !LONG_FLAG.contains(&arg) {
                // Unknown option (including --proxy, --resolve, --connect-to, --config, --next).
                return false;
            }
        } else if let Some(short) = arg.strip_prefix('-') {
            if short.is_empty() {
                return false;
            }
            let mut chars = short.chars();
            while let Some(ch) = chars.next() {
                match ch {
                    's' | 'S' | 'f' | 'q' | 'L' | 'i' | 'v' | 'k' | 'g' | 'N' | 'G' | '4' | '6' => {
                    }
                    'H' | 'd' | 'X' | 'o' | 'F' | 'T' | 'A' | 'e' | 'm' | 'w' => {
                        // Attached value (e.g. `-XPOST`, `-d@file`) consumes the rest of the token;
                        // otherwise the next argv entry is the value.
                        if chars.as_str().is_empty() && args.next().is_none() {
                            return false;
                        }
                        break;
                    }
                    // Unknown short option (including `-x` proxy, `-K` config, `-:` next).
                    _ => return false,
                }
            }
        } else if local_hive_url(arg, hive_api_port) {
            urls += 1;
        } else {
            return false;
        }
    }
    urls > 0
}

fn powershell_destination_local(args: &[&str], hive_api_port: u16) -> bool {
    const SWITCH: &[&str] = &[
        "-noproxy",
        "-usebasicparsing",
        "-skipcertificatecheck",
        "-skiphttperrorcheck",
        "-verbose",
        "-debug",
    ];
    const VALUE: &[&str] = &[
        "-method",
        "-contenttype",
        "-body",
        "-maximumredirection",
        "-headers",
        "-infile",
        "-outfile",
        "-form",
        "-timeoutsec",
        "-erroraction",
        "-ea",
    ];
    let mut urls = 0usize;
    let mut args = args.iter().copied();
    while let Some(arg) = args.next() {
        let (param, attached) = if arg.starts_with('-') {
            match arg.split_once(':') {
                Some((name, value)) => (name, Some(value)),
                None => (arg, None),
            }
        } else {
            if local_hive_url(arg, hive_api_port) {
                urls += 1;
                continue;
            }
            return false;
        };
        let lower = param.to_ascii_lowercase();
        if SWITCH.contains(&lower.as_str()) {
            if attached.is_some() {
                return false;
            }
        } else if lower == "-uri" {
            let Some(value) = attached.or_else(|| args.next()) else {
                return false;
            };
            if !local_hive_url(value, hive_api_port) {
                return false;
            }
            urls += 1;
        } else if VALUE.contains(&lower.as_str()) {
            let Some(value) = attached.or_else(|| args.next()) else {
                return false;
            };
            // A hashtable value may span several words: consume to its end.
            if value.starts_with("@{") && !value.ends_with('}') {
                if !args.by_ref().any(|part| part.ends_with('}')) {
                    return false;
                }
            }
        } else {
            // Unknown parameter (including -Proxy, -AllowInsecureRedirect).
            return false;
        }
    }
    urls > 0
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

pub(super) fn hive_api_port(url: &str, port: u16) -> bool {
    // curl expands `{a,b}` and `[1-3]` anywhere in the URL, so a globbed
    // authority (`localhost:1880{0}`) can still reach the Hive port.
    if url.contains(['{', '}', '[', ']']) {
        return true;
    }
    url.split_once("://").is_some_and(|(_, rest)| {
        rest.trim_start_matches(['/', '\\'])
            .split(['/', '\\', '?', '#'])
            .next()
            .is_some_and(|authority| {
                authority.split('@').any(|part| {
                    part.rsplit_once(':')
                        .is_some_and(|(_, raw)| raw.parse() == Ok(port))
                })
            })
    })
}

fn local_session_route<'a>(
    url: &'a str,
    method: &str,
    hive_api_port: u16,
) -> Option<(&'a str, &'a str)> {
    let (authority, path) = strip_http_scheme(url)?.split_once('/')?;
    if !is_loopback_hive_authority(authority, hive_api_port) {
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

/// A seat's own maintain-check verdict file: a plain `[a-z0-9_.-]+.json` name.
/// `<agent>-app.json` is the app's verdict and is never a seat's. The strict
/// grammar also refuses NTFS stream names (`x-app.json:y.json`), trailing dots
/// and spaces, and case variants (Windows names are case-insensitive).
fn maintain_evidence_name(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    let Some(stem) = lower.strip_suffix(".json") else {
        return false;
    };
    !stem.is_empty()
        && !stem.starts_with('.')
        && !stem.ends_with("-app")
        && stem.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn is_reserved_guard_or_verdict_relative(relative: &[String]) -> bool {
    relative.iter().any(|part| {
        let lower = part.to_ascii_lowercase();
        lower.starts_with("guard-")
            || matches!(
                lower.as_str(),
                ".hive-manager"
                    | "judgments"
                    | "tool-guard.jsonl"
                    | "hooks.json"
                    | "hooks.sha256"
                    | "zz-guard-hooks"
            )
    }) || relative
        .last()
        .is_some_and(|leaf| leaf.to_ascii_lowercase().ends_with("-app.json"))
}

fn is_directory_target(target: &Target, resolved: &Path) -> bool {
    target.raw().trim_end().ends_with(['/', '\\']) || resolved.is_dir()
}

fn permits_worktree_session_file(relative: &[String]) -> bool {
    match relative {
        [folder, rest @ ..] if folder == "evidence" && !rest.is_empty() => {
            rest.iter().all(|part| safe_worktree_evidence_component(part))
        }
        [folder, file] if folder == "state" => safe_worktree_state_jsonl_name(file),
        _ => false,
    }
}

fn permits_worktree_evidence_dir(relative: &[String]) -> bool {
    matches!(
        relative,
        [folder, rest @ ..]
            if folder == "evidence"
                && rest.iter().all(|part| safe_worktree_evidence_component(part))
    )
}

fn safe_worktree_evidence_component(part: &str) -> bool {
    !part.is_empty()
        && !matches!(part, "." | "..")
        && !part.starts_with('.')
        && !part.ends_with(['.', ' '])
        && !part.contains([':', '*', '?', '/', '\\', '\0'])
        && !part.chars().any(char::is_control)
        && !reserved_component(part)
}

fn safe_worktree_state_jsonl_name(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    let Some(stem) = lower.strip_suffix(".jsonl") else {
        return false;
    };
    !stem.is_empty()
        && !stem.starts_with('.')
        && !lower.starts_with("guard-")
        && lower != "tool-guard.jsonl"
        && !reserved_component(file)
        && stem
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

/// If the raw operand string (before any join onto a verbatim `\\?\` Windows `cwd`)
/// contains a `..` component, require every prefix before each `..` to exist as a
/// real directory (`symlink_metadata`, not a symlink or Windows reparse point).
/// Otherwise fail closed as `NotOwnWorktreeSession` (Tripwire).
fn dotdot_prefixes_are_real_dirs(raw: &str, cwd: &Path) -> bool {
    if !raw.split(['/', '\\']).any(|part| part == "..") {
        return true;
    }
    if raw.starts_with(['~', '$', '%']) {
        return false;
    }
    let normalized = raw.replace('\\', "/");
    let (mut current, rest, is_relative) = if let Some(inner) = normalized.strip_prefix("//?/") {
        if inner
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("UNC/"))
        {
            let unc = &inner[4..];
            let mut segs = unc.splitn(3, '/');
            let (Some(server), Some(share)) = (segs.next(), segs.next()) else {
                return false;
            };
            if server.is_empty() || share.is_empty() {
                return false;
            }
            (
                PathBuf::from(format!("\\\\?\\UNC\\{server}\\{share}")),
                segs.next().unwrap_or_default(),
                false,
            )
        } else if inner.as_bytes().len() >= 3
            && inner.as_bytes()[0].is_ascii_alphabetic()
            && inner.as_bytes()[1] == b':'
            && inner.as_bytes()[2] == b'/'
        {
            (
                PathBuf::from(format!("\\\\?\\{}\\", &inner[..2])),
                &inner[3..],
                false,
            )
        } else {
            return false;
        }
    } else if normalized.starts_with("//./") {
        return false;
    } else if let Some(unc) = normalized.strip_prefix("//") {
        let mut segs = unc.splitn(3, '/');
        let (Some(server), Some(share)) = (segs.next(), segs.next()) else {
            return false;
        };
        if server.is_empty() || share.is_empty() {
            return false;
        }
        (
            PathBuf::from(format!("\\\\{server}\\{share}")),
            segs.next().unwrap_or_default(),
            false,
        )
    } else if normalized.as_bytes().get(1) == Some(&b':')
        && normalized.as_bytes()[0].is_ascii_alphabetic()
    {
        if normalized.as_bytes().get(2) == Some(&b'/') {
            (
                PathBuf::from(format!("{}\\", &normalized[..2])),
                &normalized[3..],
                false,
            )
        } else {
            return false;
        }
    } else if let Some(rooted) = normalized.strip_prefix('/') {
        if cfg!(windows) {
            return false;
        }
        (PathBuf::from("/"), rooted, false)
    } else {
        if cwd.as_os_str().is_empty() {
            return false;
        }
        (cwd.to_path_buf(), normalized.as_str(), true)
    };

    let parts: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();
    let Some(last_dotdot) = parts.iter().rposition(|&part| part == "..") else {
        return true;
    };
    for (index, part) in parts.into_iter().enumerate() {
        if part == "." {
            continue;
        }
        if part == ".." {
            if !is_real_directory(&current) {
                return false;
            }
            if !current.pop() {
                return false;
            }
            continue;
        }
        current.push(part);
        if is_relative && index < last_dotdot && !is_real_directory(&current) {
            return false;
        }
    }
    true
}

fn is_real_directory(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    let file_type = meta.file_type();
    if file_type.is_symlink() || !file_type.is_dir() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return false;
        }
    }
    true
}
