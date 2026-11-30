use crate::actions::session::{dispatch_continue_after_planning, dispatch_mark_plan_ready};
use crate::actions::{ActionContext, Caller};
use crate::cli::model_preferences::{
    builtin_model_preferences_snapshot, ModelPreferencesSnapshot,
};
use crate::cli::CliRegistry;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use serde::{de::DeserializeOwned, Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path as FsPath;
use std::sync::Arc;

use super::{validate_cli, validate_session_id};
use crate::http::error::ApiError;
use crate::http::state::AppState;
use crate::pty::AgentConfig;
use crate::session::{
    CompletionBlockedError, CompletionError, DebateDebaterConfig, DebateDebaterStatus,
    DebateLaunchConfig, FusionLaunchConfig, FusionVariantConfig, FusionVariantStatus,
    HiveLaunchConfig, QaWorkerConfig, SessionController,
};

/// Reject a tier ceiling outside `1..=100` at the launch boundary, where the
/// operator can still be told what was wrong.
fn validate_tier_policy(policy: &crate::domain::TierPolicy) -> Result<(), ApiError> {
    if !(1..=100).contains(&policy.ceiling_percent) {
        return Err(ApiError::bad_request(format!(
            "tier_policy.ceiling_percent must be between 1 and 100, got {}",
            policy.ceiling_percent
        )));
    }
    Ok(())
}

/// Resolve the tier ladder once per distinct provider in the roster and freeze it
/// into the launch policy. A running session never re-resolves these entries, so a
/// later edit to the project override cannot change what an in-flight session does.
fn snapshot_tier_ladders<'a>(
    providers: impl IntoIterator<Item = &'a str>,
    project_path: &FsPath,
    institutional_wiki_root: Option<&FsPath>,
) -> BTreeMap<String, crate::cli::ResolvedTierLadder> {
    providers
        .into_iter()
        .map(str::to_string)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|provider| {
            let ladder = crate::cli::resolve_tier_ladder(project_path, institutional_wiki_root);
            (provider, ladder)
        })
        .collect()
}

/// Validate the operator's tier policy and attach the launch-time ladder snapshot.
fn prepare_hive_execution_policy<'a>(
    mut policy: crate::domain::HiveExecutionPolicy,
    providers: impl IntoIterator<Item = &'a str>,
    project_path: &FsPath,
    institutional_wiki_root: Option<&FsPath>,
) -> Result<crate::domain::HiveExecutionPolicy, ApiError> {
    validate_tier_policy(&policy.tier_policy)?;
    policy.tier_policy.ladder =
        snapshot_tier_ladders(providers, project_path, institutional_wiki_root);
    Ok(policy)
}

async fn dispatch_session_action(
    state: &Arc<AppState>,
    action: &str,
    input: Value,
) -> Result<Value, ApiError> {
    let ctx = ActionContext::new(Caller::Http, Arc::clone(state));
    state
        .registry()
        .dispatch(action, &ctx, input)
        .await
        .map_err(ApiError::from)
}

fn decode_action_output<T: DeserializeOwned>(action: &str, value: Value) -> Result<T, ApiError> {
    serde_json::from_value(value).map_err(|e| {
        ApiError::internal(format!(
            "Action {} returned an unexpected payload: {}",
            action, e
        ))
    })
}

fn launch_response_from_action_output(
    value: &Value,
    message: &str,
) -> Result<LaunchResponse, ApiError> {
    let session_id = value
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::internal("Launch action returned a session without an id"))?
        .to_string();
    Ok(LaunchResponse {
        session_id,
        message: message.to_string(),
        qa_timeout_secs: value.get("qa_timeout_secs").and_then(Value::as_u64),
        warnings: Vec::new(),
    })
}

fn evaluator_config_from_request(
    evaluator_config: Option<AgentConfig>,
    evaluator_cli: Option<String>,
    evaluator_model: Option<String>,
    default_cli: Option<&str>,
    default_model: Option<&str>,
) -> Result<Option<AgentConfig>, ApiError> {
    if let Some(mut config) = evaluator_config {
        validate_cli(&config.cli)?;
        if config.label.is_none() {
            config.label = Some("Evaluator".to_string());
        }
        return Ok(Some(config));
    }

    if let Some(evaluator_cli) = evaluator_cli {
        validate_cli(&evaluator_cli)?;
        return Ok(Some(AgentConfig {
            cli: evaluator_cli,
            model: evaluator_model,
            flags: vec![],
            label: Some("Evaluator".to_string()),
            name: None,
            description: None,
            role: None,
            initial_prompt: None,
        }));
    }

    if let Some(default_cli) = default_cli {
        validate_cli(default_cli)?;
        return Ok(Some(AgentConfig {
            cli: default_cli.to_string(),
            model: evaluator_model.or_else(|| default_model.map(str::to_string)),
            flags: vec![],
            label: Some("Evaluator".to_string()),
            name: None,
            description: None,
            role: None,
            initial_prompt: None,
        }));
    }

    Ok(None)
}

fn completion_blocked_to_api_error(error: CompletionBlockedError) -> ApiError {
    let mut details = std::collections::HashMap::new();
    details.insert(
        "current_state".to_string(),
        serde_json::json!(error.current_state),
    );
    details.insert(
        "unblock_paths".to_string(),
        serde_json::json!(error.unblock_paths),
    );
    details.insert(
        "remaining_quiescence_seconds".to_string(),
        serde_json::json!(error.remaining_quiescence_seconds),
    );
    ApiError::conflict_with_details(error.error, details)
}

fn map_completion_error(error: CompletionError) -> ApiError {
    match error {
        CompletionError::Blocked(blocked) => completion_blocked_to_api_error(blocked),
        CompletionError::NotFound(message) => ApiError::not_found(message),
        CompletionError::Storage(message) => ApiError::internal(message),
    }
}

#[derive(Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub name: Option<String>,
    pub color: Option<String>,
    pub session_type: String,
    pub status: String,
    pub project_path: String,
    pub created_at: String,
    pub last_activity_at: String,
}

#[derive(Serialize)]
pub struct SessionDetailResponse {
    #[serde(flatten)]
    pub info: SessionInfo,
    pub model_preferences_snapshot: ModelPreferencesSnapshot,
}

#[derive(Debug, Deserialize)]
pub struct ModelPreferencesQuery {
    #[serde(alias = "sessionId")]
    pub session_id: Option<String>,
}

#[derive(Serialize)]
pub struct SessionListResponse {
    pub sessions: Vec<SessionInfo>,
}

#[derive(Deserialize)]
pub struct LaunchHiveRequest {
    #[allow(dead_code)]
    pub issue_url: Option<String>,
    pub task_description: Option<String>,
    pub worker_count: Option<u8>,
    pub project_path: String,
    pub command: Option<String>,
    // NOTE: evaluator_cli/model intentionally omitted - /api/sessions/hive does not
    // support evaluator launches; use POST /api/sessions with with_evaluator=true instead.
    pub name: Option<String>,
    pub color: Option<String>,
}

#[derive(Deserialize)]
pub struct LaunchSwarmRequest {
    #[allow(dead_code)]
    pub issue_url: Option<String>,
    pub task_description: Option<String>,
    pub planner_count: Option<u8>,
    pub project_path: String,
    pub default_cli: Option<String>,
    pub default_model: Option<String>,
    pub queen_config: Option<AgentConfig>,
    pub planner_config: Option<AgentConfig>,
    pub workers_per_planner: Option<Vec<AgentConfig>>,
    pub evaluator_config: Option<AgentConfig>,
    pub evaluator_cli: Option<String>,
    pub evaluator_model: Option<String>,
    pub qa_workers: Option<Vec<QaWorkerConfig>>,
    pub name: Option<String>,
    pub color: Option<String>,
}

#[derive(Deserialize)]
pub struct LaunchFusionVariantRequest {
    pub name: String,
    pub cli: Option<String>,
    pub model: Option<String>,
    pub flags: Option<Vec<String>>,
}

#[derive(Deserialize)]
pub struct LaunchFusionRequest {
    pub project_path: String,
    pub task_description: String,
    pub variants: Vec<LaunchFusionVariantRequest>,
    pub judge_cli: Option<String>,
    pub judge_model: Option<String>,
    pub with_planning: Option<bool>,
    pub default_cli: Option<String>,
    pub default_model: Option<String>,
    pub name: Option<String>,
    pub color: Option<String>,
}

#[derive(Deserialize)]
pub struct LaunchDebateDebaterRequest {
    pub name: String,
    pub stance: Option<String>,
    pub cli: Option<String>,
    pub model: Option<String>,
    pub flags: Option<Vec<String>>,
}

#[derive(Deserialize)]
pub struct LaunchDebateRequest {
    pub project_path: String,
    pub topic: String,
    pub rounds: Option<u8>,
    pub debaters: Vec<LaunchDebateDebaterRequest>,
    pub judge_cli: Option<String>,
    pub judge_model: Option<String>,
    pub with_planning: Option<bool>,
    pub default_cli: Option<String>,
    pub default_model: Option<String>,
    pub name: Option<String>,
    pub color: Option<String>,
}

#[derive(Deserialize)]
pub struct LaunchSoloRequest {
    pub retirement_settings: Option<crate::session::retirement::RetirementSettings>,
    #[serde(default)]
    pub agent_transports: crate::domain::agent_transport::AgentTransports,
    pub project_path: String,
    pub task_description: Option<String>,
    pub cli: String,
    pub model: Option<String>,
    pub flags: Option<Vec<String>>,
    pub evaluator_config: Option<AgentConfig>,
    pub evaluator_cli: Option<String>,
    pub evaluator_model: Option<String>,
    pub with_evaluator: Option<bool>,
    pub name: Option<String>,
    pub color: Option<String>,
}

#[derive(Deserialize)]
pub struct CreateSessionRequest {
    pub retirement_settings: Option<crate::session::retirement::RetirementSettings>,
    #[serde(default)]
    pub agent_transports: crate::domain::agent_transport::AgentTransports,
    pub project_path: String,
    pub mode: String,
    pub objective: Option<String>,
    pub default_cli: Option<String>,
    pub default_model: Option<String>,
    #[serde(alias = "default_principal_cli")]
    pub principal_cli: Option<String>,
    #[serde(alias = "default_principal_model")]
    pub principal_model: Option<String>,
    #[serde(alias = "default_principal_flags")]
    pub principal_flags: Option<Vec<String>>,
    pub worker_count: Option<u8>,
    pub workers: Option<Vec<AgentConfig>>,
    pub execution_policy: Option<crate::domain::HiveExecutionPolicy>,
    pub variants: Option<Vec<LaunchFusionVariantRequest>>,
    pub debaters: Option<Vec<LaunchDebateDebaterRequest>>,
    pub rounds: Option<u8>,
    pub judge_cli: Option<String>,
    pub judge_model: Option<String>,
    pub with_planning: Option<bool>,
    pub with_evaluator: Option<bool>,
    pub evaluator_config: Option<AgentConfig>,
    pub evaluator_cli: Option<String>,
    pub evaluator_model: Option<String>,
    pub qa_workers: Option<Vec<QaWorkerConfig>>,
    /// QA inactivity window; omitted/null uses the persisted 300-second default.
    #[serde(default)]
    pub qa_timeout_secs: Option<u64>,
    pub smoke_test: Option<bool>,
    #[serde(default)]
    pub work_graph_archetype: Option<String>,
    #[serde(default)]
    pub work_graph_parameters: std::collections::BTreeMap<String, String>,
    pub name: Option<String>,
    pub color: Option<String>,
}

#[derive(Deserialize)]
pub struct LaunchSessionRequest {
    #[serde(rename = "mode")]
    pub _mode: Option<String>,
}

#[derive(Deserialize)]
pub struct UpdateSessionRequest {
    #[serde(default, deserialize_with = "deserialize_nullable_update_field")]
    pub name: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable_update_field")]
    pub color: Option<Option<String>>,
}

fn deserialize_nullable_update_field<'de, D>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
pub struct SelectFusionWinnerRequest {
    pub variant: String,
}

#[derive(Serialize)]
pub struct LaunchResponse {
    pub session_id: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qa_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Serialize)]
pub struct FusionStatusResponse {
    pub session_id: String,
    pub state: String,
    pub variants: Vec<FusionVariantStatus>,
}

#[derive(Serialize)]
pub struct FusionEvaluationResponse {
    pub session_id: String,
    pub state: String,
    pub report_path: String,
    pub report: Option<String>,
}

#[derive(Serialize)]
pub struct DebateStatusResponse {
    pub session_id: String,
    pub state: String,
    pub debaters: Vec<DebateDebaterStatus>,
}

#[derive(Serialize)]
pub struct DebateEvaluationResponse {
    pub session_id: String,
    pub state: String,
    pub report_path: String,
    pub report: Option<String>,
}

/// Queen and Master Planner for an HTTP hive launch.
///
/// With no caller override the launch uses the default lineup: Opus (medium)
/// Queen and a Fable (low) Master Planner. A caller that names its own CLI or
/// model keeps the plain config, and its planner launches from the Queen's
/// config as before.
fn hive_queen_and_planner(
    has_shared_agent_override: bool,
    default_cli: &str,
    queen_model: Option<String>,
) -> (AgentConfig, Option<AgentConfig>) {
    if has_shared_agent_override {
        let queen = AgentConfig {
            cli: default_cli.to_string(),
            model: queen_model,
            flags: vec![],
            label: Some("Queen".to_string()),
            name: None,
            description: None,
            role: None,
            initial_prompt: None,
        };
        (queen, None)
    } else {
        (
            SessionController::default_hive_queen_config(),
            Some(SessionController::default_master_planner_config()),
        )
    }
}

/// POST /api/sessions - Create a session via the vNext API surface.
///
/// For now this immediately launches Hive/Fusion sessions using the existing controller
/// rather than creating a persisted draft session.
pub async fn create_session(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateSessionRequest>,
) -> Result<(StatusCode, Json<LaunchResponse>), ApiError> {
    let mode = req.mode.trim().to_ascii_lowercase();
    let qa_timeout_secs = req.qa_timeout_secs;
    let has_shared_agent_override = req.default_cli.is_some() || req.default_model.is_some();
    let default_cli = req
        .default_cli
        .clone()
        .unwrap_or_else(|| "claude".to_string());
    validate_cli(&default_cli)?;

    let (status, Json(mut response)) = match mode.as_str() {
        "hive" => {
            let prefs_snapshot = state.session_controller.read().snapshot_model_preferences();
            #[cfg(test)]
            crate::session::SessionController::test_sync_hook(
                &req.project_path,
                "http-preferences-captured",
                None,
            );
            let queen_model = req
                .default_model
                .clone()
                .or_else(|| CliRegistry::default_model(&default_cli).map(str::to_string));
            let (queen_config, planner_config) =
                hive_queen_and_planner(has_shared_agent_override, &default_cli, queen_model.clone());

            let principal_cli_overridden = req.principal_cli.is_some();
            let uses_snapshot_principal = !principal_cli_overridden && !has_shared_agent_override;
            let worker_count = req.worker_count.unwrap_or(1);
            if req.workers.is_none()
                && worker_count > 0
                && uses_snapshot_principal
                && req.principal_model.is_some()
            {
                return Err(ApiError::bad_request(
                    "principal_cli is required when principal_model overrides the generated Hive workers",
                ));
            }
            let principal_cli = req.principal_cli.unwrap_or_else(|| {
                if has_shared_agent_override {
                    default_cli.clone()
                } else {
                    prefs_snapshot.session_principal.cli.clone()
                }
            });
            validate_cli(&principal_cli)?;
            let principal_model = req.principal_model.or_else(|| {
                if has_shared_agent_override && !principal_cli_overridden {
                    req.default_model
                        .clone()
                        .or_else(|| CliRegistry::default_model(&principal_cli).map(str::to_string))
                } else if uses_snapshot_principal {
                    Some(prefs_snapshot.session_principal.model.clone())
                } else {
                    CliRegistry::default_model(&principal_cli).map(str::to_string)
                }
            });
            let principal_flags = req.principal_flags.unwrap_or_else(|| {
                if uses_snapshot_principal {
                    prefs_snapshot.session_principal.flags.clone()
                } else {
                    Vec::new()
                }
            });

            let worker_config = AgentConfig {
                cli: principal_cli,
                model: principal_model,
                flags: principal_flags,
                label: None,
                name: None,
                description: None,
                role: None,
                initial_prompt: None,
            };
            let workers = if let Some(workers) = req.workers {
                for worker in &workers {
                    validate_cli(&worker.cli)?;
                }
                workers
            } else {
                vec![worker_config; worker_count as usize]
            };

            let evaluator_config = evaluator_config_from_request(
                req.evaluator_config,
                req.evaluator_cli,
                req.evaluator_model,
                req.with_evaluator
                    .unwrap_or(true)
                    .then_some(default_cli.as_str()),
                queen_model.as_deref(),
            )?;
            let with_evaluator = req.with_evaluator.unwrap_or(true);

            let execution_policy = {
                // Resolve against the same institutional wiki root the /api/tier-ladder
                // preview uses, so what the operator previewed is what gets frozen.
                let institutional_wiki_root = {
                    let config = state.config.read().await;
                    crate::cli::health::configured_institutional_wiki_root(&config)
                };
                let mut providers: Vec<&str> = vec![queen_config.cli.as_str()];
                providers.extend(workers.iter().map(|worker| worker.cli.as_str()));
                prepare_hive_execution_policy(
                    req.execution_policy.unwrap_or_default(),
                    providers,
                    FsPath::new(&req.project_path),
                    institutional_wiki_root.as_deref(),
                )?
            };

            let config = HiveLaunchConfig {
                retirement_settings: req.retirement_settings,
                project_path: req.project_path,
                name: req.name,
                color: req.color,
                queen_config,
                planner_config,
                workers,
                execution_policy,
                prompt: req.objective.filter(|value| !value.trim().is_empty()),
                with_planning: req.with_planning.unwrap_or(false),
                with_evaluator,
                evaluator_config,
                qa_workers: req.qa_workers,
                smoke_test: req.smoke_test.unwrap_or(false),
                agent_transports: req.agent_transports,
                work_graph_archetype: req.work_graph_archetype,
                work_graph_parameters: req.work_graph_parameters,
            };

            let mut ctx = ActionContext::new(Caller::Http, Arc::clone(&state));
            ctx.hive_launch_preferences = Some(prefs_snapshot);
            let output = state
                .registry()
                .dispatch(
                    "session.launch_hive_v2",
                    &ctx,
                    serde_json::to_value(config).map_err(|e| {
                        ApiError::internal(format!("Failed to serialize launch config: {}", e))
                    })?,
                )
                .await?;

            let launch_response = launch_response_from_action_output(&output, "Session created")?;
            Ok((StatusCode::CREATED, Json(launch_response)))
        }
        "fusion" => {
            let variants = req
                .variants
                .filter(|variants| !variants.is_empty())
                .ok_or_else(|| {
                    ApiError::bad_request("Fusion sessions require at least one variant")
                })?
                .into_iter()
                .map(|variant| {
                    let cli = variant.cli.unwrap_or_else(|| default_cli.clone());
                    validate_cli(&cli)?;
                    Ok(FusionVariantConfig {
                        name: variant.name,
                        cli,
                        model: variant.model,
                        flags: variant.flags.unwrap_or_default(),
                    })
                })
                .collect::<Result<Vec<_>, ApiError>>()?;

            let task_description = req
                .objective
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| {
                    ApiError::bad_request("Fusion sessions require a non-empty objective")
                })?;

            let judge_cli = req.judge_cli.unwrap_or_else(|| default_cli.clone());
            validate_cli(&judge_cli)?;

            let config = FusionLaunchConfig {
                project_path: req.project_path,
                name: req.name,
                color: req.color,
                variants,
                task_description,
                judge_config: AgentConfig {
                    cli: judge_cli,
                    model: req.judge_model.or(req.default_model.clone()),
                    flags: vec![],
                    label: Some("Fusion Judge".to_string()),
                    name: None,
                    description: None,
                    role: None,
                    initial_prompt: None,
                },
                queen_config: None,
                with_planning: req.with_planning.unwrap_or(false),
                default_cli,
                default_model: req.default_model,
            };

            let output = dispatch_session_action(
                &state,
                "session.launch_fusion",
                serde_json::to_value(config).map_err(|e| {
                    ApiError::internal(format!("Failed to serialize launch config: {}", e))
                })?,
            )
            .await?;

            Ok((
                StatusCode::CREATED,
                Json(launch_response_from_action_output(
                    &output,
                    "Session created",
                )?),
            ))
        }
        "debate" => {
            let debaters = req
                .debaters
                .filter(|debaters| !debaters.is_empty())
                .ok_or_else(|| {
                    ApiError::bad_request("Debate sessions require at least one debater")
                })?
                .into_iter()
                .map(|debater| {
                    let cli = debater.cli.unwrap_or_else(|| default_cli.clone());
                    validate_cli(&cli)?;
                    Ok(DebateDebaterConfig {
                        name: debater.name,
                        stance: debater.stance,
                        cli,
                        model: debater.model,
                        flags: debater.flags.unwrap_or_default(),
                    })
                })
                .collect::<Result<Vec<_>, ApiError>>()?;

            let topic = req
                .objective
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| {
                    ApiError::bad_request("Debate sessions require a non-empty objective")
                })?;

            let rounds = req.rounds.unwrap_or(3);
            if rounds == 0 {
                return Err(ApiError::bad_request(
                    "Debate sessions require at least one round",
                ));
            }

            let judge_cli = req.judge_cli.unwrap_or_else(|| default_cli.clone());
            validate_cli(&judge_cli)?;

            let config = DebateLaunchConfig {
                project_path: req.project_path,
                name: req.name,
                color: req.color,
                debaters,
                topic,
                rounds,
                judge_config: AgentConfig {
                    cli: judge_cli,
                    model: req.judge_model.or(req.default_model.clone()),
                    flags: vec![],
                    label: Some("Debate Judge".to_string()),
                    name: None,
                    description: None,
                    role: None,
                    initial_prompt: None,
                },
                queen_config: None,
                with_planning: req.with_planning.unwrap_or(false),
                default_cli,
                default_model: req.default_model,
            };

            let output = dispatch_session_action(
                &state,
                "session.launch_debate",
                serde_json::to_value(config).map_err(|e| {
                    ApiError::internal(format!("Failed to serialize launch config: {}", e))
                })?,
            )
            .await?;

            Ok((
                StatusCode::CREATED,
                Json(launch_response_from_action_output(
                    &output,
                    "Session created",
                )?),
            ))
        }
        _ => Err(ApiError::bad_request(
            "Unsupported mode. Valid options: hive, fusion, debate",
        )),
    }?;
    if let Some(timeout_secs) = qa_timeout_secs {
        let launch_state = Arc::clone(&state);
        let session_id = response.session_id.clone();
        let result = tokio::task::spawn_blocking(move || {
            launch_state.session_controller.read()
                .set_session_qa_timeout(&session_id, Some(timeout_secs))
        }).await;
        match result {
            Ok(Ok(session)) => response.qa_timeout_secs = Some(session.qa_timeout_secs),
            failure => {
                // A launched session must remain recoverable by its returned id.
                // Storage/join errors can include private paths; expose only the failure kind.
                let warning = if failure.is_err() {
                    "Could not confirm QA timeout persistence after launch; the session was created."
                } else {
                    "Failed to persist QA timeout after launch; the session was created."
                };
                tracing::warn!(session_id = %response.session_id, "{}", warning);
                response.warnings.push(warning.to_string());
                response.qa_timeout_secs = state.session_controller.read()
                    .get_session(&response.session_id).map(|session| session.qa_timeout_secs)
                    .or(response.qa_timeout_secs);
            }
        }
    } else {
        // Every launch mode already initializes/persists the effective default.
        response.qa_timeout_secs = Some(response.qa_timeout_secs.unwrap_or(300));
    }
    Ok((status, Json(response)))
}

/// POST /api/sessions/{id}/launch - Launch a previously created draft session.
pub async fn launch_session(
    Path(id): Path<String>,
    Json(_req): Json<LaunchSessionRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    validate_session_id(&id)?;

    Err(ApiError::internal(
        "Session draft launch is not yet implemented",
    ))
}

/// GET /api/sessions - List all sessions
pub async fn list_sessions(
    State(state): State<Arc<AppState>>,
) -> Result<Json<SessionListResponse>, ApiError> {
    let persisted = state
        .storage
        .list_sessions()
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let active_sessions = state.session_controller.read().list_sessions();
    let mut sessions = persisted
        .into_iter()
        .map(|s| {
            (
                s.id.clone(),
                SessionInfo {
                    id: s.id,
                    name: s.name,
                    color: s.color,
                    session_type: s.session_type,
                    status: s.state,
                    project_path: s.project_path,
                    created_at: s.created_at.to_rfc3339(),
                    last_activity_at: s.last_activity_at.to_rfc3339(),
                },
            )
        })
        .collect::<std::collections::HashMap<_, _>>();

    for session in active_sessions {
        sessions.insert(
            session.id.clone(),
            SessionInfo {
                id: session.id.clone(),
                name: session.name.clone(),
                color: session.color.clone(),
                session_type: match &session.session_type {
                    crate::session::SessionType::Hive { worker_count } => {
                        format!("Hive ({})", worker_count)
                    }
                    crate::session::SessionType::Swarm { planner_count } => {
                        format!("Swarm ({})", planner_count)
                    }
                    crate::session::SessionType::Fusion { variants } => {
                        format!("Fusion ({})", variants.len())
                    }
                    crate::session::SessionType::Debate { variants } => {
                        format!("Debate ({})", variants.len())
                    }
                    crate::session::SessionType::Solo { cli, .. } => format!("Solo ({})", cli),
                },
                status: format!("{:?}", session.state),
                project_path: session.project_path.to_string_lossy().to_string(),
                created_at: session.created_at.to_rfc3339(),
                last_activity_at: session.last_activity_at.to_rfc3339(),
            },
        );
    }

    let mut sessions = sessions.into_values().collect::<Vec<_>>();
    sessions.sort_by(|a, b| b.created_at.cmp(&a.created_at));

    Ok(Json(SessionListResponse { sessions }))
}

fn session_model_preferences_snapshot(
    state: &AppState,
    session_id: &str,
) -> Result<ModelPreferencesSnapshot, ApiError> {
    let snapshot = state
        .session_controller
        .read()
        .get_session_model_preferences_snapshot(session_id)
        .map_err(|_| {
            ApiError::internal(crate::session::SessionController::FROZEN_MODEL_PREFERENCES_UNAVAILABLE)
        })?;
    Ok(snapshot.unwrap_or_else(|| builtin_model_preferences_snapshot(None, None, None)))
}

/// GET /api/model-preferences - Live preview or session-scoped frozen snapshot (#475).
pub async fn get_model_preferences(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ModelPreferencesQuery>,
) -> Result<Json<ModelPreferencesSnapshot>, ApiError> {
    let Some(session_id) = query
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return Ok(Json(
            state.session_controller.read().resolve_live_model_preferences(),
        ));
    };

    validate_session_id(session_id)?;
    let exists = state
        .session_controller
        .read()
        .get_session(session_id)
        .is_some()
        || state.storage.load_session(session_id).is_ok();
    if !exists {
        return Err(ApiError::not_found(format!(
            "Session {} not found",
            session_id
        )));
    }

    Ok(Json(session_model_preferences_snapshot(&state, session_id)?))
}

/// GET /api/sessions/{id} - Get session details
pub async fn get_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<SessionDetailResponse>, ApiError> {
    let output =
        dispatch_session_action(&state, "session.get_info", serde_json::json!({ "id": id }))
            .await?;
    let info: SessionInfo = decode_action_output("session.get_info", output)?;
    let model_preferences_snapshot = session_model_preferences_snapshot(&state, &id)?;
    Ok(Json(SessionDetailResponse {
        info,
        model_preferences_snapshot,
    }))
}

/// POST /api/sessions/hive - Launch a new Hive session
pub async fn launch_hive(
    State(state): State<Arc<AppState>>,
    Json(req): Json<LaunchHiveRequest>,
) -> Result<(StatusCode, Json<LaunchResponse>), ApiError> {
    let output = dispatch_session_action(
        &state,
        "session.launch_hive",
        serde_json::json!({
            "project_path": req.project_path,
            "task_description": req.task_description,
            "worker_count": req.worker_count,
            "command": req.command,
            "name": req.name,
            "color": req.color,
        }),
    )
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(launch_response_from_action_output(
            &output,
            "Hive session launched",
        )?),
    ))
}

/// POST /api/sessions/swarm - Launch a new Swarm session
pub async fn launch_swarm(
    State(state): State<Arc<AppState>>,
    Json(req): Json<LaunchSwarmRequest>,
) -> Result<(StatusCode, Json<LaunchResponse>), ApiError> {
    let default_cli = req.default_cli.unwrap_or_else(|| "claude".to_string());
    validate_cli(&default_cli)?;
    let default_model = req
        .default_model
        .or_else(|| CliRegistry::default_model(&default_cli).map(str::to_string));
    let default_config = AgentConfig {
        cli: default_cli.clone(),
        model: default_model.clone(),
        flags: vec![],
        label: None,
        name: None,
        description: None,
        role: None,
        initial_prompt: None,
    };
    let queen_config = req.queen_config.unwrap_or_else(|| default_config.clone());
    validate_cli(&queen_config.cli)?;
    let planner_config = req.planner_config.unwrap_or_else(|| default_config.clone());
    validate_cli(&planner_config.cli)?;
    let workers_per_planner = match req.workers_per_planner {
        Some(workers) if workers.is_empty() => {
            return Err(ApiError::bad_request("workers_per_planner cannot be empty"));
        }
        Some(workers) => workers,
        None => vec![default_config.clone(); 2],
    };
    for worker in &workers_per_planner {
        validate_cli(&worker.cli)?;
    }

    let evaluator_config = evaluator_config_from_request(
        req.evaluator_config,
        req.evaluator_cli,
        req.evaluator_model,
        None,
        None,
    )?;
    let with_evaluator = evaluator_config.is_some();

    let config = crate::session::SwarmLaunchConfig {
        project_path: req.project_path,
        name: req.name,
        color: req.color,
        default_cli,
        default_model,
        queen_config,
        planner_count: req.planner_count.unwrap_or(2),
        planner_config,
        workers_per_planner,
        prompt: req.task_description,
        with_planning: false,
        with_evaluator,
        evaluator_config,
        qa_workers: req.qa_workers,
        smoke_test: false,
        planners: vec![],
    };

    let output = dispatch_session_action(
        &state,
        "session.launch_swarm",
        serde_json::to_value(config)
            .map_err(|e| ApiError::internal(format!("Failed to serialize launch config: {}", e)))?,
    )
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(launch_response_from_action_output(
            &output,
            "Swarm session launched",
        )?),
    ))
}

/// POST /api/sessions/solo - Launch a new solo session
pub async fn launch_solo(
    State(state): State<Arc<AppState>>,
    Json(req): Json<LaunchSoloRequest>,
) -> Result<(StatusCode, Json<LaunchResponse>), ApiError> {
    let agent_config = AgentConfig {
        cli: req.cli.clone(),
        model: req.model,
        flags: req.flags.unwrap_or_default(),
        label: None,
        name: None,
        description: None,
        role: None,
        initial_prompt: None,
    };

    let with_evaluator = req.with_evaluator.unwrap_or(true);
    let evaluator_config = evaluator_config_from_request(
        req.evaluator_config,
        req.evaluator_cli,
        req.evaluator_model,
        with_evaluator.then_some(agent_config.cli.as_str()),
        agent_config.model.as_deref(),
    )?;

    let config = HiveLaunchConfig {
        retirement_settings: req.retirement_settings,
        project_path: req.project_path,
        name: req.name,
        color: req.color,
        queen_config: agent_config,
        planner_config: None,
        workers: vec![],
        execution_policy: crate::domain::HiveExecutionPolicy {
            launch_kind: crate::domain::HiveLaunchKind::Solo,
            ..crate::domain::HiveExecutionPolicy::default()
        },
        prompt: req.task_description.filter(|t| !t.trim().is_empty()),
        with_planning: false,
        with_evaluator,
        evaluator_config,
        qa_workers: None,
        smoke_test: false,
        agent_transports: req.agent_transports,
        work_graph_archetype: None,
        work_graph_parameters: Default::default(),
    };

    let output = dispatch_session_action(
        &state,
        "session.launch_solo",
        serde_json::to_value(config)
            .map_err(|e| ApiError::internal(format!("Failed to serialize launch config: {}", e)))?,
    )
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(launch_response_from_action_output(
            &output,
            "Solo session launched",
        )?),
    ))
}

/// POST /api/sessions/fusion - Launch a new Fusion session
pub async fn launch_fusion(
    State(state): State<Arc<AppState>>,
    Json(req): Json<LaunchFusionRequest>,
) -> Result<(StatusCode, Json<LaunchResponse>), ApiError> {
    let default_cli = req.default_cli.unwrap_or_else(|| "claude".to_string());
    validate_cli(&default_cli)?;

    let judge_cli = req.judge_cli.unwrap_or_else(|| default_cli.clone());
    validate_cli(&judge_cli)?;

    let variants = req
        .variants
        .into_iter()
        .map(|v| {
            let cli = v.cli.unwrap_or_else(|| default_cli.clone());
            validate_cli(&cli)?;
            Ok(FusionVariantConfig {
                name: v.name,
                cli,
                model: v.model,
                flags: v.flags.unwrap_or_default(),
            })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;

    let judge_config = AgentConfig {
        cli: judge_cli,
        model: req.judge_model.or(req.default_model.clone()),
        flags: vec![],
        label: Some("Fusion Judge".to_string()),
        name: None,
        description: None,
        role: None,
        initial_prompt: None,
    };

    let config = FusionLaunchConfig {
        project_path: req.project_path,
        name: req.name,
        color: req.color,
        variants,
        task_description: req.task_description,
        judge_config,
        queen_config: None,
        with_planning: req.with_planning.unwrap_or(false),
        default_cli,
        default_model: req.default_model,
    };

    let output = dispatch_session_action(
        &state,
        "session.launch_fusion",
        serde_json::to_value(config)
            .map_err(|e| ApiError::internal(format!("Failed to serialize launch config: {}", e)))?,
    )
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(launch_response_from_action_output(
            &output,
            "Fusion session launched",
        )?),
    ))
}

/// POST /api/sessions/debate - Launch a new Debate session
pub async fn launch_debate(
    State(state): State<Arc<AppState>>,
    Json(req): Json<LaunchDebateRequest>,
) -> Result<(StatusCode, Json<LaunchResponse>), ApiError> {
    let default_cli = req.default_cli.unwrap_or_else(|| "claude".to_string());
    validate_cli(&default_cli)?;

    let judge_cli = req.judge_cli.unwrap_or_else(|| default_cli.clone());
    validate_cli(&judge_cli)?;

    let rounds = req.rounds.unwrap_or(3);
    if rounds == 0 {
        return Err(ApiError::bad_request("rounds must be greater than zero"));
    }

    let debaters = req
        .debaters
        .into_iter()
        .map(|d| {
            let cli = d.cli.unwrap_or_else(|| default_cli.clone());
            validate_cli(&cli)?;
            Ok(DebateDebaterConfig {
                name: d.name,
                stance: d.stance,
                cli,
                model: d.model,
                flags: d.flags.unwrap_or_default(),
            })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;

    let judge_config = AgentConfig {
        cli: judge_cli,
        model: req.judge_model.or(req.default_model.clone()),
        flags: vec![],
        label: Some("Debate Judge".to_string()),
        name: None,
        description: None,
        role: None,
        initial_prompt: None,
    };

    let config = DebateLaunchConfig {
        project_path: req.project_path,
        name: req.name,
        color: req.color,
        debaters,
        topic: req.topic,
        rounds,
        judge_config,
        queen_config: None,
        with_planning: req.with_planning.unwrap_or(false),
        default_cli,
        default_model: req.default_model,
    };

    let output = dispatch_session_action(
        &state,
        "session.launch_debate",
        serde_json::to_value(config)
            .map_err(|e| ApiError::internal(format!("Failed to serialize launch config: {}", e)))?,
    )
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(launch_response_from_action_output(
            &output,
            "Debate session launched",
        )?),
    ))
}

/// PATCH /api/sessions/{id} - Update session metadata
pub async fn update_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<UpdateSessionRequest>,
) -> Result<Json<SessionInfo>, ApiError> {
    let mut payload = serde_json::Map::new();
    payload.insert("id".to_string(), Value::String(id));
    if let Some(name) = req.name {
        payload.insert(
            "name".to_string(),
            serde_json::to_value(name).map_err(|e| {
                ApiError::internal(format!("Failed to serialize name update: {}", e))
            })?,
        );
    }
    if let Some(color) = req.color {
        payload.insert(
            "color".to_string(),
            serde_json::to_value(color).map_err(|e| {
                ApiError::internal(format!("Failed to serialize color update: {}", e))
            })?,
        );
    }

    let output = dispatch_session_action(
        &state,
        "session.update_metadata_info",
        Value::Object(payload),
    )
    .await?;
    Ok(Json(decode_action_output(
        "session.update_metadata_info",
        output,
    )?))
}

/// POST /api/sessions/{id}/fusion/select-winner - Select and squash-merge winner
pub async fn select_fusion_winner(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<SelectFusionWinnerRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    validate_session_id(&id)?;
    if req.variant.trim().is_empty() {
        return Err(ApiError::bad_request("variant cannot be empty"));
    }
    crate::http::handlers::tripwire::guard_external_stop(&state, &id)
        .map_err(|error| ApiError::new(StatusCode::CONFLICT, error))?;

    let controller = state.session_controller.write();
    controller
        .select_fusion_winner(&id, &req.variant)
        .map_err(ApiError::internal)?;

    Ok(Json(serde_json::json!({
        "session_id": id,
        "message": format!("Selected '{}' as fusion winner", req.variant)
    })))
}

/// GET /api/sessions/{id}/fusion/status - Get fusion variant statuses
pub async fn get_fusion_status(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<FusionStatusResponse>, ApiError> {
    validate_session_id(&id)?;

    let controller = state.session_controller.read();
    if controller.get_session(&id).is_none() {
        return Err(ApiError::not_found(format!("Session {} not found", id)));
    }

    let variants = controller
        .get_fusion_variant_statuses(&id)
        .map_err(ApiError::internal)?;
    let state_str = controller
        .get_session(&id)
        .map(|s| format!("{:?}", s.state))
        .unwrap_or_else(|| "Unknown".to_string());

    Ok(Json(FusionStatusResponse {
        session_id: id,
        state: state_str,
        variants,
    }))
}

/// GET /api/sessions/{id}/fusion/evaluation - Get judge report
pub async fn get_fusion_evaluation(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<FusionEvaluationResponse>, ApiError> {
    validate_session_id(&id)?;

    let controller = state.session_controller.read();
    if controller.get_session(&id).is_none() {
        return Err(ApiError::not_found(format!("Session {} not found", id)));
    }

    let (report_path, report) = controller
        .get_fusion_evaluation(&id)
        .map_err(ApiError::internal)?;
    let state_str = controller
        .get_session(&id)
        .map(|s| format!("{:?}", s.state))
        .unwrap_or_else(|| "Unknown".to_string());

    Ok(Json(FusionEvaluationResponse {
        session_id: id,
        state: state_str,
        report_path,
        report,
    }))
}

/// GET /api/sessions/{id}/debate/status - Get debate debater statuses
pub async fn get_debate_status(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<DebateStatusResponse>, ApiError> {
    validate_session_id(&id)?;

    let controller = state.session_controller.read();
    if controller.get_session(&id).is_none() {
        return Err(ApiError::not_found(format!("Session {} not found", id)));
    }

    let debaters = controller
        .get_debate_debater_statuses(&id)
        .map_err(ApiError::internal)?;
    let state_str = controller
        .get_session(&id)
        .map(|s| format!("{:?}", s.state))
        .unwrap_or_else(|| "Unknown".to_string());

    Ok(Json(DebateStatusResponse {
        session_id: id,
        state: state_str,
        debaters,
    }))
}

/// GET /api/sessions/{id}/debate/evaluation - Get debate judge verdict
pub async fn get_debate_evaluation(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<DebateEvaluationResponse>, ApiError> {
    validate_session_id(&id)?;

    let controller = state.session_controller.read();
    if controller.get_session(&id).is_none() {
        return Err(ApiError::not_found(format!("Session {} not found", id)));
    }

    let (report_path, report) = controller
        .get_debate_evaluation(&id)
        .map_err(ApiError::internal)?;
    let state_str = controller
        .get_session(&id)
        .map(|s| format!("{:?}", s.state))
        .unwrap_or_else(|| "Unknown".to_string());

    Ok(Json(DebateEvaluationResponse {
        session_id: id,
        state: state_str,
        report_path,
        report,
    }))
}

/// POST /api/sessions/{id}/stop - Stop a session
pub async fn stop_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let output =
        dispatch_session_action(&state, "session.stop", serde_json::json!({ "id": id })).await?;
    Ok(Json(output))
}

/// POST /api/sessions/{id}/close - Close a session
pub async fn close_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let output =
        dispatch_session_action(&state, "session.close", serde_json::json!({ "id": id })).await?;
    Ok(Json(output))
}

/// POST /api/sessions/{id}/continue - Leave the planning phase and spawn the Queen
///
/// The HTTP twin of the app's Continue button: both dispatch
/// `session.continue_after_planning` (#371). An operator/orchestrator action, so
/// it is deliberately absent from the Queen and worker tool docs.
pub async fn continue_after_planning(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    validate_session_id(&id)?;
    let ctx = ActionContext::new(Caller::Http, Arc::clone(&state));
    let output = dispatch_continue_after_planning(state.registry(), &ctx, &id).await?;
    Ok(Json(output))
}

/// POST /api/sessions/{id}/plan-ready - Validate the plan graph (Planning -> PlanReady)
/// without spawning the Queen
pub async fn mark_plan_ready(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    validate_session_id(&id)?;
    let ctx = ActionContext::new(Caller::Http, Arc::clone(&state));
    let output = dispatch_mark_plan_ready(state.registry(), &ctx, &id).await?;
    Ok(Json(output))
}

/// POST /api/sessions/{id}/complete - Mark a session as completed.
pub async fn complete_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse;
    validate_session_id(&id)?;
    crate::http::handlers::tripwire::guard_external_stop(&state, &id)
        .map_err(|error| ApiError::new(StatusCode::CONFLICT, error))?;

    {
        let controller = state.session_controller.read();
        if !controller.get_session(&id).is_some_and(|session| {
            matches!(session.session_type, crate::session::SessionType::Hive { .. })
        }) {
            controller.mark_session_completed(&id).map_err(map_completion_error)?;
            return Ok(Json(serde_json::json!({
                "message": format!("Session {} marked completed", id),
                "completion_pending": false,
            })).into_response());
        }
        controller.can_complete_session(&id).map_err(map_completion_error)?;
    }

    // The caller may be running inside a seat we need to stop. Start teardown
    // only once the finite response is being written, with time to flush it.
    let reply = serde_json::json!({
        "message": format!("Session {} completion accepted", id),
        "completion_pending": true,
    }).to_string();
    let stream = futures::stream::once(async move {
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let log_state = Arc::clone(&state);
            let log_id = id.clone();
            let result = tokio::task::spawn_blocking(move || finish_hive_completion(&state, &id)).await;
            if let Err(error) = result {
                report_hive_completion_failure(&log_state, &log_id, &error.to_string());
            }
        });
        Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(reply))
    });
    Ok((
        StatusCode::ACCEPTED,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        axum::body::Body::from_stream(stream),
    ).into_response())
}

fn finish_hive_completion(state: &AppState, id: &str) {
    let result = crate::http::handlers::tripwire::guard_external_stop(state, id).and_then(|()| {
        state.session_controller.read().mark_session_completed(id).map_err(|error| map_completion_error(error).message)
    });
    if let Err(error) = result {
        report_hive_completion_failure(state, id, &error);
    }
}

fn report_hive_completion_failure(state: &AppState, id: &str, error: &str) {
    use crate::tauri_shim::Emitter;
    let message = format!("Completion could not finish. Retry after resolving the error. {error}");
    tracing::warn!(session_id = %id, %error, "Deferred Hive completion failed");
    let note = crate::coordination::CoordinationMessage::new(
        "SESSION-COMPLETION",
        "OPERATOR",
        &message,
        crate::coordination::MessageType::Error,
    );
    if let Err(error) = state.storage.append_coordination_log(id, &note) {
        tracing::warn!(session_id = %id, %error, "Could not save the completion failure note");
    }
    if let Some(handle) = &state.app_handle {
        let _ = handle.emit("session-completion-failed", serde_json::json!({
            "session_id": id,
            "message": message,
        }));
    }
}

/// Response body for the run-journal endpoint.
#[derive(Debug, Serialize)]
pub struct RunJournalResponse {
    pub journal: Vec<crate::domain::run_journal::RunJournalEntry>,
    pub ledger: Vec<crate::domain::run_journal::LedgerEntry>,
}

/// GET /api/sessions/{id}/run-journal — the per-step journal + side-effect ledger for a
/// run (#125). Read-only; backed by the shared SQLite DB via `RunJournalStore`. The
/// synchronous rusqlite calls run inside `spawn_blocking` so the connection mutex is
/// never held across an `.await`.
pub async fn get_run_journal(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<RunJournalResponse>, ApiError> {
    validate_session_id(&id)?;

    let store = crate::storage::RunJournalStore::new(Arc::clone(&state.app_state_db));
    let response = tokio::task::spawn_blocking(
        move || -> Result<RunJournalResponse, crate::storage::StorageError> {
            // Defensive: ensure the journal/ledger tables exist (idempotent CREATE TABLE IF NOT
            // EXISTS). Production creates them at startup, but a fresh/in-memory DB (e.g. tests)
            // may not have run that path, in which case read_journal would hit "no such table".
            store.ensure_schema()?;
            let journal = store.read_journal(&id)?;
            let ledger = store.read_ledger(&id)?;
            Ok(RunJournalResponse { journal, ledger })
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("Task join error: {e}")))?
    .map_err(|e| ApiError::internal(format!("Failed to read run journal: {e}")))?;

    Ok(Json(response))
}

#[cfg(test)]
mod hive_default_lineup_tests {
    use super::*;

    #[test]
    fn http_hive_defaults_apply_only_without_a_caller_override() {
        let (queen, planner) = hive_queen_and_planner(false, "claude", Some("opus".into()));
        assert_eq!(queen.model.as_deref(), Some("opus"));
        assert_eq!(queen.flags, ["--settings", r#"{"effortLevel":"medium"}"#]);
        let planner = planner.expect("default launch gets its own planner");
        assert_eq!(planner.model.as_deref(), Some("fable"));
        assert_eq!(planner.flags, ["--settings", r#"{"effortLevel":"low"}"#]);

        let (queen, planner) = hive_queen_and_planner(true, "codex", Some("gpt-6.2-sol".into()));
        assert_eq!((queen.cli.as_str(), queen.model.as_deref()), ("codex", Some("gpt-6.2-sol")));
        assert!(queen.flags.is_empty());
        assert!(planner.is_none(), "an overriding caller's planner follows its Queen");
    }
}

#[cfg(test)]
mod tier_policy_launch_tests {
    use super::*;
    use crate::domain::TierPolicy;

    #[test]
    fn tier_policy_ceiling_range_is_enforced_at_launch_boundary() {
        for bad in [0u8, 101u8] {
            let policy = TierPolicy {
                ceiling_percent: bad,
                ..TierPolicy::default()
            };
            assert!(
                validate_tier_policy(&policy).is_err(),
                "ceiling_percent {bad} must be rejected"
            );
        }

        for good in [1u8, 34u8, 100u8] {
            let policy = TierPolicy {
                ceiling_percent: good,
                ..TierPolicy::default()
            };
            assert!(
                validate_tier_policy(&policy).is_ok(),
                "ceiling_percent {good} must be accepted"
            );
        }
    }

    #[test]
    fn launch_snapshot_persists_each_roster_provider_and_does_not_re_resolve() {
        let project = tempfile::tempdir().expect("temp project");

        // A claude queen with codex principals must freeze BOTH providers.
        let policy = prepare_hive_execution_policy(
            crate::domain::HiveExecutionPolicy::default(),
            ["claude", "codex", "codex"],
            project.path(),
            None,
        )
        .unwrap_or_else(|_| panic!("default policy is valid"));

        let snapshot = policy.tier_policy.ladder.clone();
        assert_eq!(
            snapshot.keys().cloned().collect::<Vec<_>>(),
            vec!["claude".to_string(), "codex".to_string()],
            "one frozen ladder per distinct roster provider"
        );

        // Edit the project override AFTER launch.
        let override_dir = project.path().join(".ai-docs/tiers");
        std::fs::create_dir_all(&override_dir).expect("override dir");
        std::fs::write(
            override_dir.join("ladder.md"),
            "---\n{\"tier_ladder\":{\"codex\":{\"low\":\"codex-gpt-5-6-sol-medium\"}}}\n---\n",
        )
        .expect("write override");

        // The already-captured snapshot must not change...
        assert_eq!(
            policy.tier_policy.ladder, snapshot,
            "a launched session never re-resolves its frozen ladder"
        );

        // ...and the override must genuinely have been capable of changing it,
        // so this assertion cannot pass vacuously.
        let fresh = snapshot_tier_ladders(["claude", "codex"], project.path(), None);
        assert_ne!(
            fresh["codex"], snapshot["codex"],
            "the post-launch override would have changed a fresh resolve"
        );
    }
}

#[cfg(test)]
mod qa_timeout_launch_tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[tokio::test]
    async fn create_session_qa_timeout_round_trips_custom_and_omitted_default() {
        for (requested, expected) in [(None, 300u64), (Some(720u64), 720u64)] {
            let project = tempfile::tempdir().unwrap();
            for args in [
                vec!["init", "-q"],
                vec!["-c", "user.email=hive@example.com", "-c", "user.name=Hive Test", "commit", "--allow-empty", "-q", "-m", "launch fixture"],
            ] {
                let output = std::process::Command::new("git").args(&args).current_dir(project.path()).output().unwrap();
                assert!(output.status.success(), "git fixture {args:?}: {}", String::from_utf8_lossy(&output.stderr));
            }
            let storage_root = tempfile::tempdir().unwrap();
            let (app, controller, storage) = crate::http::tests::setup_test_app_with_controller_at(storage_root.path().to_path_buf()).await;
            let mut body = serde_json::json!({
                "project_path": project.path().to_string_lossy(), "mode": "hive",
                "objective": "QA setting launch fixture", "worker_count": 1,
                "with_evaluator": false, "smoke_test": true,
            });
            if let Some(timeout) = requested {
                body["qa_timeout_secs"] = serde_json::json!(timeout);
            }
            let response = app.oneshot(Request::builder().method("POST").uri("/api/sessions")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string())).unwrap()).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert_eq!(status, StatusCode::CREATED, "launch must execute setting assertions: {}", String::from_utf8_lossy(&bytes));
            let projection: Value = serde_json::from_slice(&bytes).unwrap();
            let id = projection["session_id"].as_str().unwrap();
            assert_eq!(projection["qa_timeout_secs"], expected);
            assert_eq!(controller.read().get_session(id).unwrap().qa_timeout_secs, expected);
            assert_eq!(storage.load_session(id).unwrap().qa_timeout_secs, expected);
        }
    }

    #[test]
    fn optional_qa_timeout_request_accepts_null_and_rejects_non_integer() {
        let base = serde_json::json!({"project_path":"project", "mode":"hive", "qa_timeout_secs":null});
        assert!(serde_json::from_value::<CreateSessionRequest>(base.clone()).unwrap().qa_timeout_secs.is_none());
        for bad in [serde_json::json!(-1), serde_json::json!(1.5), serde_json::json!("720")] {
            let mut body = base.clone();
            body["qa_timeout_secs"] = bad;
            assert!(serde_json::from_value::<CreateSessionRequest>(body).is_err());
        }
    }

    async fn assert_qa_timeout_persistence_launch(mode: &str, requested: Option<u64>) {
        let project = tempfile::tempdir().unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["-c", "user.email=hive@example.com", "-c", "user.name=Hive Test", "commit", "--allow-empty", "-q", "-m", "QA persistence fixture"],
        ] {
            let output = std::process::Command::new("git").args(&args).current_dir(project.path()).output().unwrap();
            assert!(output.status.success(), "git fixture {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        }
        let storage_root = tempfile::tempdir().unwrap();
        let (app, controller, storage) = crate::http::tests::setup_test_app_with_controller_at(storage_root.path().to_path_buf()).await;
        controller.read().test_fail_qa_timeout_persistence();
        let mut body = serde_json::json!({
            "project_path": project.path().to_string_lossy(), "mode": mode,
            "objective": "QA persistence launch fixture", "worker_count": 1,
            "with_evaluator": false, "smoke_test": true,
            "variants": [{"name": "candidate"}],
            "debaters": [{"name": "affirmative", "stance": "Support the proposal"}],
            "rounds": 1,
        });
        if let Some(timeout) = requested {
            body["qa_timeout_secs"] = serde_json::json!(timeout);
        }
        let response = app.oneshot(Request::builder().method("POST").uri("/api/sessions")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())).unwrap()).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let attempts = controller.read().test_take_qa_timeout_save_attempts();
        assert_eq!(status, StatusCode::CREATED,
            "{mode}: a launched session must remain reported after an optional save failure: {}",
            String::from_utf8_lossy(&bytes));
        let projection: Value = serde_json::from_slice(&bytes).unwrap();
        let id = projection["session_id"].as_str().expect("launch must return its session id");
        assert!(!id.is_empty());
        assert_eq!(projection["message"], "Session created");
        assert_eq!(controller.read().list_sessions().len(), 1, "every launched session must be reported");
        let expected = requested.unwrap_or(300);
        assert_eq!(projection["qa_timeout_secs"], expected);
        assert_eq!(controller.read().get_session(id).unwrap().qa_timeout_secs, expected,
            "the running session must retain the requested inactivity window");
        assert_eq!(storage.load_session(id).unwrap().qa_timeout_secs, 300,
            "the seam must fail only the optional save, after successful launch persistence");
        assert_eq!(attempts, usize::from(requested.is_some()), "omitted settings must skip the setter/save entirely");
        if requested.is_some() {
            let warnings = projection["warnings"].as_array().expect("persistence failure must be visible");
            assert_eq!(warnings.len(), 1);
            let warning = warnings[0].as_str().unwrap();
            assert!(warning.contains("persist") && warning.contains("QA timeout"), "{warning}");
            assert!(!String::from_utf8_lossy(&bytes).contains("private-storage-detail"),
                "storage error details must not be returned to callers");
        } else {
            assert!(projection.get("warnings").is_none(), "omitted setting must produce no persistence warning");
        }
    }

    #[tokio::test]
    async fn qa_launch_persistence_omitted_hive_skips_save() {
        assert_qa_timeout_persistence_launch("hive", None).await;
    }

    #[tokio::test]
    async fn qa_launch_persistence_omitted_fusion_skips_save() {
        assert_qa_timeout_persistence_launch("fusion", None).await;
    }

    #[tokio::test]
    async fn qa_launch_persistence_omitted_debate_skips_save() {
        assert_qa_timeout_persistence_launch("debate", None).await;
    }

    #[tokio::test]
    async fn qa_launch_persistence_failure_hive_returns_created_with_warning() {
        assert_qa_timeout_persistence_launch("hive", Some(720)).await;
    }

    #[tokio::test]
    async fn qa_launch_persistence_failure_fusion_returns_created_with_warning() {
        assert_qa_timeout_persistence_launch("fusion", Some(720)).await;
    }

    #[tokio::test]
    async fn qa_launch_persistence_failure_debate_returns_created_with_warning() {
        assert_qa_timeout_persistence_launch("debate", Some(720)).await;
    }
}

#[cfg(test)]
mod model_preferences_http_tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    const FIXTURE_PREFERENCES_JSON: &str = r#"{
  "schema_version": 1,
  "updated": "2026-11-28",
  "roles": {
    "master_planner": {
      "prefer": [
        { "cli": "claude", "model": "opus", "effort": "high" }
      ]
    },
    "queen": {
      "prefer": [
        { "cli": "claude", "model": "opus", "effort": "high" }
      ]
    },
    "principal_design": {
      "prefer": [
        { "cli": "antigravity", "model": "gemini-4-neon-high", "effort": "high", "when": "Default design" },
        { "cli": "antigravity", "model": "gemini-4-carbon-high", "effort": "high", "when": "Second seat" },
        { "cli": "codex", "model": "gpt-6.2-sol", "effort": "high", "when": "Vendor diversity" }
      ]
    },
    "principal_mechanical_or_large": {
      "prefer": [
        { "cli": "antigravity", "model": "gemini-pro-orchestrator", "effort": "high", "orchestrator": { "planner": "gemini-4-carbon-high", "executor": "gemini-4-hydrogen-high" } },
        { "cli": "codex", "model": "gpt-6.2-sol", "effort": "medium" }
      ]
    }
  },
  "never": ["gpt-6-astra", "gpt-6.2-astra"]
}"#;

    fn init_git_project() -> tempfile::TempDir {
        let project = tempfile::tempdir().unwrap();
        for args in [
            vec!["init", "-q"],
            vec![
                "-c",
                "user.email=hive@example.com",
                "-c",
                "user.name=Hive Test",
                "commit",
                "--allow-empty",
                "-q",
                "-m",
                "model preferences test fixture",
            ],
        ] {
            let output = std::process::Command::new("git")
                .args(&args)
                .current_dir(project.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git fixture {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        project
    }

    fn create_hive_request(body: Value) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/api/sessions")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn review_round_one_generated_model_override_requires_principal_cli() {
        let project = init_git_project();
        let storage_root = tempfile::tempdir().unwrap();
        let pref_path = storage_root.path().join("test-preferences.json");
        std::fs::write(&pref_path, FIXTURE_PREFERENCES_JSON).unwrap();
        let (app, controller, _) =
            crate::http::tests::setup_test_app_with_controller_at(storage_root.path().to_path_buf())
                .await;
        controller.read().set_model_preferences_path_override(Some(pref_path));
        let mut body = serde_json::json!({
            "project_path": project.path(), "mode": "hive", "principal_model": "gpt-6.2-sol",
            "worker_count": 1, "with_evaluator": false, "smoke_test": true,
        });
        let response = app.clone().oneshot(create_hive_request(body.clone())).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains("principal_cli"));
        assert!(controller.read().list_sessions().is_empty());

        body["principal_cli"] = serde_json::json!("codex");
        let response = app.oneshot(create_hive_request(body)).await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let sessions = controller.read().list_sessions();
        assert_eq!(sessions[0].default_principal_cli.as_deref(), Some("codex"));
        assert_eq!(sessions[0].default_principal_model.as_deref(), Some("gpt-6.2-sol"));
    }

    #[tokio::test]
    async fn review_round_one_capture_is_shared_by_live_and_planning_launches() {
        for planning in [false, true] {
            let project = init_git_project();
            let storage_root = tempfile::tempdir().unwrap();
            let pref_path = storage_root.path().join("test-preferences.json");
            std::fs::write(&pref_path, FIXTURE_PREFERENCES_JSON).unwrap();
            let (app, controller, storage) = crate::http::tests::setup_test_app_with_controller_at(
                storage_root.path().to_path_buf(),
            ).await;
            controller.read().set_model_preferences_path_override(Some(pref_path.clone()));
            let expected = controller.read().resolve_live_model_preferences();
            let changed = FIXTURE_PREFERENCES_JSON.replace("gemini-4-neon-high", "gemini-4-argon-high");
            let project_path = project.path().to_str().unwrap();
            crate::session::SessionController::test_sync_hook(
                project_path, "http-preferences-captured",
                Some(Box::new(move || std::fs::write(pref_path, changed).unwrap())),
            );
            let response = app.clone().oneshot(create_hive_request(serde_json::json!({
                "project_path": project_path, "mode": "hive", "with_planning": planning,
                "worker_count": 1, "with_evaluator": false, "smoke_test": true,
            }))).await.unwrap();
            assert_eq!(response.status(), StatusCode::CREATED);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let created: Value = serde_json::from_slice(&bytes).unwrap();
            let id = created["session_id"].as_str().unwrap();
            let session = controller.read().get_session(id).unwrap();
            assert_eq!(session.default_principal_model.as_deref(), Some("gemini-4-neon-high"));
            let slots = controller.read().get_session_principal_slots(id).unwrap();
            assert_eq!(slots[0].model.as_deref(), Some("gemini-4-neon-high"));
            let saved = storage.load_model_preferences_snapshot(id).unwrap().unwrap();
            assert_eq!(saved.source.content_sha256, expected.source.content_sha256);
            let session_dir = project.path().join(".hive-manager").join(id);
            if planning {
                std::fs::write(session_dir.join("plan.md"), "# Plan\n").unwrap();
                controller.read().continue_after_planning(id).unwrap();
            }
            for file in ["prompts/queen-prompt.md", "tools/spawn-worker.md"] {
                let docs = std::fs::read_to_string(session_dir.join(file))
                    .unwrap_or_else(|error| panic!("{file}: {error}"));
                assert!(docs.contains("gemini-4-neon-high"), "{file}");
                assert!(!docs.contains("gemini-4-argon-high"), "{file}");
            }
            let expected = serde_json::to_value(saved).unwrap();
            for uri in [format!("/api/sessions/{id}"), format!("/api/model-preferences?session_id={id}")] {
                let response = app.clone().oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
                let json: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(json.get("model_preferences_snapshot").unwrap_or(&json), &expected);
            }
        }
    }

    #[tokio::test]
    async fn review_round_one_slot_backfill_failure_keeps_planning_session_intact() {
        let project = init_git_project();
        let storage_root = tempfile::tempdir().unwrap();
        let pref_path = storage_root.path().join("test-preferences.json");
        std::fs::write(&pref_path, FIXTURE_PREFERENCES_JSON).unwrap();
        let (app, controller, storage) = crate::http::tests::setup_test_app_with_controller_at(
            storage_root.path().to_path_buf(),
        ).await;
        controller.read().set_model_preferences_path_override(Some(pref_path));
        let response = app.oneshot(create_hive_request(serde_json::json!({
            "project_path": project.path(), "mode": "hive", "with_planning": true,
            "with_evaluator": false, "smoke_test": true,
            "workers": [
                {"cli": "antigravity", "model": "gemini-4-neon-high"},
                {"cli": "codex", "model": "gpt-6.2-sol", "flags": ["-c", "model_reasoning_effort=\"high\""]},
            ],
        }))).await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let session = controller.read().list_sessions().pop().unwrap();
        let id = &session.id;
        std::fs::write(project.path().join(".hive-manager").join(id).join("plan.md"), "# Plan\n").unwrap();
        let slots_path = storage.session_dir(id).join("principal-slots.json");
        std::fs::remove_file(&slots_path).unwrap();
        std::fs::create_dir(&slots_path).unwrap();
        let (_, cold, _) = crate::http::tests::setup_test_app_with_controller_at(
            storage_root.path().to_path_buf(),
        ).await;
        cold.read().insert_test_session(session.clone());

        let err = cold.read().continue_after_planning(id).unwrap_err();
        assert!(err.contains("principal slots"), "{err}");
        let after = cold.read().get_session(id).unwrap();
        assert_eq!(after.state, session.state);
        assert_eq!(after.agents.iter().map(|agent| &agent.id).collect::<Vec<_>>(),
            session.agents.iter().map(|agent| &agent.id).collect::<Vec<_>>());
        assert!(cold.read().get_session_principal_slots(id).is_err());

        std::fs::remove_dir(slots_path).unwrap();
        cold.read().continue_after_planning(id).unwrap();
        let (_, restored, _) = crate::http::tests::setup_test_app_with_controller_at(
            storage_root.path().to_path_buf(),
        ).await;
        let slots = restored.read().get_session_principal_slots(id).unwrap();
        assert_eq!(slots[1].cli, "codex");
        assert_eq!(slots[1].model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(slots[1].flags, ["-c", "model_reasoning_effort=\"high\""]);
    }

    #[tokio::test]
    async fn review_round_one_peer_writers_preserve_frozen_tool_docs() {
        let project = init_git_project();
        let storage_root = tempfile::tempdir().unwrap();
        let pref_path = storage_root.path().join("test-preferences.json");
        std::fs::write(&pref_path, FIXTURE_PREFERENCES_JSON).unwrap();
        let (app, controller, storage) = crate::http::tests::setup_test_app_with_controller_at(
            storage_root.path().to_path_buf(),
        ).await;
        controller.read().set_model_preferences_path_override(Some(pref_path));
        let response = app.oneshot(create_hive_request(serde_json::json!({
            "project_path": project.path(), "mode": "hive", "with_evaluator": false,
            "worker_count": 1, "smoke_test": true,
        }))).await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let session = controller.read().list_sessions().pop().unwrap();
        let id = &session.id;
        let path = project.path().join(".hive-manager").join(id).join("tools/spawn-worker.md");
        let expected = std::fs::read_to_string(&path).unwrap();
        assert!(expected.contains("gemini-4-neon-high") && expected.contains("gemini-pro-orchestrator"));
        let controller = controller.read();
        controller.launch_evaluator(id, AgentConfig::default(), true).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        controller.launch_prince(id, AgentConfig::default(), true).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        controller.add_planner(id, AgentConfig::default(), "Design".into(), Vec::new()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        drop(controller);

        let (_, cold, _) = crate::http::tests::setup_test_app_with_controller_at(
            storage_root.path().to_path_buf(),
        ).await;
        cold.read().insert_test_session(session.clone());
        std::fs::write(storage.session_dir(id).join("model-preferences.json"), b"{ corrupt").unwrap();
        let cold = cold.read();
        for result in [
            cold.launch_evaluator(id, AgentConfig::default(), true),
            cold.launch_prince(id, AgentConfig::default(), true),
            cold.add_planner(id, AgentConfig::default(), "Design".into(), Vec::new()),
        ] {
            assert!(result.unwrap_err().contains("frozen model preferences"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        }
        let unchanged = cold.get_session(id).unwrap();
        assert_eq!(unchanged.state, session.state);
        assert_eq!(unchanged.agents.len(), session.agents.len());
    }

    #[tokio::test]
    async fn create_session_without_principal_cli_uses_fixture_snapshot_and_exposes_it() {
        let project = init_git_project();
        let storage_root = tempfile::tempdir().unwrap();
        let pref_dir = tempfile::tempdir().unwrap();
        let pref_path = pref_dir.path().join("model-preferences.json");
        std::fs::write(&pref_path, FIXTURE_PREFERENCES_JSON).unwrap();

        let (app, controller, _storage) =
            crate::http::tests::setup_test_app_with_controller_at(storage_root.path().to_path_buf())
                .await;
        controller
            .read()
            .set_model_preferences_path_override(Some(pref_path.clone()));

        // Preview endpoint returns live resolved payload with snapshotAt = null.
        let preview_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/model-preferences")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(preview_resp.status(), StatusCode::OK);
        let preview_bytes = axum::body::to_bytes(preview_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let preview: Value = serde_json::from_slice(&preview_bytes).unwrap();
        assert_eq!(preview["source"]["kind"], "file");
        assert!(preview["snapshotAt"].is_null());
        assert_eq!(preview["sessionPrincipal"]["cli"], "antigravity");
        assert_eq!(preview["sessionPrincipal"]["model"], "gemini-4-neon-high");
        assert_eq!(preview["defaultLineup"][1]["model"], "gemini-pro-orchestrator");

        // POST /api/sessions without principal_cli picks principal from the fixture file (R4).
        let body = serde_json::json!({
            "project_path": project.path().to_string_lossy(),
            "mode": "hive",
            "objective": "Verify R4 default principal from fixture",
            "worker_count": 1,
            "with_evaluator": false,
            "smoke_test": true,
        });
        let create_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/sessions")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_resp.status(), StatusCode::CREATED);
        let create_bytes = axum::body::to_bytes(create_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let created: Value = serde_json::from_slice(&create_bytes).unwrap();
        let session_id = created["session_id"].as_str().unwrap();

        let session = controller.read().get_session(session_id).unwrap();
        assert_eq!(
            session.default_principal_cli.as_deref(),
            Some("antigravity"),
            "POST /api/sessions without principal_cli must use fixture principal_design #1"
        );
        assert_eq!(
            session.default_principal_model.as_deref(),
            Some("gemini-4-neon-high")
        );

        // GET /api/sessions/{id} carries model_preferences_snapshot matching the T4 contract.
        let detail_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/sessions/{session_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(detail_resp.status(), StatusCode::OK);
        let detail_bytes = axum::body::to_bytes(detail_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let detail: Value = serde_json::from_slice(&detail_bytes).unwrap();
        assert_eq!(detail["model_preferences_snapshot"]["source"]["kind"], "file");
        assert!(detail["model_preferences_snapshot"]["snapshotAt"].is_string());
        assert_eq!(
            detail["model_preferences_snapshot"]["sessionPrincipal"]["cli"],
            "antigravity"
        );

        // GET /api/model-preferences?session_id={id} returns the frozen snapshot even after deleting the file.
        std::fs::remove_file(&pref_path).unwrap();
        let scoped_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/model-preferences?session_id={session_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(scoped_resp.status(), StatusCode::OK);
        let scoped_bytes = axum::body::to_bytes(scoped_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let scoped: Value = serde_json::from_slice(&scoped_bytes).unwrap();
        assert_eq!(scoped["source"]["kind"], "file");
        assert_eq!(scoped["sessionPrincipal"]["model"], "gemini-4-neon-high");

        // Unknown session_id returns 404.
        let missing_resp = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/model-preferences?session_id=nonexistent-session-id")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn review_round_one_corrupt_and_missing_frozen_preferences_have_distinct_statuses() {
        let storage_root = tempfile::tempdir().unwrap();
        let missing_dir = tempfile::tempdir().unwrap();
        let missing_path = missing_dir.path().join("absent-preferences.json");

        let (app, controller, storage) =
            crate::http::tests::setup_test_app_with_controller_at(storage_root.path().to_path_buf())
                .await;
        controller
            .read()
            .set_model_preferences_path_override(Some(missing_path));

        // Preview reports builtin + file_missing warning with 200 OK.
        let preview_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/model-preferences")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(preview_resp.status(), StatusCode::OK);
        let preview_bytes = axum::body::to_bytes(preview_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let preview: Value = serde_json::from_slice(&preview_bytes).unwrap();
        assert_eq!(preview["source"]["kind"], "builtin");
        assert_eq!(preview["warnings"][0]["code"], "file_missing");
        assert_eq!(preview["sessionPrincipal"]["cli"], "codex");

        // Simulate a pre-PR persisted session (session.json with no model-preferences.json sidecar).
        let legacy_id = "legacy-pre-pr-session";
        let persisted = crate::storage::PersistedSession {
            id: legacy_id.to_string(),
            name: Some("Pre-PR".to_string()),
            color: None,
            session_type: crate::storage::SessionTypeInfo::Hive { worker_count: 1 },
            project_path: storage_root.path().to_string_lossy().into_owned(),
            created_at: chrono::Utc::now(),
            last_activity_at: None,
            agents: Vec::new(),
            state: "Stopped".to_string(),
            default_cli: "claude".to_string(),
            default_model: Some("opus".to_string()),
            default_principal_cli: Some("codex".to_string()),
            default_principal_model: Some("gpt-6.2-sol".to_string()),
            default_principal_flags: Vec::new(),
            execution_policy: Default::default(),
            qa_workers: Vec::new(),
            max_qa_iterations: 3,
            qa_timeout_secs: 300,
            qa_inconclusive_at: None,
            auth_strategy: String::new(),
            worktree_path: None,
            worktree_branch: None,
            no_git: false,
        };
        storage.save_session(&persisted).unwrap();

        let sidecar = storage.session_dir(legacy_id).join("model-preferences.json");
        std::fs::write(&sidecar, b"{ corrupt snapshot").unwrap();
        for uri in [
            format!("/api/model-preferences?session_id={legacy_id}"),
            format!("/api/sessions/{legacy_id}"),
        ] {
            let response = app.clone().oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body = String::from_utf8_lossy(&bytes);
            assert!(body.contains("frozen model preferences"), "{body}");
            assert!(!body.contains(".json"), "{body}");
        }
        std::fs::remove_file(sidecar).unwrap();

        let legacy_prefs = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/model-preferences?session_id={legacy_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(legacy_prefs.status(), StatusCode::OK);
        let legacy_bytes = axum::body::to_bytes(legacy_prefs.into_body(), usize::MAX)
            .await
            .unwrap();
        let legacy_json: Value = serde_json::from_slice(&legacy_bytes).unwrap();
        assert_eq!(legacy_json["source"]["kind"], "builtin");
        assert!(legacy_json["snapshotAt"].is_null());

        let legacy_session = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/sessions/{legacy_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(legacy_session.status(), StatusCode::OK);
        let legacy_session_bytes = axum::body::to_bytes(legacy_session.into_body(), usize::MAX)
            .await
            .unwrap();
        let legacy_session_json: Value = serde_json::from_slice(&legacy_session_bytes).unwrap();
        assert_eq!(
            legacy_session_json["model_preferences_snapshot"]["source"]["kind"],
            "builtin"
        );
    }
}
