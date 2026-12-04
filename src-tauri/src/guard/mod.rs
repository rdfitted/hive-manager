//! Process-local hook enforcement and session-scoped guard state.

#[cfg(test)]
mod adversarial_tests;
mod call;
mod command;
#[cfg(test)]
mod command_classification_tests;
mod entry;
pub mod frozen;
mod git_command;
mod git_push;
pub mod ledger;
mod paths;
mod policy;
#[cfg(test)]
mod protected_path_tests;
pub mod redact;
mod session_io;
mod structured;
#[cfg(test)]
mod tool_dispatch_tests;

use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[cfg(test)]
pub(crate) use entry::run_fixture;
pub use entry::{run_cli, run_cli_and_exit};
pub use ledger::{DecisionClass, DecisionRow, DecisionScope, GuardDecision};

pub const DEFAULT_POLICY: &str = include_str!("policy.default.toml");
pub const POLICY_FILE: &str = "guard-policy.toml";
pub const HOOK_DIR: &str = "guard-hooks";
/// Empty app-owned directory provisioned inside the protected session state dir
/// and assigned to `CURL_HOME` for every managed seat so curl never loads a
/// user or worktree `.curlrc` (F5).
pub const CURL_HOME_DIR: &str = "curl-home";
/// agy runs every shell command in its alphabetically first workspace (agy 1.5.x,
/// checked 2026-12-02), and a guarded agy seat has two: its cwd and its hook
/// directory. Under the session state dir the hook directory sorts first (a hex
/// session id sorts before `worktrees`), so every hive seat ran its commands in
/// its own protected hook directory. Beside the session's worktrees, this name
/// sorts after every seat worktree.
pub const AGY_HOOK_DIR: &str = "zz-guard-hooks";

pub fn curl_home_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(CURL_HOME_DIR)
}

/// `<project>/.hive-manager/worktrees/<session>` for the session state dir
/// `<project>/.hive-manager/<session>`: the parent of [`AGY_HOOK_DIR`].
pub fn sorted_hook_parent(state_dir: &Path) -> Option<PathBuf> {
    let session = state_dir.file_name()?;
    Some(state_dir.parent()?.join("worktrees").join(session))
}
const SEAT_DIR: &str = "guard-seats";
const SOLO_MILESTONE_SEAT: &str = "solo-milestone-seat";
const MODE_ENV: &str = "HIVE_TOOL_GUARD";
const MAX_STATE_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuardMode {
    Enabled,
    Disabled,
}

static LAUNCH_MODE: OnceLock<GuardMode> = OnceLock::new();

/// Called by the app at startup, before spawning any seats.
pub fn initialize_launch_mode() -> GuardMode {
    *LAUNCH_MODE.get_or_init(|| {
        if std::env::var(MODE_ENV).as_deref() == Ok("off") {
            GuardMode::Disabled
        } else {
            GuardMode::Enabled
        }
    })
}

/// Reads the app's snapshot. The hook entry point never reads the environment switch.
pub fn launch_mode() -> GuardMode {
    LAUNCH_MODE.get().copied().unwrap_or(GuardMode::Enabled)
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct SeatState {
    worktree: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worktree_spelling: Option<PathBuf>,
    home: Option<PathBuf>,
    app_data: Option<PathBuf>,
    codex_home: Option<PathBuf>,
    claude_config_dir: Option<PathBuf>,
    gh_config_dir: Option<PathBuf>,
    local_app_data: Option<PathBuf>,
}

/// Provisions a managed seat from the application's verified workspace and environment.
pub fn provision(state_dir: &Path, seat: &str, worktree: Option<&Path>) -> io::Result<()> {
    provision_with_api_port(state_dir, seat, worktree, None)
}

pub fn provision_with_api_port(
    state_dir: &Path,
    seat: &str,
    worktree: Option<&Path>,
    api_port: Option<u16>,
) -> io::Result<()> {
    validate_id(seat)?;
    let seats = state_dir.join(SEAT_DIR);
    std::fs::create_dir_all(&seats)?;
    // Empty app-owned CURL_HOME directory so seats never read a user `.curlrc`.
    std::fs::create_dir_all(curl_home_dir(state_dir))?;
    // Seats write maintain-check outputs here and Queen/Master Planner write
    // session reports under `reports/`, but may not create or remove the folders.
    std::fs::create_dir_all(state_dir.join("evidence").join("maintain-check"))?;
    std::fs::create_dir_all(state_dir.join("state"))?;
    std::fs::create_dir_all(state_dir.join("reports"))?;
    if seat.ends_with("-queen") {
        create_milestone_directories(state_dir)?;
    }
    let policy = state_dir.join(POLICY_FILE);
    let rendered = render_default_policy(api_port);
    persist_if_new(&policy, rendered.as_bytes())?;
    if let Some(port) = api_port.filter(|&port| port != 0) {
        sync_policy_api_port(&policy, port)?;
    }
    validate_policy(&policy)?;
    let state = SeatState {
        worktree: worktree.map(std::fs::canonicalize).transpose()?,
        worktree_spelling: worktree
            .filter(|path| cfg!(unix) && path.is_absolute())
            .map(paths::long_spelling)
            .transpose()?,
        home: absolute_env("USERPROFILE").or_else(|| absolute_env("HOME")),
        app_data: absolute_env("APPDATA"),
        codex_home: absolute_env("CODEX_HOME"),
        claude_config_dir: absolute_env("CLAUDE_CONFIG_DIR"),
        gh_config_dir: absolute_env("GH_CONFIG_DIR"),
        local_app_data: absolute_env("LOCALAPPDATA"),
    };
    persist(
        &seats.join(format!("{seat}.json")),
        &serde_json::to_vec(&state)?,
    )?;
    match std::fs::remove_file(agy_root_file(state_dir, seat)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn render_default_policy(api_port: Option<u16>) -> String {
    let Some(port) = api_port.filter(|&port| port != 0 && port != session_io::DEFAULT_HIVE_API_PORT)
    else {
        return DEFAULT_POLICY.to_owned();
    };
    set_policy_api_port_text(DEFAULT_POLICY, port)
}

fn sync_policy_api_port(policy_path: &Path, port: u16) -> io::Result<()> {
    let bytes = read_bounded(policy_path)?;
    let parsed = policy::Policy::parse(&bytes).map_err(invalid)?;
    if parsed.hive_api_port == port {
        return Ok(());
    }
    let text = std::str::from_utf8(&bytes).map_err(invalid)?;
    let updated = set_policy_api_port_text(text, port);
    policy::Policy::parse(updated.as_bytes()).map_err(invalid)?;
    persist(policy_path, updated.as_bytes())
}

fn set_policy_api_port_text(text: &str, port: u16) -> String {
    let mut replaced = false;
    let mut out = String::with_capacity(text.len() + 32);
    let mut in_header = true;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') {
            if in_header && !replaced {
                out.push_str(&format!("hive_api_port = {port}\n"));
                replaced = true;
            }
            in_header = false;
        }
        if in_header && trimmed.starts_with("hive_api_port") {
            let line_ending = if line.ends_with("\r\n") { "\r\n" } else { "\n" };
            out.push_str(&format!("hive_api_port = {port}{line_ending}"));
            replaced = true;
        } else {
            out.push_str(line);
        }
    }
    if !replaced {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("hive_api_port = {port}\n"));
    }
    out
}

#[derive(Serialize, Deserialize)]
struct BrokerExecutable {
    requested: PathBuf,
    resolved: PathBuf,
}

impl BrokerExecutable {
    fn path(state_dir: &Path, seat: &str) -> PathBuf {
        state_dir.join(SEAT_DIR).join(format!("{seat}.broker.json"))
    }

    fn matches(&self, candidate: &Path) -> bool {
        candidate.is_absolute()
            && paths::components(candidate) == paths::components(&self.requested)
            && std::fs::canonicalize(candidate).is_ok_and(|canonical| {
                paths::components(&canonical) == paths::components(&self.resolved)
            })
    }
}

pub(crate) fn provision_for_launch(
    state_dir: &Path,
    seat: &str,
    worktree: Option<&Path>,
    executable: &Path,
    api_port: Option<u16>,
) -> io::Result<()> {
    if !executable.is_absolute() || !executable.is_file() {
        return Err(invalid("invalid packaged guard executable"));
    }
    let broker = BrokerExecutable {
        requested: executable.to_path_buf(),
        resolved: executable.canonicalize()?,
    };
    provision_with_api_port(state_dir, seat, worktree, api_port)?;
    persist(
        &BrokerExecutable::path(state_dir, seat),
        &serde_json::to_vec(&broker)?,
    )
}

pub(crate) fn provision_solo_milestone(state_dir: &Path, seat: &str) -> io::Result<()> {
    validate_id(seat)?;
    create_milestone_directories(state_dir)?;
    let seats = state_dir.join(SEAT_DIR);
    std::fs::create_dir_all(&seats)?;
    persist(&seats.join(SOLO_MILESTONE_SEAT), seat.as_bytes())
}

fn create_milestone_directories(state_dir: &Path) -> io::Result<()> {
    for directory in ["contracts", "peer"] {
        std::fs::create_dir_all(state_dir.join(directory))?;
    }
    Ok(())
}

pub(crate) fn validate_policy(path: &Path) -> io::Result<()> {
    let data = read_bounded(path)?;
    policy::Policy::parse(&data).map(|_| ()).map_err(invalid)
}

fn absolute_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

fn seat_state(state_dir: &Path, seat: &str) -> io::Result<SeatState> {
    validate_id(seat)?;
    let file = state_dir.join(SEAT_DIR).join(format!("{seat}.json"));
    serde_json::from_slice(&read_bounded(&file)?).map_err(io::Error::from)
}

fn agy_root_file(state_dir: &Path, seat: &str) -> PathBuf {
    state_dir
        .join(SEAT_DIR)
        .join(format!("{seat}.agy-conversation"))
}

fn agy_child_id(state_dir: &Path, seat: &str, conversation: &str) -> io::Result<Option<String>> {
    validate_id(seat)?;
    let path = agy_root_file(state_dir, seat);
    let root = match read_bounded(&path) {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            persist_if_new(&path, conversation.as_bytes())?;
            read_bounded(&path)?
        }
        Err(error) => return Err(error),
    };
    let root = std::str::from_utf8(&root).map_err(invalid)?;
    if !call::safe_label(root) {
        return Err(invalid("invalid root conversation identity"));
    }
    Ok((root != conversation).then(|| conversation.to_owned()))
}

fn read_bounded(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take((MAX_STATE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_STATE_BYTES {
        return Err(invalid("guard state exceeds size limit"));
    }
    Ok(bytes)
}

fn persist(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().ok_or_else(|| invalid("no parent"))?)?;
    file.write_all(bytes)?;
    file.as_file().sync_data()?;
    file.persist(path).map(|_| ()).map_err(|err| err.error)
}

fn persist_if_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().ok_or_else(|| invalid("no parent"))?)?;
    file.write_all(bytes)?;
    file.as_file().sync_data()?;
    match file.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err.error),
    }
}

fn validate_id(id: &str) -> io::Result<()> {
    let valid = !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if !valid || paths::reserved_component(id) {
        return Err(invalid("invalid guard identity"));
    }
    Ok(())
}

fn invalid(message: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
