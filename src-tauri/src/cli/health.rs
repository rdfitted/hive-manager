use axum::{
    extract::{Query, State},
    Json,
};
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::adapters::{CursorAdapter, VALID_CLIS};
use crate::http::state::AppState;
use crate::orchestrator::work_graph::schema::TaskTier;
use crate::storage::AppConfig;

use super::registry::CliRegistry;
use super::tier_ladder::{
    preset_catalogue, PresetDefinition, TierLadderResolutionIssue, TierLadderResolutionIssueKind,
};

const AUTH_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const CURSOR_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const PROBE_OUTPUT_CAP: usize = 16 * 1024;
const PROBE_DETAIL_MAX_CHARS: usize = 240;
#[cfg(windows)]
const REGISTRY_QUERY_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(windows)]
const REGISTRY_OUTPUT_CAP: usize = 64 * 1024;
const DEFAULT_WSL_DISTRO: &str = "Ubuntu";
const DEFAULT_WSL_BINARY_PATH: &str = "/root/.local/bin/agent";

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LoginStatus {
    Yes,
    No,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CliHealth {
    pub cli: String,
    pub resolved: bool,
    pub bin_path: Option<String>,
    pub logged_in: LoginStatus,
    pub detail: String,
    pub stale_hint: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CliHealthResponse {
    pub clis: Vec<CliHealth>,
}

#[derive(Debug, Deserialize)]
pub struct TierLadderQuery {
    #[serde(alias = "projectPath")]
    pub project_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TierLadderPreviewCell {
    pub provider: String,
    pub tier: String,
    pub model: String,
    pub flags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TierLadderOmission {
    pub reason: TierLadderResolutionIssueKind,
    pub source_ref: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TierLadderPreviewResponse {
    pub cells: Vec<TierLadderPreviewCell>,
    pub omissions: Vec<TierLadderOmission>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct PresetCatalogueResponse {
    pub presets: &'static [PresetDefinition],
}

pub struct CliHealthRegistry;

#[cfg(test)]
tokio::task_local! {
    static HEALTH_PORT_PROBE: Arc<dyn Fn(u16) -> CliHealthResponse + Send + Sync>;
}

impl CliHealthRegistry {
    pub async fn check_all(api_port: u16) -> CliHealthResponse {
        if crate::instance::is_isolated() {
            return CliHealthResponse { clis: VALID_CLIS.iter().map(|cli| CliHealth {
                cli: (*cli).into(), resolved: false, bin_path: None,
                logged_in: LoginStatus::Unknown,
                detail: "CLI probes disabled in isolated instance".into(), stale_hint: false,
            }).collect() };
        }
        #[cfg(test)]
        if let Ok(response) = HEALTH_PORT_PROBE.try_with(|probe| probe(api_port)) {
            return response;
        }
        let any_missing = VALID_CLIS.iter().any(|cli| {
            !(*cli == "cursor" && CursorAdapter::cursor_unsupported_reason().is_some())
                && resolve_executable(executable_for_cli(cli)).is_none()
        });
        let refreshed_path = if any_missing {
            refreshed_windows_path().await
        } else {
            None
        };
        let checks = VALID_CLIS
            .iter()
            .copied()
            .map(|cli| Self::check_cli(cli, refreshed_path.as_deref(), api_port));
        CliHealthResponse {
            clis: join_all(checks).await,
        }
    }

    async fn check_cli(cli: &str, refreshed_path: Option<&OsStr>, api_port: u16) -> CliHealth {
        let current_path = std::env::var_os("PATH");
        let pathext = std::env::var_os("PATHEXT");
        Self::check_cli_with_env(
            cli,
            current_path.as_deref(),
            pathext.as_deref(),
            refreshed_path,
            api_port,
        )
        .await
    }

    async fn check_cli_with_env(
        cli: &str,
        current_path: Option<&OsStr>,
        pathext: Option<&OsStr>,
        refreshed_path: Option<&OsStr>,
        api_port: u16,
    ) -> CliHealth {
        if cli == "cursor" {
            if let Some(reason) = CursorAdapter::cursor_unsupported_reason() {
                return CliHealth {
                    cli: cli.to_string(),
                    resolved: false,
                    bin_path: None,
                    logged_in: LoginStatus::Unknown,
                    detail: reason.to_string(),
                    stale_hint: false,
                };
            }
        }
        let binary = executable_for_cli(cli);
        let binary_label = if cli == "cursor" { "WSL" } else { binary };
        let current = current_path.unwrap_or_else(|| OsStr::new(""));
        let (bin_path, probe_path) =
            if let Some(bin_path) = resolve_executable_in_path(binary, current, pathext) {
                (bin_path, None)
            } else if let Some(bin_path) =
                resolve_from_refreshed_path_in(binary, current, refreshed_path, pathext)
            {
                #[cfg(windows)]
                let merged_path = refreshed_path.map(|path| merge_windows_paths(path, current));
                #[cfg(not(windows))]
                let merged_path: Option<OsString> = None;
                (bin_path, merged_path)
            } else {
                return unresolved_cli_health(cli, binary_label);
            };

        if cli == "cursor" {
            return check_cursor_health(cli, bin_path, probe_path.as_deref(), api_port).await;
        }

        let (logged_in, detail) = match cli {
            "codex" => {
                probe_login(&bin_path, &["login", "status"], "Codex", probe_path.as_deref()).await
            }
            "antigravity" => (
                LoginStatus::Unknown,
                "agy is available; Antigravity authentication is managed out of band".to_string(),
            ),
            _ => (
                LoginStatus::Unknown,
                format!(
                    "{binary} is available; this CLI does not expose a supported login-status probe"
                ),
            ),
        };

        resolved_cli_health(cli, bin_path, logged_in, detail)
    }
}

fn unresolved_cli_health(cli: &str, binary_label: &str) -> CliHealth {
    CliHealth {
        cli: cli.to_string(),
        resolved: false,
        bin_path: None,
        logged_in: LoginStatus::Unknown,
        detail: format!("{binary_label} was not found on the current PATH"),
        stale_hint: false,
    }
}

fn resolved_cli_health(
    cli: &str,
    bin_path: PathBuf,
    logged_in: LoginStatus,
    detail: String,
) -> CliHealth {
    CliHealth {
        cli: cli.to_string(),
        resolved: true,
        bin_path: Some(bin_path.to_string_lossy().into_owned()),
        logged_in,
        detail,
        stale_hint: false,
    }
}

/// Use the same managed state as HTTP, with a constructible argument for tests.
pub struct CliHealthState(Arc<AppState>);

impl<'de, R: tauri::Runtime> tauri::ipc::CommandArg<'de, R> for CliHealthState {
    fn from_command(command: tauri::ipc::CommandItem<'de, R>) -> Result<Self, tauri::ipc::InvokeError> {
        let state = <tauri::State<'de, Arc<AppState>> as tauri::ipc::CommandArg<'de, R>>::from_command(command)?;
        Ok(Self(Arc::clone(state.inner())))
    }
}

#[tauri::command]
pub async fn get_cli_health(state: CliHealthState) -> CliHealthResponse {
    let api_port = state.0.config.read().await.api.port;
    CliHealthRegistry::check_all(api_port).await
}

pub async fn get_cli_health_http(State(state): State<Arc<AppState>>) -> Json<CliHealthResponse> {
    let api_port = state.config.read().await.api.port;
    Json(CliHealthRegistry::check_all(api_port).await)
}

pub(crate) async fn get_preset_catalogue_http() -> Json<PresetCatalogueResponse> {
    Json(PresetCatalogueResponse {
        presets: preset_catalogue(),
    })
}

/// Return the provider-native model and flags for every cell in the ladder
/// that would be snapshotted for a new session rooted at `project_path`.
pub async fn get_tier_ladder_http(
    State(state): State<Arc<AppState>>,
    Query(query): Query<TierLadderQuery>,
) -> Json<TierLadderPreviewResponse> {
    let config = state.config.read().await.clone();
    let institutional_wiki_root = configured_institutional_wiki_root(&config);
    let registry = CliRegistry::new_with_tier_sources(
        config,
        &query.project_path,
        institutional_wiki_root.as_deref(),
    );

    Json(tier_ladder_preview(&registry))
}

fn tier_ladder_preview(registry: &CliRegistry) -> TierLadderPreviewResponse {
    let cells = ["claude", "codex"]
        .into_iter()
        .flat_map(|provider| {
            [
                (TaskTier::Low, "low"),
                (TaskTier::Medium, "medium"),
                (TaskTier::High, "high"),
                (TaskTier::Critical, "critical"),
            ]
            .into_iter()
            .filter_map(move |(tier, tier_label)| {
                registry
                    .resolve_tier(provider, tier)
                    .map(|resolved| TierLadderPreviewCell {
                        provider: provider.to_string(),
                        tier: tier_label.to_string(),
                        model: resolved.model,
                        flags: resolved.flags,
                    })
            })
        })
        .collect();
    let omissions = registry
        .tier_ladder_resolution()
        .issues
        .iter()
        .map(tier_ladder_omission)
        .collect();

    TierLadderPreviewResponse { cells, omissions }
}

fn tier_ladder_omission(issue: &TierLadderResolutionIssue) -> TierLadderOmission {
    TierLadderOmission {
        reason: issue.kind,
        source_ref: issue.source_ref.clone(),
        detail: issue.detail.clone(),
    }
}

pub(crate) fn configured_institutional_wiki_root(config: &AppConfig) -> Option<PathBuf> {
    Some(crate::wiki::resolve_wiki_root(
        config.global_wiki_path.as_deref(),
    ))
}

fn executable_for_cli(cli: &str) -> &str {
    match cli {
        "cursor" => "wsl",
        "antigravity" => "agy",
        _ => cli,
    }
}

async fn check_cursor_health(
    cli: &str,
    wsl_path: PathBuf,
    path_override: Option<&OsStr>,
    api_port: u16,
) -> CliHealth {
    let distro = std::env::var("HIVE_WSL_DISTRO")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_WSL_DISTRO.to_string());
    let binary_path = std::env::var("HIVE_WSL_BINARY_PATH")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_WSL_BINARY_PATH.to_string());
    let args = [
        "-d".to_string(),
        distro.clone(),
        "--".to_string(),
        "test".to_string(),
        "-x".to_string(),
        binary_path.clone(),
    ];

    let probe = run_bounded_command_with_path(&wsl_path, &args, CURSOR_PROBE_TIMEOUT, path_override).await;
    let health = cursor_health_from_probe(cli, wsl_path.clone(), &distro, &binary_path, probe);
    let owned_path = path_override.map(OsStr::to_os_string);
    cursor_api_health_with_probe(health, &distro, api_port, |args, timeout| async move {
        run_bounded_command_with_path(&wsl_path, &args, timeout, owned_path.as_deref()).await
    })
    .await
}

async fn cursor_api_health_with_probe<F, Fut>(
    mut health: CliHealth,
    distro: &str,
    api_port: u16,
    probe: F,
) -> CliHealth
where
    F: FnOnce(Vec<String>, Duration) -> Fut,
    Fut: std::future::Future<Output = BoundedProcessResult>,
{
    if !health.resolved {
        return health;
    }
    // HTTP errors (including /api/health returning 404) still prove transport reachability.
    // Each curl has a one-second limit; the whole WSL command has its own hard deadline.
    let script = format!(concat!(
        "for client in curl curl.exe; do ",
        "if \"$client\" --disable --noproxy '*' -s --max-time 1 ",
        "http://localhost:{}/api/health >/dev/null 2>&1; ",
        "then printf '%s=reachable\\n' \"$client\"; ",
        "else printf '%s=unreachable\\n' \"$client\"; fi; done"
    ), api_port);
    let args = vec![
        "-d".to_string(),
        distro.to_string(),
        "--".to_string(),
        "sh".to_string(),
        "-c".to_string(),
        script.to_string(),
    ];
    let detail = match probe(args, CURSOR_PROBE_TIMEOUT).await {
        BoundedProcessResult::Exited { status, stdout, .. }
            if status.success() && !stdout.truncated => {
            let output = String::from_utf8_lossy(&stdout.bytes);
            let curl = output.lines().find_map(|line| line.strip_prefix("curl="));
            let interop = output.lines().find_map(|line| line.strip_prefix("curl.exe="));
            match (curl, interop) {
                (Some("unreachable"), Some("reachable")) =>
                    "WARNING: Hive API unreachable from WSL with curl; curl.exe works",
                (Some("reachable"), Some("reachable")) =>
                    "Hive API reachable from WSL with curl and curl.exe",
                (Some("reachable"), Some("unreachable")) =>
                    "WARNING: Hive API reachable from WSL with curl; curl.exe is unreachable",
                (Some("unreachable"), Some("unreachable")) =>
                    "WARNING: Hive API unreachable from WSL with curl and curl.exe",
                _ => "WARNING: Hive API reachability probe returned an unexpected result",
            }
        }
        BoundedProcessResult::TimedOut => "WARNING: Hive API reachability probe timed out in WSL",
        _ => "WARNING: Hive API reachability probe could not run in WSL",
    };
    health.detail.push_str("; ");
    health.detail.push_str(detail);
    health
}

fn cursor_health_from_probe(
    cli: &str,
    wsl_path: PathBuf,
    distro: &str,
    binary_path: &str,
    probe: BoundedProcessResult,
) -> CliHealth {
    let (resolved, detail) = match probe {
        BoundedProcessResult::Exited { status, .. } if status.success() => (
            true,
            format!("WSL and Cursor agent {binary_path} are available in {distro}"),
        ),
        BoundedProcessResult::Exited { stdout, stderr, .. } => {
            let output = sanitize_probe_output(&stdout.bytes, &stderr.bytes);
            (
                false,
                if output.is_empty() {
                    format!(
                        "WSL is available, but Cursor agent {binary_path} is missing in {distro}"
                    )
                } else {
                    bounded_probe_detail(format!("Cursor agent probe failed in {distro}: {output}"))
                },
            )
        }
        BoundedProcessResult::TimedOut => (
            false,
            format!("WSL is available, but the Cursor agent probe timed out in {distro}"),
        ),
        BoundedProcessResult::RunError(error) => (
            false,
            format!("WSL was found but could not probe the Cursor agent: {error}"),
        ),
    };

    CliHealth {
        cli: cli.to_string(),
        resolved,
        bin_path: Some(wsl_path.to_string_lossy().into_owned()),
        logged_in: LoginStatus::Unknown,
        detail,
        stale_hint: false,
    }
}

async fn probe_login(
    program: &Path,
    args: &[&str],
    label: &str,
    path_override: Option<&OsStr>,
) -> (LoginStatus, String) {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    let probe = run_bounded_command_with_path(program, &args, AUTH_PROBE_TIMEOUT, path_override).await;
    classify_login_probe(probe, label)
}

fn classify_login_probe(probe: BoundedProcessResult, label: &str) -> (LoginStatus, String) {
    match probe {
        BoundedProcessResult::Exited {
            status,
            stdout,
            stderr,
        } => {
            classify_completed_login_probe(status.success(), status.code(), &stdout, &stderr, label)
        }
        BoundedProcessResult::TimedOut => (
            LoginStatus::Unknown,
            format!("{label} login-status probe timed out"),
        ),
        BoundedProcessResult::RunError(error) => (
            LoginStatus::Unknown,
            format!("{label} login-status probe could not run: {error}"),
        ),
    }
}

fn classify_completed_login_probe(
    success: bool,
    exit_code: Option<i32>,
    stdout: &CappedBytes,
    stderr: &CappedBytes,
    label: &str,
) -> (LoginStatus, String) {
    let output = sanitize_probe_output(&stdout.bytes, &stderr.bytes);
    if success {
        return (
            LoginStatus::Yes,
            if output.is_empty() {
                format!("{label} reports an active login")
            } else {
                output
            },
        );
    }

    if label == "Codex"
        && exit_code == Some(1)
        && !stdout.truncated
        && !stderr.truncated
        && normalize_probe_output(&stdout.bytes).is_empty()
        && normalize_probe_output(&stderr.bytes) == "Not logged in"
    {
        return (LoginStatus::No, "Not logged in".to_string());
    }

    let exit_label = exit_code
        .map(|code| format!("code {code}"))
        .unwrap_or_else(|| "an unknown status".to_string());
    let detail = if output.is_empty() {
        format!("{label} login-status probe exited with {exit_label}")
    } else {
        format!("{label} login-status probe exited with {exit_label}: {output}")
    };
    (LoginStatus::Unknown, bounded_probe_detail(detail))
}

#[derive(Debug, Default)]
struct CappedBytes {
    bytes: Vec<u8>,
    truncated: bool,
}

#[derive(Debug)]
enum BoundedProcessResult {
    Exited {
        status: ExitStatus,
        stdout: CappedBytes,
        stderr: CappedBytes,
    },
    TimedOut,
    RunError(String),
}

async fn run_bounded_command_with_path(
    program: &Path,
    args: &[String],
    timeout: Duration,
    path_override: Option<&OsStr>,
) -> BoundedProcessResult {
    let (mut command, _temp_script) = match build_probe_command(program, args) {
        Ok(command) => command,
        Err(error) => return BoundedProcessResult::RunError(error),
    };
    if let Some(path) = path_override {
        command.env("PATH", path);
    }
    capture_bounded(command, timeout, PROBE_OUTPUT_CAP).await
}

async fn capture_bounded(
    command: Command,
    timeout: Duration,
    per_pipe_cap: usize,
) -> BoundedProcessResult {
    capture_bounded_until(command, tokio::time::sleep(timeout), per_pipe_cap).await
}

async fn capture_bounded_until<D>(
    mut command: Command,
    deadline: D,
    per_pipe_cap: usize,
) -> BoundedProcessResult
where
    D: std::future::Future<Output = ()>,
{
    command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return BoundedProcessResult::RunError(error.to_string()),
    };
    let Some(stdout) = child.stdout.take() else {
        return BoundedProcessResult::RunError("failed to capture child stdout".to_string());
    };
    let Some(stderr) = child.stderr.take() else {
        return BoundedProcessResult::RunError("failed to capture child stderr".to_string());
    };

    let mut stdout_reader = Some(tokio::spawn(read_capped(stdout, per_pipe_cap)));
    let mut stderr_reader = Some(tokio::spawn(read_capped(stderr, per_pipe_cap)));
    let completed = tokio::select! {
        biased;
        result = async {
            let status = child.wait().await.map_err(|error| error.to_string())?;
            let stdout = finish_reader(&mut stdout_reader).await?;
            let stderr = finish_reader(&mut stderr_reader).await?;
            Ok::<_, String>((status, stdout, stderr))
        } => Some(result),
        _ = deadline => None,
    };

    match completed {
        Some(Ok((status, stdout, stderr))) => BoundedProcessResult::Exited {
            status,
            stdout,
            stderr,
        },
        Some(Err(error)) => {
            terminate_and_reap(&mut child).await;
            abort_readers(&mut stdout_reader, &mut stderr_reader).await;
            BoundedProcessResult::RunError(error)
        }
        None => {
            terminate_and_reap(&mut child).await;
            abort_readers(&mut stdout_reader, &mut stderr_reader).await;
            BoundedProcessResult::TimedOut
        }
    }
}

async fn read_capped<R>(mut reader: R, cap: usize) -> std::io::Result<CappedBytes>
where
    R: AsyncRead + Unpin,
{
    let mut captured = CappedBytes::default();
    let mut buffer = [0_u8; 8 * 1024];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            return Ok(captured);
        }

        let retained = read.min(cap.saturating_sub(captured.bytes.len()));
        captured.bytes.extend_from_slice(&buffer[..retained]);
        captured.truncated |= retained < read;
    }
}

async fn terminate_and_reap(child: &mut tokio::process::Child) {
    if let Err(error) = child.kill().await {
        tracing::debug!(error = %error, "Failed to kill bounded child process after deadline");
    }
    if let Err(error) = child.wait().await {
        tracing::debug!(error = %error, "Failed to reap bounded child process");
    }
}

type ProbeReader = Option<tokio::task::JoinHandle<std::io::Result<CappedBytes>>>;

async fn finish_reader(reader: &mut ProbeReader) -> Result<CappedBytes, String> {
    let result = reader.as_mut().expect("reader is still pending").await;
    // Keep a pending handle available to timeout cleanup, but never poll a completed one again.
    reader.take();
    result
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

async fn abort_readers(stdout_reader: &mut ProbeReader, stderr_reader: &mut ProbeReader) {
    for reader in [&mut *stdout_reader, &mut *stderr_reader] {
        if let Some(reader) = reader.as_ref() {
            reader.abort();
        }
    }
    for reader in [stdout_reader, stderr_reader] {
        if let Some(reader) = reader.take() {
            let _ = reader.await;
        }
    }
}

#[cfg(windows)]
fn build_probe_command(
    program: &Path,
    args: &[String],
) -> Result<(Command, Option<tempfile::TempPath>), String> {
    let is_batch = program
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("bat") || extension.eq_ignore_ascii_case("cmd")
        });

    if !is_batch {
        let mut command = Command::new(program);
        command.args(args);
        crate::process::hide_tokio_console_window(&mut command);
        return Ok((command, None));
    }

    use std::io::Write;
    let mut script = tempfile::Builder::new()
        .prefix("hive-cli-health-")
        .suffix(".bat")
        .tempfile()
        .map_err(|error| error.to_string())?;
    let mut line = format!("@call {}", quote_batch_argument(&program.to_string_lossy()));
    for arg in args {
        line.push(' ');
        line.push_str(&quote_batch_argument(arg));
    }
    writeln!(script, "@echo off\r\n{line}").map_err(|error| error.to_string())?;

    let temp_path = script.into_temp_path();
    let script_path = temp_path.to_path_buf();

    let mut command = Command::new("cmd.exe");
    command.arg("/d").arg("/c").arg(script_path);
    crate::process::hide_tokio_console_window(&mut command);
    Ok((command, Some(temp_path)))
}

#[cfg(not(windows))]
fn build_probe_command(
    program: &Path,
    args: &[String],
) -> Result<(Command, Option<tempfile::TempPath>), String> {
    let mut command = Command::new(program);
    command.args(args);
    Ok((command, None))
}

#[cfg(windows)]
fn quote_batch_argument(value: &str) -> String {
    let escaped = value.replace('^', "^^").replace('%', "%%");
    format!("\"{escaped}\"")
}

fn sanitize_probe_output(stdout: &[u8], stderr: &[u8]) -> String {
    let stdout = normalize_probe_output(stdout);
    let normalized = if stdout.is_empty() {
        normalize_probe_output(stderr)
    } else {
        stdout
    };
    bounded_probe_detail(normalized)
}

fn normalize_probe_output(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn bounded_probe_detail(detail: String) -> String {
    detail.chars().take(PROBE_DETAIL_MAX_CHARS).collect()
}

fn resolve_executable(executable: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let pathext = std::env::var_os("PATHEXT");
    resolve_executable_in_path(executable, &path, pathext.as_deref())
}

pub(crate) fn resolve_executable_in_path(
    executable: &str,
    path_value: &OsStr,
    pathext: Option<&OsStr>,
) -> Option<PathBuf> {
    let executable_path = Path::new(executable);
    if executable_path.components().count() > 1 {
        return executable_candidates(executable_path, pathext)
            .into_iter()
            .find(|candidate| is_executable_file(candidate));
    }

    std::env::split_paths(path_value)
        .filter(|directory| !directory.as_os_str().is_empty())
        .flat_map(|directory| {
            let directory = trim_windows_path_quotes(directory);
            executable_candidates(&directory.join(executable), pathext)
        })
        .find(|candidate| is_executable_file(candidate))
}

#[cfg(windows)]
fn trim_windows_path_quotes(path: PathBuf) -> PathBuf {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    let units = path.as_os_str().encode_wide().collect::<Vec<_>>();
    if units.len() >= 2
        && units.first() == Some(&(b'"' as u16))
        && units.last() == Some(&(b'"' as u16))
    {
        PathBuf::from(OsString::from_wide(&units[1..units.len() - 1]))
    } else {
        path
    }
}

#[cfg(not(windows))]
fn trim_windows_path_quotes(path: PathBuf) -> PathBuf {
    path
}

#[cfg(windows)]
fn executable_candidates(base: &Path, pathext: Option<&OsStr>) -> Vec<PathBuf> {
    if let Some(extension) = base.extension().and_then(OsStr::to_str) {
        let allowed = cmd_executable_extensions(pathext);
        let normalized = format!(".{}", extension.to_ascii_uppercase());
        return allowed
            .contains(&normalized)
            .then(|| base.to_path_buf())
            .into_iter()
            .collect();
    }

    cmd_executable_extensions(pathext)
        .into_iter()
        .map(|extension| {
            let mut candidate = base.as_os_str().to_os_string();
            candidate.push(extension);
            PathBuf::from(candidate)
        })
        .collect()
}

#[cfg(not(windows))]
fn executable_candidates(base: &Path, _pathext: Option<&OsStr>) -> Vec<PathBuf> {
    vec![base.to_path_buf()]
}

#[cfg(windows)]
fn cmd_executable_extensions(pathext: Option<&OsStr>) -> Vec<String> {
    const CMD_EXTENSIONS: &[&str] = &[".COM", ".EXE", ".BAT", ".CMD"];
    let raw = pathext
        .and_then(OsStr::to_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(".COM;.EXE;.BAT;.CMD");
    raw.split(';')
        .map(|extension| extension.trim().to_ascii_uppercase())
        .filter(|extension| CMD_EXTENSIONS.contains(&extension.as_str()))
        .collect()
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowsSpawnResolution {
    pub executable: PathBuf,
    pub child_path: OsString,
}

#[cfg(windows)]
fn is_safe_windows_refreshed_path_dir(path: &Path) -> bool {
    use std::path::{Component, Prefix};

    if path.as_os_str().is_empty() || !path.is_absolute() {
        return false;
    }
    let mut components = path.components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Prefix(prefix)), Some(Component::RootDir))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    )
}

#[cfg(windows)]
fn join_windows_paths(entries: &[PathBuf]) -> OsString {
    std::env::join_paths(entries).unwrap_or_else(|_| {
        let mut combined = OsString::new();
        for (index, entry) in entries.iter().enumerate() {
            if index > 0 {
                combined.push(";");
            }
            combined.push(entry.as_os_str());
        }
        combined
    })
}

#[cfg(windows)]
pub(crate) fn sanitize_windows_refreshed_path(raw: &OsStr) -> Option<OsString> {
    let entries: Vec<PathBuf> = std::env::split_paths(raw)
        .map(trim_windows_path_quotes)
        .filter(|path| is_safe_windows_refreshed_path_dir(path))
        .collect();
    (!entries.is_empty()).then(|| join_windows_paths(&entries))
}

#[cfg(windows)]
pub(crate) fn merge_windows_paths(refreshed: &OsStr, current: &OsStr) -> OsString {
    use std::collections::HashSet;

    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    let safe_refreshed = std::env::split_paths(refreshed)
        .map(trim_windows_path_quotes)
        .filter(|path| is_safe_windows_refreshed_path_dir(path));
    let current_entries = std::env::split_paths(current)
        .map(trim_windows_path_quotes)
        .filter(|path| !path.as_os_str().is_empty());
    for trimmed in safe_refreshed.chain(current_entries) {
        let normalized = trimmed
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_ascii_lowercase();
        if seen.insert(normalized) {
            entries.push(trimmed);
        }
    }
    join_windows_paths(&entries)
}

pub(crate) fn resolve_from_refreshed_path_in(
    executable: &str,
    current_path: &OsStr,
    refreshed_path: Option<&OsStr>,
    pathext: Option<&OsStr>,
) -> Option<PathBuf> {
    let refreshed_path = refreshed_path?;
    if refreshed_path == current_path {
        return None;
    }
    #[cfg(windows)]
    {
        let sanitized = sanitize_windows_refreshed_path(refreshed_path)?;
        return resolve_executable_in_path(executable, sanitized.as_os_str(), pathext);
    }
    #[cfg(not(windows))]
    resolve_executable_in_path(executable, refreshed_path, pathext)
}

#[cfg(windows)]
pub(crate) fn resolve_windows_spawn_on_miss<F>(
    executable: &str,
    process_path: Option<&OsStr>,
    pathext: Option<&OsStr>,
    refresh_path: F,
) -> Option<WindowsSpawnResolution>
where
    F: FnOnce() -> Option<OsString>,
{
    if Path::new(executable).components().count() > 1 {
        return None;
    }
    let current_path = process_path.unwrap_or_else(|| OsStr::new(""));
    if resolve_executable_in_path(executable, current_path, pathext).is_some() {
        return None;
    }
    let raw_refreshed = refresh_path()?;
    let sanitized_refreshed = sanitize_windows_refreshed_path(raw_refreshed.as_os_str())?;
    let resolved = resolve_from_refreshed_path_in(
        executable,
        current_path,
        Some(sanitized_refreshed.as_os_str()),
        pathext,
    )?;
    let child_path = merge_windows_paths(&sanitized_refreshed, current_path);
    Some(WindowsSpawnResolution {
        executable: resolved,
        child_path,
    })
}

#[cfg(windows)]
fn windows_reg_exe_path(system_root: Option<&OsStr>) -> PathBuf {
    let root = system_root
        .map(|value| trim_windows_path_quotes(PathBuf::from(value)))
        .filter(|path| is_safe_windows_refreshed_path_dir(path))
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32").join("reg.exe")
}

#[cfg(windows)]
fn default_windows_path_query(key: &'static str) -> Command {
    let system_root = std::env::var_os("SystemRoot");
    let mut command = Command::new(windows_reg_exe_path(system_root.as_deref()));
    command.args(["query", key, "/v", "Path"]);
    crate::process::hide_tokio_console_window(&mut command);
    command
}

#[cfg(windows)]
pub(crate) fn refreshed_windows_path_blocking() -> Option<OsString> {
    refreshed_windows_path_blocking_with_command(default_windows_path_query, REGISTRY_QUERY_TIMEOUT)
}

#[cfg(windows)]
fn refreshed_windows_path_blocking_with_command<F>(
    build_query: F,
    query_timeout: Duration,
) -> Option<OsString>
where
    F: FnMut(&'static str) -> Command + Send,
{
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok()?;
                runtime.block_on(refreshed_windows_path_with_command(
                    build_query,
                    query_timeout,
                ))
            })
            .join()
            .ok()
            .flatten()
    })
}

#[cfg(windows)]
async fn refreshed_windows_path() -> Option<OsString> {
    refreshed_windows_path_with_command(default_windows_path_query, REGISTRY_QUERY_TIMEOUT).await
}

#[cfg(windows)]
async fn refreshed_windows_path_with_command<F>(
    mut build_query: F,
    query_timeout: Duration,
) -> Option<OsString>
where
    F: FnMut(&'static str) -> Command,
{
    refreshed_windows_path_with_runner(|key| {
        capture_bounded(build_query(key), query_timeout, REGISTRY_OUTPUT_CAP)
    })
    .await
}

#[cfg(windows)]
async fn refreshed_windows_path_with_runner<F, Fut>(mut run_query: F) -> Option<OsString>
where
    F: FnMut(&'static str) -> Fut,
    Fut: std::future::Future<Output = BoundedProcessResult>,
{
    let mut values = Vec::new();
    for key in [
        r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        r"HKCU\Environment",
    ] {
        match run_query(key).await {
            BoundedProcessResult::Exited { status, stdout, .. }
                if status.success() && !stdout.truncated =>
            {
                if let Some(path) = parse_registry_path(&String::from_utf8_lossy(&stdout.bytes)) {
                    values.push(expand_windows_env_vars(path));
                }
            }
            BoundedProcessResult::Exited { .. } => {
                tracing::debug!("Skipping unsuccessful Windows PATH registry query");
            }
            BoundedProcessResult::TimedOut => {
                tracing::debug!("Windows PATH registry query timed out");
            }
            BoundedProcessResult::RunError(error) => {
                tracing::debug!(error = %error, "Windows PATH registry query failed to run");
            }
        }
    }

    (!values.is_empty()).then(|| OsString::from(values.join(";")))
}

#[cfg(not(windows))]
async fn refreshed_windows_path() -> Option<OsString> {
    None
}

#[cfg(windows)]
fn parse_registry_path(output: &str) -> Option<&str> {
    output.lines().find_map(|line| {
        for marker in ["REG_EXPAND_SZ", "REG_SZ"] {
            if let Some(index) = line.find(marker) {
                if line[..index].trim().eq_ignore_ascii_case("Path") {
                    return Some(line[index + marker.len()..].trim());
                }
            }
        }
        None
    })
}

#[cfg(windows)]
fn expand_windows_env_vars(value: &str) -> String {
    let mut expanded = String::new();
    let mut remainder = value;
    while let Some(start) = remainder.find('%') {
        expanded.push_str(&remainder[..start]);
        let after_start = &remainder[start + 1..];
        let Some(end) = after_start.find('%') else {
            expanded.push_str(&remainder[start..]);
            return expanded;
        };
        let variable = &after_start[..end];
        match std::env::var(variable) {
            Ok(replacement) => expanded.push_str(&replacement),
            Err(_) => {
                expanded.push('%');
                expanded.push_str(variable);
                expanded.push('%');
            }
        }
        remainder = &after_start[end + 1..];
    }
    expanded.push_str(remainder);
    expanded
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use parking_lot::RwLock as PLRwLock;
    use std::fmt::Write as _;
    use tower::ServiceExt;

    const PROCESS_FIXTURE_MODE: &str = "HIVE_CLI_HEALTH_PROCESS_FIXTURE";
    const PROCESS_FIXTURE_READY: &str = "HIVE_CLI_HEALTH_PROCESS_READY";
    #[cfg(windows)]
    const PROCESS_FIXTURE_LOCK: &str = "HIVE_CLI_HEALTH_PROCESS_LOCK";
    const PROCESS_FIXTURE_TEST: &str = "cli::health::tests::bounded_process_fixture";

    async fn health_test_state(
        storage_root: &Path,
        institutional_wiki_root: Option<&Path>,
    ) -> Arc<AppState> {
        let storage = Arc::new(
            crate::storage::SessionStorage::new_with_base(storage_root.join("storage")).unwrap(),
        );
        let mut app_config = storage.load_config().unwrap();
        app_config.global_wiki_path =
            institutional_wiki_root.map(|path| path.to_string_lossy().into_owned());
        let config = Arc::new(tokio::sync::RwLock::new(app_config));
        let pty_manager = Arc::new(PLRwLock::new(crate::pty::PtyManager::new()));
        let session_controller = Arc::new(PLRwLock::new(crate::session::SessionController::new(
            pty_manager.clone(),
        )));
        session_controller.write().set_storage(storage.clone());
        let injection_storage =
            crate::storage::SessionStorage::new_with_base(storage_root.join("injection-storage"))
                .unwrap();
        let injection_manager = Arc::new(PLRwLock::new(
            crate::coordination::InjectionManager::new(pty_manager.clone(), injection_storage),
        ));
        let event_bus = crate::events::EventBus::new(storage.base_dir().clone());
        let app_state_db = Arc::new(crate::storage::ApplicationStateDb::open_in_memory().unwrap());
        let queue_repo = Arc::new(crate::storage::QueueRepo::new(app_state_db.clone()));
        queue_repo.ensure_schema().unwrap();
        let queue_manager = Arc::new(crate::coordination::QueueManager::new(
            queue_repo,
            event_bus.clone(),
        ));
        let state = Arc::new(AppState::new(
            config,
            pty_manager,
            session_controller,
            injection_manager,
            storage,
            event_bus,
            app_state_db,
            queue_manager,
            None,
        ));
        state.set_registry(Arc::new(crate::actions::build_registry()));

        state
    }

    async fn tier_ladder_test_app(
        storage_root: &Path,
        institutional_wiki_root: Option<&Path>,
    ) -> axum::Router {
        crate::http::routes::create_router(health_test_state(storage_root, institutional_wiki_root).await)
    }

    async fn assert_health_entrypoint_port(desktop: bool) {
        let root = tempfile::tempdir().unwrap();
        let state = health_test_state(root.path(), None).await;
        for api_port in [18800, 18837] {
            state.config.write().await.api.port = api_port;
            let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let probe_called = called.clone();
            let probe_state = state.clone();
            let probe: Arc<dyn Fn(u16) -> CliHealthResponse + Send + Sync> = Arc::new(move |port| {
                probe_called.store(true, std::sync::atomic::Ordering::SeqCst);
                assert!(probe_state.config.try_write().is_ok(), "config lock must be released before probing");
                assert_eq!(port, api_port, "health entrypoint ignored configured API port");
                CliHealthResponse { clis: Vec::new() }
            });
            HEALTH_PORT_PROBE.scope(probe, async {
                if desktop {
                    assert!(get_cli_health(CliHealthState(state.clone())).await.clis.is_empty());
                } else {
                    let app = crate::http::routes::create_router(state.clone());
                    let response = app.oneshot(Request::builder().uri("/api/cli-health").body(Body::empty()).unwrap()).await.unwrap();
                    assert_eq!(response.status(), StatusCode::OK);
                }
            }).await;
            assert!(called.load(std::sync::atomic::Ordering::SeqCst), "entrypoint must reach the registry probe");
        }
    }

    #[tokio::test]
    async fn tauri_health_propagates_configured_api_port_without_holding_lock() {
        assert_health_entrypoint_port(true).await;
    }

    #[tokio::test]
    async fn http_health_propagates_configured_api_port_without_holding_lock() {
        assert_health_entrypoint_port(false).await;
    }

    fn percent_encoded_query_value(value: &Path) -> String {
        let mut encoded = String::new();
        for byte in value.to_string_lossy().as_bytes() {
            write!(&mut encoded, "%{byte:02X}").unwrap();
        }
        encoded
    }

    #[tokio::test]
    async fn tier_ladder_http_serves_the_project_resolved_cells_and_typed_omissions() {
        let storage_root = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let override_path = project.path().join(".ai-docs/tiers/ladder.md");
        std::fs::create_dir_all(override_path.parent().unwrap()).unwrap();
        std::fs::write(
            override_path,
            r#"---
            {
              "tier_ladder": {
                "codex": {
                  "low": "codex-gpt-6-sol-medium"
                }
              }
            }
            ---
            "#,
        )
        .unwrap();
        let uri = format!(
            "/api/tier-ladder?project_path={}",
            percent_encoded_query_value(project.path())
        );

        let response = tier_ladder_test_app(storage_root.path(), None)
            .await
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let cells = json["cells"].as_array().expect("cells should be an array");
        assert_eq!(cells.len(), 8);

        let codex_low = cells
            .iter()
            .find(|cell| cell["provider"] == "codex" && cell["tier"] == "low")
            .expect("codex low preview");
        assert_eq!(codex_low["model"], "gpt-6-sol");
        assert_eq!(
            codex_low["flags"],
            serde_json::json!(["-c", "model_reasoning_effort=\"medium\""])
        );

        let codex_high = cells
            .iter()
            .find(|cell| cell["provider"] == "codex" && cell["tier"] == "high")
            .expect("codex high preview");
        assert_eq!(
            codex_high["flags"],
            serde_json::json!(["-c", "model_reasoning_effort=\"xhigh\""])
        );

        let omissions = json["omissions"]
            .as_array()
            .expect("omissions should be an array");
        assert!(omissions.iter().any(|omission| {
            omission["reason"] == "institutional_unavailable"
                && omission["sourceRef"].is_string()
                && omission["detail"].is_string()
        }));
    }

    fn captured(bytes: &[u8]) -> CappedBytes {
        CappedBytes {
            bytes: bytes.to_vec(),
            truncated: false,
        }
    }

    fn fixture_command(mode: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().expect("test executable path"));
        command
            .args(["--ignored", "--exact", PROCESS_FIXTURE_TEST, "--nocapture"])
            .env(PROCESS_FIXTURE_MODE, mode);
        command
    }

    #[test]
    #[ignore]
    fn bounded_process_fixture() {
        use std::io::Write;

        let Ok(mode) = std::env::var(PROCESS_FIXTURE_MODE) else {
            return;
        };
        match mode.as_str() {
            "flood-failure" => {
                let stdout = std::thread::spawn(|| {
                    std::io::stdout()
                        .write_all(&vec![b'O'; 128 * 1024])
                        .expect("write fixture stdout");
                });
                let stderr = std::thread::spawn(|| {
                    std::io::stderr()
                        .write_all(&vec![b'E'; 128 * 1024])
                        .expect("write fixture stderr");
                });
                stdout.join().expect("stdout fixture thread");
                stderr.join().expect("stderr fixture thread");
                std::process::exit(7);
            }
            "registry-machine" => {
                println!(r"    Path    REG_EXPAND_SZ    C:\Machine\bin");
            }
            "registry-user" => {
                println!(r"    Path    REG_SZ    C:\User\bin");
            }
            "stall" => {
                #[cfg(windows)]
                let _lock = {
                    use std::os::windows::fs::OpenOptionsExt;

                    let lock_path =
                        std::env::var_os(PROCESS_FIXTURE_LOCK).expect("stall fixture lock path");
                    std::fs::OpenOptions::new()
                        .create(true)
                        .truncate(true)
                        .write(true)
                        .share_mode(0)
                        .open(lock_path)
                        .expect("open exclusive fixture lock")
                };
                if let Some(ready_path) = std::env::var_os(PROCESS_FIXTURE_READY) {
                    std::fs::write(ready_path, b"ready").expect("write fixture readiness marker");
                }
                std::thread::sleep(Duration::from_secs(30));
            }
            other => panic!("unknown bounded-process fixture mode: {other}"),
        }
    }

    #[test]
    fn remapped_clis_use_the_real_launch_executable() {
        assert_eq!(executable_for_cli("cursor"), "wsl");
        assert_eq!(executable_for_cli("codex"), "codex");
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn cursor_health_is_unavailable_before_wsl_lookup() {
        let health = CliHealthRegistry::check_cli("cursor", None, 18800).await;
        assert!(!health.resolved);
        assert!(health.bin_path.is_none());
        assert!(!health.stale_hint);
        assert_eq!(health.logged_in, LoginStatus::Unknown);
        assert_eq!(
            health.detail,
            "Cursor launches through WSL; macOS is not supported yet"
        );
    }

    #[cfg(unix)]
    #[test]
    fn merged_finder_path_resolves_claude_and_codex() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let home_cli = temp.path().join("home/.local/bin");
        let homebrew = temp.path().join("homebrew/bin");
        std::fs::create_dir_all(&home_cli).unwrap();
        std::fs::create_dir_all(&homebrew).unwrap();
        let claude = home_cli.join("claude");
        let codex = homebrew.join("codex");
        for binary in [&claude, &codex] {
            std::fs::write(binary, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let merged = crate::cli::env_path::merge_paths(
            OsStr::new("/usr/bin:/bin"),
            None,
            &[home_cli, homebrew],
        );
        assert_eq!(resolve_executable_in_path("claude", &merged, None), Some(claude));
        assert_eq!(resolve_executable_in_path("codex", &merged, None), Some(codex));
    }

    #[test]
    fn pure_health_outcomes_cover_unavailable_and_auth_unknown() {
        let unavailable = unresolved_cli_health("codex", "codex");
        assert!(!unavailable.resolved);
        assert!(unavailable.bin_path.is_none());
        assert_eq!(unavailable.logged_in, LoginStatus::Unknown);
        assert!(!unavailable.stale_hint);
        assert!(!unavailable.detail.to_ascii_lowercase().contains("restart"));

        let auth_unknown = resolved_cli_health(
            "cursor",
            PathBuf::from("cursor"),
            LoginStatus::Unknown,
            "this CLI does not expose a supported login-status probe".to_string(),
        );
        assert!(auth_unknown.resolved);
        assert_eq!(auth_unknown.logged_in, LoginStatus::Unknown);
        assert!(!auth_unknown.stale_hint);
    }

    #[cfg(windows)]
    #[test]
    fn windows_spawn_resolution_refreshes_only_on_miss_and_preserves_existing_binary() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let existing_dir = tempfile::tempdir().unwrap();
        let refreshed_dir = tempfile::tempdir().unwrap();
        let existing_bin = existing_dir.path().join("agy.CMD");
        let refreshed_agy = refreshed_dir.path().join("agy.CMD");
        let new_only = refreshed_dir.path().join("newcli.CMD");
        std::fs::write(&existing_bin, "@echo off\r\n").unwrap();
        std::fs::write(&refreshed_agy, "@echo off\r\n").unwrap();
        std::fs::write(&new_only, "@echo off\r\n").unwrap();

        let pathext = Some(OsStr::new(".EXE;.CMD"));
        let refresh_calls = AtomicUsize::new(0);

        // Hit on process PATH: must not run refresh query and must keep process binary.
        let on_hit = resolve_windows_spawn_on_miss(
            "agy",
            Some(existing_dir.path().as_os_str()),
            pathext,
            || {
                refresh_calls.fetch_add(1, Ordering::SeqCst);
                Some(refreshed_dir.path().as_os_str().to_os_string())
            },
        );
        assert!(on_hit.is_none());
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            resolve_executable_in_path("agy", existing_dir.path().as_os_str(), pathext),
            Some(existing_bin)
        );

        // Miss on process PATH: runs fake PATH refresher once, resolves CLI, and merges PATH.
        let on_miss = resolve_windows_spawn_on_miss(
            "newcli",
            Some(existing_dir.path().as_os_str()),
            pathext,
            || {
                refresh_calls.fetch_add(1, Ordering::SeqCst);
                Some(refreshed_dir.path().as_os_str().to_os_string())
            },
        )
        .expect("missing CLI should resolve from fake refreshed PATH");
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
        assert_eq!(on_miss.executable, new_only);
        let merged_dirs: Vec<PathBuf> = std::env::split_paths(&on_miss.child_path).collect();
        assert_eq!(merged_dirs.first(), Some(&refreshed_dir.path().to_path_buf()));
        assert!(merged_dirs.contains(&existing_dir.path().to_path_buf()));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn health_resolves_refreshed_windows_path_without_restart_prompt() {
        let empty_dir = tempfile::tempdir().unwrap();
        let refreshed_dir = tempfile::tempdir().unwrap();
        let agy_cmd = refreshed_dir.path().join("agy.CMD");
        std::fs::write(&agy_cmd, "@echo off\r\n").unwrap();

        let health = CliHealthRegistry::check_cli_with_env(
            "antigravity",
            Some(empty_dir.path().as_os_str()),
            Some(OsStr::new(".EXE;.CMD")),
            Some(refreshed_dir.path().as_os_str()),
            18800,
        )
        .await;
        assert!(health.resolved);
        assert!(!health.stale_hint);
        assert_eq!(
            health.bin_path.as_deref(),
            Some(agy_cmd.to_string_lossy().as_ref())
        );
        assert!(
            !health.detail.to_ascii_lowercase().contains("restart"),
            "resolved health detail must not ask for restart: {}",
            health.detail
        );
    }

    #[test]
    fn codex_login_probe_classifies_only_the_documented_logged_out_response_as_no() {
        let empty = captured(b"");
        let logged_in = captured(b"Logged in using ChatGPT\n");
        let (status, _) =
            classify_completed_login_probe(true, Some(0), &empty, &logged_in, "Codex");
        assert_eq!(status, LoginStatus::Yes);

        let logged_out = captured(b"Not logged in\r\n");
        let (status, detail) =
            classify_completed_login_probe(false, Some(1), &empty, &logged_out, "Codex");
        assert_eq!(status, LoginStatus::No);
        assert_eq!(detail, "Not logged in");

        let configuration_error = captured(b"Error loading config");
        let (status, detail) =
            classify_completed_login_probe(false, Some(1), &empty, &configuration_error, "Codex");
        assert_eq!(status, LoginStatus::Unknown);
        assert!(detail.contains("code 1"));
        assert!(detail.contains("Error loading config"));

        let truncated_logged_out = CappedBytes {
            bytes: b"Not logged in".to_vec(),
            truncated: true,
        };
        let (status, _) =
            classify_completed_login_probe(false, Some(1), &empty, &truncated_logged_out, "Codex");
        assert_eq!(status, LoginStatus::Unknown);

        let (status, _) = classify_login_probe(BoundedProcessResult::TimedOut, "Codex");
        assert_eq!(status, LoginStatus::Unknown);
        let (status, detail) = classify_login_probe(
            BoundedProcessResult::RunError("program missing".to_string()),
            "Codex",
        );
        assert_eq!(status, LoginStatus::Unknown);
        assert!(detail.contains("program missing"));
    }

    #[cfg(any(unix, windows))]
    fn synthetic_exit_status(code: i32) -> ExitStatus {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            ExitStatusExt::from_raw(code << 8)
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::ExitStatusExt;
            ExitStatusExt::from_raw(code as u32)
        }
    }

    #[cfg(any(unix, windows))]
    fn exited_probe(code: i32, stdout: &[u8], stderr: &[u8]) -> BoundedProcessResult {
        BoundedProcessResult::Exited {
            status: synthetic_exit_status(code),
            stdout: captured(stdout),
            stderr: captured(stderr),
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn cursor_health_checks_both_wsl_and_the_in_distro_agent() {
        let available = cursor_health_from_probe(
            "cursor",
            PathBuf::from("wsl"),
            "Ubuntu",
            "/agent",
            exited_probe(0, b"", b""),
        );
        assert!(available.resolved);
        assert_eq!(available.logged_in, LoginStatus::Unknown);

        let missing = cursor_health_from_probe(
            "cursor",
            PathBuf::from("wsl"),
            "Ubuntu",
            "/agent",
            exited_probe(1, b"", b""),
        );
        assert!(!missing.resolved);
        assert!(missing.detail.contains("agent /agent is missing"));

        let timed_out = cursor_health_from_probe(
            "cursor",
            PathBuf::from("wsl"),
            "Ubuntu",
            "/agent",
            BoundedProcessResult::TimedOut,
        );
        assert!(!timed_out.resolved);
        assert!(timed_out.detail.contains("timed out"));
    }

    #[tokio::test]
    async fn bounded_process_caps_both_pipes_and_preserves_failure_status() {
        let result = capture_bounded(
            fixture_command("flood-failure"),
            Duration::from_secs(5),
            1024,
        )
        .await;
        let BoundedProcessResult::Exited {
            status,
            stdout,
            stderr,
        } = result
        else {
            panic!("flood fixture did not exit: {result:?}");
        };
        assert_eq!(status.code(), Some(7));
        assert_eq!(stdout.bytes.len(), 1024);
        assert_eq!(stderr.bytes.len(), 1024);
        assert!(stdout.truncated);
        assert!(stderr.truncated);
    }

    #[tokio::test]
    async fn bounded_readers_timeout_after_stdout_closes_does_not_double_await() {
        let (stdout, stdout_writer) = tokio::io::duplex(64);
        let (stderr, _stderr_writer) = tokio::io::duplex(64);
        drop(stdout_writer);
        let mut stdout_reader = Some(tokio::spawn(read_capped(stdout, 64)));
        let mut stderr_reader = Some(tokio::spawn(read_capped(stderr, 64)));
        let completed = tokio::time::timeout(Duration::from_millis(50), async {
            finish_reader(&mut stdout_reader).await.unwrap();
            finish_reader(&mut stderr_reader).await.unwrap();
        })
        .await;
        assert!(
            completed.is_err(),
            "stderr must remain open past the deadline"
        );
        // This is the production timeout cleanup path; a consumed stdout handle must be absent.
        abort_readers(&mut stdout_reader, &mut stderr_reader).await;
        assert!(stdout_reader.is_none());
        assert!(stderr_reader.is_none());
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn cursor_api_reachability_is_bounded_and_only_warns() {
        for (api_port, output, expected) in [
            (
                "curl=unreachable\ncurl.exe=reachable\n",
                "WARNING: Hive API unreachable from WSL with curl; curl.exe works",
            ),
            (
                "curl=reachable\ncurl.exe=reachable\n",
                "Hive API reachable from WSL with curl and curl.exe",
            ),
            (
                "curl=reachable\ncurl.exe=unreachable\n",
                "WARNING: Hive API reachable from WSL with curl; curl.exe is unreachable",
            ),
            (
                "curl=unreachable\ncurl.exe=unreachable\n",
                "WARNING: Hive API unreachable from WSL with curl and curl.exe",
            ),
            (
                "unexpected",
                "WARNING: Hive API reachability probe returned an unexpected result",
            ),
        ].into_iter().flat_map(|(output, expected)| {
            [18800, 18837].map(|api_port| (api_port, output, expected))
        }) {
            let health = cursor_health_from_probe(
                "cursor",
                PathBuf::from("wsl"),
                "Test Distro",
                "/agent",
                exited_probe(0, b"", b""),
            );
            let health =
                cursor_api_health_with_probe(health, "Test Distro", api_port, |args, timeout| async move {
                    assert_eq!(&args[..5], ["-d", "Test Distro", "--", "sh", "-c"]);
                    assert!(args[5].contains("for client in curl curl.exe"));
                    assert!(args[5].contains("--max-time 1"));
                    assert!(args[5].contains(&format!("http://localhost:{api_port}/api/health")));
                    if api_port != 18800 { assert!(!args[5].contains("localhost:18800")); }
                    assert_eq!(timeout, CURSOR_PROBE_TIMEOUT);
                    exited_probe(0, output.as_bytes(), b"")
                })
                .await;
            assert!(health.resolved);
            assert_eq!(health.logged_in, LoginStatus::Unknown);
            assert!(health.detail.ends_with(expected), "{}", health.detail);
        }
        for result in [
            BoundedProcessResult::TimedOut,
            BoundedProcessResult::RunError("missing".into()),
        ] {
            let health = cursor_health_from_probe(
                "cursor",
                PathBuf::from("wsl"),
                "Ubuntu",
                "/agent",
                exited_probe(0, b"", b""),
            );
            let health = cursor_api_health_with_probe(health, "Ubuntu", 18800, |_, _| async { result }).await;
            assert!(health.resolved);
            assert!(health.detail.contains("WARNING:"));
        }
        let missing = cursor_health_from_probe(
            "cursor",
            PathBuf::from("wsl"),
            "Ubuntu",
            "/agent",
            exited_probe(1, b"", b""),
        );
        let missing = cursor_api_health_with_probe(missing, "Ubuntu", 18800, |_, _| async {
            panic!("missing agents must not run the reachability probe")
        })
        .await;
        assert!(!missing.resolved);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn refreshed_path_queries_are_bounded_async_killable_and_best_effort() {
        let directory = tempfile::tempdir().unwrap();
        let ready_path = directory.path().join("ready");
        let lock_path = directory.path().join("child.lock");
        let query_ready_path = ready_path.clone();
        let query_lock_path = lock_path.clone();
        let (timeout_tx, timeout_rx) = tokio::sync::oneshot::channel::<()>();
        let mut hklm_timeout_rx = Some(timeout_rx);
        let refresh = tokio::spawn(async move {
            refreshed_windows_path_with_runner(move |key| {
                let is_hklm = key.starts_with("HKLM");
                let hklm_command = is_hklm.then(|| {
                    let mut command = fixture_command("stall");
                    command
                        .env(PROCESS_FIXTURE_READY, &query_ready_path)
                        .env(PROCESS_FIXTURE_LOCK, &query_lock_path);
                    command
                });
                let deadline_rx = is_hklm.then(|| {
                    hklm_timeout_rx
                        .take()
                        .expect("HKLM query should run once")
                });
                async move {
                    if let (Some(command), Some(rx)) = (hklm_command, deadline_rx) {
                        capture_bounded_until(
                            command,
                            async move {
                                let _ = rx.await;
                            },
                            REGISTRY_OUTPUT_CAP,
                        )
                        .await
                    } else {
                        exited_probe(0, b"    Path    REG_SZ    C:\\User\\bin\r\n", b"")
                    }
                }
            })
            .await
        });

        for _ in 0..1000 {
            if ready_path.is_file() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            ready_path.is_file(),
            "the stalled child fixture never started"
        );

        let (ping_tx, ping_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = ping_tx.send(());
        });
        ping_rx
            .await
            .expect("Tokio runtime should stay responsive while a registry query stalls");

        timeout_tx
            .send(())
            .expect("stalled registry query should still be awaiting its bound");

        let refreshed = refresh.await.unwrap();

        assert_eq!(refreshed, Some(OsString::from(r"C:\User\bin")));
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("timed-out registry child should be killed and its lock released");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn refreshed_path_combines_successful_machine_and_user_queries() {
        let refreshed = refreshed_windows_path_with_command(
            |key| {
                if key.starts_with("HKLM") {
                    fixture_command("registry-machine")
                } else {
                    fixture_command("registry-user")
                }
            },
            Duration::from_secs(5),
        )
        .await;

        assert_eq!(
            refreshed,
            Some(OsString::from(r"C:\Machine\bin;C:\User\bin"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_resolution_accepts_cmd_shims_but_not_powershell_only_shims() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("codex.cmd"), "@echo off\r\n").unwrap();
        std::fs::write(directory.path().join("cursor.ps1"), "exit 0\r\n").unwrap();
        let path = directory.path().as_os_str();
        let pathext = OsStr::new(".COM;.EXE;.BAT;.CMD;.PS1");

        let codex = resolve_executable_in_path("codex", path, Some(pathext)).unwrap();
        assert_eq!(codex.file_name().unwrap().to_string_lossy(), "codex.CMD");
        assert!(resolve_executable_in_path("cursor", path, Some(pathext)).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn windows_resolution_preserves_non_unicode_paths_and_appends_pathext_as_os_strings() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        let quoted = [b'"' as u16, b'C' as u16, b':' as u16, 0xd800, b'"' as u16];
        let trimmed = trim_windows_path_quotes(PathBuf::from(OsString::from_wide(&quoted)));
        assert_eq!(
            trimmed.as_os_str().encode_wide().collect::<Vec<_>>(),
            quoted[1..quoted.len() - 1]
        );

        let unmatched = [b'"' as u16, b'C' as u16, b':' as u16, 0xd800];
        let unchanged = trim_windows_path_quotes(PathBuf::from(OsString::from_wide(&unmatched)));
        assert_eq!(
            unchanged.as_os_str().encode_wide().collect::<Vec<_>>(),
            unmatched
        );

        let raw_base = [b'C' as u16, b':' as u16, b'\\' as u16, 0xd800, b'x' as u16];
        let base = PathBuf::from(OsString::from_wide(&raw_base));
        let candidates = executable_candidates(&base, Some(OsStr::new(".PS1;.cmd;.BAT;.exe")));
        let expected_suffixes = [".CMD", ".BAT", ".EXE"];
        assert_eq!(candidates.len(), expected_suffixes.len());
        for (candidate, suffix) in candidates.iter().zip(expected_suffixes) {
            let units = candidate.as_os_str().encode_wide().collect::<Vec<_>>();
            assert_eq!(&units[..raw_base.len()], &raw_base);
            assert_eq!(
                &units[raw_base.len()..],
                OsStr::new(suffix).encode_wide().collect::<Vec<_>>()
            );
        }

        assert_eq!(
            executable_candidates(Path::new("codex.cmd"), Some(OsStr::new(".CMD"))),
            vec![PathBuf::from("codex.cmd")]
        );
        assert!(executable_candidates(Path::new("cursor.ps1"), Some(OsStr::new(".PS1"))).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn windows_refreshed_path_rejects_unsafe_entries_before_probing_and_merging() {
        let existing_dir = tempfile::tempdir().unwrap();
        let safe_dir = tempfile::tempdir().unwrap();
        let safe_bin = safe_dir.path().join("newcli.CMD");
        std::fs::write(&safe_bin, "@echo off\r\n").unwrap();

        let rejected_entries = [
            ".",
            "",
            r"relative\bin",
            r".\sub",
            "C:relative",
            r"\rooted\bin",
            r"\\server\share\bin",
            "//server/share/bin",
            r"\\?\UNC\server\share\bin",
            r"\\?\UNC\",
            r"\\.\C:\bin",
        ];
        for entry in rejected_entries {
            assert!(
                !is_safe_windows_refreshed_path_dir(Path::new(entry)),
                "refreshed PATH entry should be rejected: {entry:?}"
            );
        }
        assert!(is_safe_windows_refreshed_path_dir(safe_dir.path()));

        let pathext = Some(OsStr::new(".EXE;.CMD"));
        let unsafe_only = rejected_entries.join(";");
        assert!(sanitize_windows_refreshed_path(OsStr::new(&unsafe_only)).is_none());
        assert!(resolve_from_refreshed_path_in(
            "newcli",
            existing_dir.path().as_os_str(),
            Some(OsStr::new(&unsafe_only)),
            pathext,
        )
        .is_none());
        assert!(resolve_windows_spawn_on_miss(
            "newcli",
            Some(existing_dir.path().as_os_str()),
            pathext,
            || Some(OsString::from(&unsafe_only)),
        )
        .is_none());

        let poisoned_refreshed = format!("{unsafe_only};{}", safe_dir.path().display());
        let resolved = resolve_windows_spawn_on_miss(
            "newcli",
            Some(existing_dir.path().as_os_str()),
            pathext,
            || Some(OsString::from(&poisoned_refreshed)),
        )
        .expect("valid local drive directory after unsafe entries must still resolve");
        assert_eq!(resolved.executable, safe_bin);

        let merged_dirs: Vec<PathBuf> = std::env::split_paths(&resolved.child_path).collect();
        assert_eq!(
            merged_dirs,
            vec![safe_dir.path().to_path_buf(), existing_dir.path().to_path_buf()]
        );
        let direct_merged: Vec<PathBuf> = std::env::split_paths(&merge_windows_paths(
            OsStr::new(&poisoned_refreshed),
            existing_dir.path().as_os_str(),
        ))
        .collect();
        assert_eq!(
            direct_merged,
            vec![safe_dir.path().to_path_buf(), existing_dir.path().to_path_buf()]
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_reg_exe_path_uses_system_root_and_falls_back_to_c_windows() {
        assert_eq!(
            windows_reg_exe_path(Some(OsStr::new(r"D:\WinNT"))),
            PathBuf::from(r"D:\WinNT\System32\reg.exe")
        );
        for fallback_input in [
            None,
            Some(OsStr::new("")),
            Some(OsStr::new(".")),
            Some(OsStr::new(r"relative\Windows")),
            Some(OsStr::new(r"\\attacker\share")),
        ] {
            assert_eq!(
                windows_reg_exe_path(fallback_input),
                PathBuf::from(r"C:\Windows\System32\reg.exe"),
                "unexpected reg.exe path for SystemRoot={fallback_input:?}"
            );
        }

        let command = default_windows_path_query(r"HKCU\Environment");
        let program = PathBuf::from(command.as_std().get_program());
        assert!(is_safe_windows_refreshed_path_dir(&program));
        assert!(program.ends_with(Path::new("System32").join("reg.exe")));
    }
}
