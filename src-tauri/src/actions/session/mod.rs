//! Session actions: thin wrappers over the existing [`SessionController`]
//! methods. The validators that were copy-pasted into both
//! `commands/session_commands.rs` and `http/handlers/sessions.rs` live here once,
//! on the input DTOs, and run via [`Action::validate_input`] before `run`.

use async_trait::async_trait;
use schemars::schema::RootSchema;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;

use crate::domain::{HiveLaunchKind, WorkspaceStrategy};
use crate::http::handlers::{validate_cli, validate_project_path};
use crate::session::{
    DebateLaunchConfig, FusionLaunchConfig, HiveLaunchConfig, PlanningPhaseError,
    ResearchLaunchConfig, Session, SessionState, SessionType, SwarmLaunchConfig,
};
use crate::storage::{PersistedSession, SessionTypeInfo};

use super::error::ActionError;
use super::registry::{Action, ActionRegistry};
use super::ActionContext;

const SESSION_COLOR_ALLOWLIST: &[&str] = &[
    "#7aa2f7", "#bb9af7", "#9ece6a", "#e0af68", "#7dcfff", "#f7768e", "#ff9e64", "#f7b1d1",
];

const QA_SPECIALIZATIONS: &[&str] = &["ui", "api", "a11y", "adversarial"];

fn validate_qa_specialization(specialization: &str) -> Result<(), ActionError> {
    if QA_SPECIALIZATIONS.contains(&specialization) {
        Ok(())
    } else {
        Err(ActionError::bad_request(format!(
            "Invalid QA specialization '{}'. Valid options: {}",
            specialization,
            QA_SPECIALIZATIONS.join(", ")
        )))
    }
}

/// Shared name validation (consolidated from the two former copies).
pub(crate) fn validate_session_name(name: Option<&str>) -> Result<(), ActionError> {
    let Some(name) = name else {
        return Ok(());
    };
    if name.trim().is_empty() {
        return Err(ActionError::bad_request(
            "Invalid session name: must not be empty or whitespace",
        ));
    }
    if name.chars().count() > 64 {
        return Err(ActionError::bad_request(
            "Invalid session name: must be 64 characters or fewer",
        ));
    }
    if name.contains("..") || name.contains('/') || name.contains('\\') {
        return Err(ActionError::bad_request(
            "Invalid session name: must not contain '..', '/', or '\\'",
        ));
    }
    Ok(())
}

/// Shared color validation (consolidated from the two former copies).
pub(crate) fn validate_session_color(color: Option<&str>) -> Result<(), ActionError> {
    let Some(color) = color else {
        return Ok(());
    };
    if !SESSION_COLOR_ALLOWLIST.contains(&color) && !is_valid_hex_session_color(color) {
        return Err(ActionError::bad_request(format!(
            "Invalid session color '{}'. Valid options: {} or any #RRGGBB hex color",
            color,
            SESSION_COLOR_ALLOWLIST.join(", ")
        )));
    }
    Ok(())
}

pub(crate) fn is_valid_hex_session_color(color: &str) -> bool {
    color.len() == 7
        && color.starts_with('#')
        && color.chars().skip(1).all(|c| c.is_ascii_hexdigit())
}

fn validate_managed_launch_cli(cli: &str) -> Result<(), ActionError> {
    validate_cli(cli)?;
    crate::adapters::validate_guard_cli(cli, crate::guard::launch_mode())
        .map_err(ActionError::bad_request)
}

/// Validate a `HiveLaunchConfig` (consolidated from session_commands.rs).
pub(crate) fn validate_hive_launch_config(config: &HiveLaunchConfig) -> Result<(), ActionError> {
    validate_project_path(&config.project_path)?;
    validate_session_name(config.name.as_deref())?;
    validate_session_color(config.color.as_deref())?;
    validate_managed_launch_cli(&config.queen_config.cli)?;
    if let Some(planner) = config.planner_config.as_ref().filter(|_| config.with_planning) {
        if planner.cli == "cursor" {
            validate_managed_launch_cli(&planner.cli)?;
        }
    }

    if config.execution_policy.workspace_strategy == WorkspaceStrategy::None {
        return Err(ActionError::bad_request(
            "Hive launches require a shared_cell or isolated_cell workspace strategy",
        ));
    }
    if config.execution_policy.launch_kind == HiveLaunchKind::Solo {
        if !config.workers.is_empty() {
            return Err(ActionError::bad_request(
                "Explicit Solo launches cannot include managed principals",
            ));
        }
        if config.with_planning {
            return Err(ActionError::bad_request(
                "Explicit Solo launches do not support the Master Planner phase",
            ));
        }
    }

    for worker in &config.workers {
        validate_managed_launch_cli(&worker.cli)?;
    }

    if let Some(evaluator_config) = &config.evaluator_config {
        if !evaluator_config.cli.trim().is_empty() {
            validate_managed_launch_cli(&evaluator_config.cli)?;
        }
    }

    if let Some(qa_workers) = &config.qa_workers {
        for qa_worker in qa_workers {
            validate_managed_launch_cli(&qa_worker.cli)?;
            validate_qa_specialization(&qa_worker.specialization)?;
        }
    }

    Ok(())
}

fn validate_debate_launch_config(config: &DebateLaunchConfig) -> Result<(), ActionError> {
    validate_project_path(&config.project_path)?;
    validate_session_name(config.name.as_deref())?;
    validate_session_color(config.color.as_deref())?;
    if config.topic.trim().is_empty() {
        return Err(ActionError::bad_request(
            "Debate launch requires a non-empty topic",
        ));
    }
    if config.debaters.is_empty() {
        return Err(ActionError::bad_request(
            "Debate launch requires at least one debater",
        ));
    }
    if config.rounds == 0 {
        return Err(ActionError::bad_request(
            "Debate launch requires at least one round",
        ));
    }
    validate_managed_launch_cli(&config.judge_config.cli)?;
    validate_managed_launch_cli(&config.default_cli)?;
    if let Some(queen_config) = &config.queen_config {
        validate_managed_launch_cli(&queen_config.cli)?;
    }
    for debater in &config.debaters {
        validate_managed_launch_cli(&debater.cli)?;
    }
    Ok(())
}

fn validate_research_launch_config(config: &ResearchLaunchConfig) -> Result<(), ActionError> {
    validate_project_path(&config.project_path)?;
    validate_session_name(config.name.as_deref())?;
    validate_session_color(config.color.as_deref())?;
    validate_managed_launch_cli(&config.queen_config.cli)?;

    if !(1..=6).contains(&config.workers.len()) {
        return Err(ActionError::bad_request(format!(
            "Research sessions require 1 to 6 researchers (got {}).",
            config.workers.len()
        )));
    }

    for worker in &config.workers {
        validate_managed_launch_cli(&worker.cli)?;
    }

    Ok(())
}

fn validate_swarm_launch_config(config: &SwarmLaunchConfig) -> Result<(), ActionError> {
    validate_project_path(&config.project_path)?;
    validate_session_name(config.name.as_deref())?;
    validate_session_color(config.color.as_deref())?;
    validate_managed_launch_cli(&config.default_cli)?;
    validate_managed_launch_cli(&config.queen_config.cli)?;
    validate_managed_launch_cli(&config.planner_config.cli)?;

    for worker in &config.workers_per_planner {
        validate_managed_launch_cli(&worker.cli)?;
    }

    for planner in &config.planners {
        validate_managed_launch_cli(&planner.config.cli)?;
        for worker in &planner.workers {
            validate_managed_launch_cli(&worker.cli)?;
        }
    }

    if let Some(evaluator_config) = &config.evaluator_config {
        if !evaluator_config.cli.trim().is_empty() {
            validate_managed_launch_cli(&evaluator_config.cli)?;
        }
    }

    if let Some(qa_workers) = &config.qa_workers {
        for qa_worker in qa_workers {
            validate_managed_launch_cli(&qa_worker.cli)?;
            validate_qa_specialization(&qa_worker.specialization)?;
        }
    }

    Ok(())
}

fn validate_fusion_launch_config(config: &FusionLaunchConfig) -> Result<(), ActionError> {
    if config.variants.is_empty() {
        return Err(ActionError::bad_request(
            "Fusion launch requires at least one variant",
        ));
    }
    if config.task_description.trim().is_empty() {
        return Err(ActionError::bad_request("task_description cannot be empty"));
    }

    validate_project_path(&config.project_path)?;
    validate_session_name(config.name.as_deref())?;
    validate_session_color(config.color.as_deref())?;
    validate_managed_launch_cli(&config.default_cli)?;
    validate_managed_launch_cli(&config.judge_config.cli)?;

    if let Some(queen_config) = &config.queen_config {
        validate_managed_launch_cli(&queen_config.cli)?;
    }

    for variant in &config.variants {
        if variant.name.trim().is_empty() {
            return Err(ActionError::bad_request("variant name cannot be empty"));
        }
        validate_managed_launch_cli(&variant.cli)?;
    }

    Ok(())
}

/// Input carrying just a session id (`session.get`, `session.stop`,
/// `session.close`, `session.continue_after_planning`, `session.mark_plan_ready`).
#[derive(Debug, Deserialize, JsonSchema)]
struct SessionIdInput {
    id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LegacyHiveLaunchInput {
    project_path: String,
    task_description: Option<String>,
    worker_count: Option<u8>,
    command: Option<String>,
    name: Option<String>,
    color: Option<String>,
}

fn validate_session_id_input(id: &str) -> Result<(), ActionError> {
    if id.contains("..") || id.contains('/') || id.contains('\\') {
        return Err(ActionError::bad_request(
            "Invalid session ID: must not contain '..', '/', or '\\'",
        ));
    }
    Ok(())
}

/// Empty input marker for actions that take no parameters (`session.list`).
#[derive(Debug, Deserialize, JsonSchema)]
struct EmptyInput {}

/// Input for `session.update_metadata`.
#[derive(Debug, Deserialize, JsonSchema)]
struct UpdateMetadataInput {
    id: String,
    /// Outer `Some` means "set this field"; inner `None` clears it.
    #[serde(default, deserialize_with = "deserialize_nullable_metadata_field")]
    name: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable_metadata_field")]
    color: Option<Option<String>>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct SessionInfoOutput {
    id: String,
    name: Option<String>,
    color: Option<String>,
    session_type: String,
    status: String,
    project_path: String,
    created_at: String,
    last_activity_at: String,
}

fn deserialize_input<T: for<'de> Deserialize<'de>>(input: Value) -> Result<T, ActionError> {
    serde_json::from_value(input)
        .map_err(|e| ActionError::bad_request(format!("Invalid input: {}", e)))
}

fn deserialize_nullable_metadata_field<'de, D>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

fn session_info_from_session(session: Session) -> SessionInfoOutput {
    SessionInfoOutput {
        id: session.id,
        name: session.name,
        color: session.color,
        session_type: match &session.session_type {
            SessionType::Hive { worker_count } => format!("Hive ({})", worker_count),
            SessionType::Swarm { planner_count } => format!("Swarm ({})", planner_count),
            SessionType::Fusion { variants } => format!("Fusion ({})", variants.len()),
            SessionType::Debate { variants } => format!("Debate ({})", variants.len()),
            SessionType::Solo { cli, .. } => format!("Solo ({})", cli),
        },
        status: format!("{:?}", session.state),
        project_path: session.project_path.to_string_lossy().to_string(),
        created_at: session.created_at.to_rfc3339(),
        last_activity_at: session.last_activity_at.to_rfc3339(),
    }
}

fn session_info_from_persisted(persisted: PersistedSession) -> SessionInfoOutput {
    SessionInfoOutput {
        id: persisted.id,
        name: persisted.name,
        color: persisted.color,
        session_type: match &persisted.session_type {
            SessionTypeInfo::Hive { worker_count } => format!("Hive ({})", worker_count),
            SessionTypeInfo::Swarm { planner_count } => format!("Swarm ({})", planner_count),
            SessionTypeInfo::Fusion { variants } => format!("Fusion ({})", variants.len()),
            SessionTypeInfo::Debate { variants } => format!("Debate ({})", variants.len()),
            SessionTypeInfo::Solo { cli, .. } => format!("Solo ({})", cli),
        },
        status: persisted.state,
        project_path: persisted.project_path,
        created_at: persisted.created_at.to_rfc3339(),
        last_activity_at: persisted
            .last_activity_at
            .unwrap_or(persisted.created_at)
            .to_rfc3339(),
    }
}

fn should_reload_session_info_from_storage(session: &Session) -> bool {
    matches!(
        session.state,
        SessionState::QaPassed
            | SessionState::QaMaxRetriesExceeded
            | SessionState::Completed
            | SessionState::Closed
            | SessionState::Failed(_)
    )
}

// ---------------------------------------------------------------------------
// session.list
// ---------------------------------------------------------------------------

struct ListSessions;

#[async_trait]
impl Action for ListSessions {
    fn name(&self) -> &'static str {
        "session.list"
    }

    fn input_schema(&self) -> RootSchema {
        schemars::schema_for!(EmptyInput)
    }

    async fn run(&self, ctx: &ActionContext, _input: Value) -> Result<Value, ActionError> {
        let sessions = {
            let controller = ctx.state.session_controller.read();
            controller.list_sessions()
        };
        serde_json::to_value(sessions)
            .map_err(|e| ActionError::internal(format!("Failed to serialize sessions: {}", e)))
    }
}

// ---------------------------------------------------------------------------
// session.get
// ---------------------------------------------------------------------------

struct GetSession;

#[async_trait]
impl Action for GetSession {
    fn name(&self) -> &'static str {
        "session.get"
    }

    fn input_schema(&self) -> RootSchema {
        schemars::schema_for!(SessionIdInput)
    }

    fn validate_input(&self, input: &Value) -> Result<(), ActionError> {
        let parsed: SessionIdInput = deserialize_input(input.clone())?;
        validate_session_id_input(&parsed.id)
    }

    async fn run(&self, ctx: &ActionContext, input: Value) -> Result<Value, ActionError> {
        let parsed: SessionIdInput = deserialize_input(input)?;
        let session = {
            let controller = ctx.state.session_controller.read();
            controller.get_session(&parsed.id)
        };
        serde_json::to_value(session)
            .map_err(|e| ActionError::internal(format!("Failed to serialize session: {}", e)))
    }
}

// ---------------------------------------------------------------------------
// session.get_info
// ---------------------------------------------------------------------------

struct GetSessionInfo;

#[async_trait]
impl Action for GetSessionInfo {
    fn name(&self) -> &'static str {
        "session.get_info"
    }

    fn input_schema(&self) -> RootSchema {
        schemars::schema_for!(SessionIdInput)
    }

    fn validate_input(&self, input: &Value) -> Result<(), ActionError> {
        let parsed: SessionIdInput = deserialize_input(input.clone())?;
        validate_session_id_input(&parsed.id)
    }

    async fn run(&self, ctx: &ActionContext, input: Value) -> Result<Value, ActionError> {
        let parsed: SessionIdInput = deserialize_input(input)?;

        if let Some(session) = {
            let controller = ctx.state.session_controller.read();
            controller.get_session(&parsed.id)
        } {
            if should_reload_session_info_from_storage(&session) {
                let reloaded = {
                    let controller = ctx.state.session_controller.read();
                    controller.reload_session_from_storage(&parsed.id).ok()
                };
                if let Some(reloaded) = reloaded {
                    return serde_json::to_value(session_info_from_session(reloaded)).map_err(
                        |e| {
                            ActionError::internal(format!(
                                "Failed to serialize session info: {}",
                                e
                            ))
                        },
                    );
                }
            }
            return serde_json::to_value(session_info_from_session(session)).map_err(|e| {
                ActionError::internal(format!("Failed to serialize session info: {}", e))
            });
        }

        let persisted = ctx
            .state
            .storage
            .load_session(&parsed.id)
            .map_err(|_| ActionError::not_found(format!("Session {} not found", parsed.id)))?;
        serde_json::to_value(session_info_from_persisted(persisted))
            .map_err(|e| ActionError::internal(format!("Failed to serialize session info: {}", e)))
    }
}

// ---------------------------------------------------------------------------
// session.stop
// ---------------------------------------------------------------------------

struct StopSession;

#[async_trait]
impl Action for StopSession {
    fn name(&self) -> &'static str {
        "session.stop"
    }

    fn input_schema(&self) -> RootSchema {
        schemars::schema_for!(SessionIdInput)
    }

    fn validate_input(&self, input: &Value) -> Result<(), ActionError> {
        let parsed: SessionIdInput = deserialize_input(input.clone())?;
        validate_session_id_input(&parsed.id)
    }

    async fn run(&self, ctx: &ActionContext, input: Value) -> Result<Value, ActionError> {
        let parsed: SessionIdInput = deserialize_input(input)?;
        if ctx.caller != crate::actions::Caller::Frontend {
            crate::http::handlers::tripwire::guard_external_stop(&ctx.state, &parsed.id)
                .map_err(ActionError::conflict)?;
        }
        {
            // #522 F4: hold the frozen-queue lock across the state transition and
            // the discard, as tripwire Abort does, so a gated queued write that
            // already passed its stopped check finishes before stop, and none
            // starts after it.
            let queue_lock = ctx.state.frozen_session_lock(&parsed.id);
            let _queue_guard = queue_lock.lock();
            {
                let controller = ctx.state.session_controller.read();
                controller
                    .stop_session(&parsed.id)
                    .map_err(ActionError::from)?;
            }
            ctx.state
                .discard_frozen_deliveries_locked(&parsed.id, None, "session_stop");
        }
        Ok(json!({ "message": format!("Session {} stopped", parsed.id) }))
    }
}

// ---------------------------------------------------------------------------
// session.close
// ---------------------------------------------------------------------------

struct CloseSession;

#[async_trait]
impl Action for CloseSession {
    fn name(&self) -> &'static str {
        "session.close"
    }

    fn input_schema(&self) -> RootSchema {
        schemars::schema_for!(SessionIdInput)
    }

    fn validate_input(&self, input: &Value) -> Result<(), ActionError> {
        let parsed: SessionIdInput = deserialize_input(input.clone())?;
        validate_session_id_input(&parsed.id)
    }

    async fn run(&self, ctx: &ActionContext, input: Value) -> Result<Value, ActionError> {
        let parsed: SessionIdInput = deserialize_input(input)?;
        if ctx.caller != crate::actions::Caller::Frontend {
            crate::http::handlers::tripwire::guard_external_stop(&ctx.state, &parsed.id)
                .map_err(ActionError::conflict)?;
        }
        {
            // #522 F4: same ordering as session.stop.
            let queue_lock = ctx.state.frozen_session_lock(&parsed.id);
            let _queue_guard = queue_lock.lock();
            {
                let controller = ctx.state.session_controller.read();
                controller.close_session(&parsed.id).map_err(|e| {
                    if e.starts_with("Session not found") {
                        ActionError::not_found(e)
                    } else {
                        ActionError::internal(e)
                    }
                })?;
            }
            ctx.state
                .discard_frozen_deliveries_locked(&parsed.id, None, "session_close");
        }
        Ok(json!({ "message": format!("Session {} closed", parsed.id) }))
    }
}

/// Map a planning-exit failure onto the action status categories: wrong state is
/// a conflict, a session type with no planning continuation (Solo) is a bad
/// request, and a plan graph that fails PlanReady validation is unprocessable.
fn planning_phase_error(error: PlanningPhaseError) -> ActionError {
    match error {
        PlanningPhaseError::NotFound(message) => ActionError::not_found(message),
        PlanningPhaseError::WrongState(message) => ActionError::conflict(message),
        PlanningPhaseError::Unsupported(message) => ActionError::bad_request(message),
        PlanningPhaseError::InvalidPlan(message) => ActionError::unprocessable(message),
        PlanningPhaseError::Failed(message) => ActionError::internal(message),
    }
}

// ---------------------------------------------------------------------------
// session.continue_after_planning
// ---------------------------------------------------------------------------

/// The single exit from the planning phase, shared by the app's Continue button
/// (Tauri `continue_after_planning`) and `POST /api/sessions/{id}/continue`.
struct ContinueAfterPlanning;

#[async_trait]
impl Action for ContinueAfterPlanning {
    fn name(&self) -> &'static str {
        "session.continue_after_planning"
    }

    fn input_schema(&self) -> RootSchema {
        schemars::schema_for!(SessionIdInput)
    }

    fn validate_input(&self, input: &Value) -> Result<(), ActionError> {
        let parsed: SessionIdInput = deserialize_input(input.clone())?;
        validate_session_id_input(&parsed.id)
    }

    async fn run(&self, ctx: &ActionContext, input: Value) -> Result<Value, ActionError> {
        let parsed: SessionIdInput = deserialize_input(input)?;
        if ctx.caller != crate::actions::Caller::Frontend {
            crate::http::handlers::tripwire::guard_external_stop(&ctx.state, &parsed.id)
                .map_err(ActionError::conflict)?;
        }
        let session = {
            let controller = ctx.state.session_controller.read();
            controller
                .continue_after_planning_checked(&parsed.id)
                .map_err(planning_phase_error)?
        };
        serde_json::to_value(session)
            .map_err(|e| ActionError::internal(format!("Failed to serialize session: {}", e)))
    }
}

/// The one way out of the planning phase. The Tauri `continue_after_planning`
/// command (the app's Continue button) and `POST /api/sessions/{id}/continue`
/// both call this, so the two surfaces cannot drift apart (#371).
pub(crate) async fn dispatch_continue_after_planning(
    registry: &ActionRegistry,
    ctx: &ActionContext,
    session_id: &str,
) -> Result<Value, ActionError> {
    registry
        .dispatch(
            "session.continue_after_planning",
            ctx,
            json!({ "id": session_id }),
        )
        .await
}

// ---------------------------------------------------------------------------
// session.mark_plan_ready
// ---------------------------------------------------------------------------

/// Validate and persist the plan-derived graph (Planning -> PlanReady) without
/// spawning the Queen. Shared by the Tauri `mark_plan_ready` command and
/// `POST /api/sessions/{id}/plan-ready`.
struct MarkPlanReady;

#[async_trait]
impl Action for MarkPlanReady {
    fn name(&self) -> &'static str {
        "session.mark_plan_ready"
    }

    fn input_schema(&self) -> RootSchema {
        schemars::schema_for!(SessionIdInput)
    }

    fn validate_input(&self, input: &Value) -> Result<(), ActionError> {
        let parsed: SessionIdInput = deserialize_input(input.clone())?;
        validate_session_id_input(&parsed.id)
    }

    async fn run(&self, ctx: &ActionContext, input: Value) -> Result<Value, ActionError> {
        let parsed: SessionIdInput = deserialize_input(input)?;
        let session = {
            let controller = ctx.state.session_controller.read();
            controller
                .mark_plan_ready_checked(&parsed.id)
                .map_err(planning_phase_error)?;
            controller.get_session(&parsed.id)
        }
        .ok_or_else(|| ActionError::not_found(format!("Session not found: {}", parsed.id)))?;
        serde_json::to_value(session)
            .map_err(|e| ActionError::internal(format!("Failed to serialize session: {}", e)))
    }
}

// ---------------------------------------------------------------------------
// session.launch_hive
// ---------------------------------------------------------------------------

struct LaunchHive;

#[async_trait]
impl Action for LaunchHive {
    fn name(&self) -> &'static str {
        "session.launch_hive"
    }

    fn input_schema(&self) -> RootSchema {
        schemars::schema_for!(LegacyHiveLaunchInput)
    }

    fn validate_input(&self, input: &Value) -> Result<(), ActionError> {
        let parsed: LegacyHiveLaunchInput = deserialize_input(input.clone())?;
        validate_project_path(&parsed.project_path)?;
        validate_session_name(parsed.name.as_deref())?;
        validate_session_color(parsed.color.as_deref())?;
        let command = parsed.command.as_deref().unwrap_or("claude");
        validate_cli(command)?;
        Ok(())
    }

    async fn run(&self, ctx: &ActionContext, input: Value) -> Result<Value, ActionError> {
        let parsed: LegacyHiveLaunchInput = deserialize_input(input)?;
        let command = parsed.command.unwrap_or_else(|| "claude".to_string());
        let session = {
            let controller = ctx.state.session_controller.read();
            controller
                .launch_hive(
                    PathBuf::from(parsed.project_path),
                    parsed.worker_count.unwrap_or(3),
                    &command,
                    parsed.task_description,
                    parsed.name,
                    parsed.color,
                )
                .map_err(ActionError::from)?
        };
        serde_json::to_value(session)
            .map_err(|e| ActionError::internal(format!("Failed to serialize session: {}", e)))
    }
}

// ---------------------------------------------------------------------------
// session.launch_hive_v2
// ---------------------------------------------------------------------------

struct LaunchHiveV2;

#[async_trait]
impl Action for LaunchHiveV2 {
    fn name(&self) -> &'static str {
        "session.launch_hive_v2"
    }

    fn input_schema(&self) -> RootSchema {
        schemars::schema_for!(HiveLaunchConfig)
    }

    fn validate_input(&self, input: &Value) -> Result<(), ActionError> {
        let config: HiveLaunchConfig = deserialize_input(input.clone())?;
        validate_hive_launch_config(&config)
    }

    async fn run(&self, ctx: &ActionContext, input: Value) -> Result<Value, ActionError> {
        let config: HiveLaunchConfig = deserialize_input(input)?;
        let session = {
            let controller = ctx.state.session_controller.read();
            match &ctx.hive_launch_preferences {
                Some(snapshot) => {
                    controller.launch_hive_v2_with_preferences(config, Some(snapshot.clone()))
                }
                None => controller.launch_hive_v2(config),
            }
            .map_err(ActionError::from)?
        };
        serde_json::to_value(session)
            .map_err(|e| ActionError::internal(format!("Failed to serialize session: {}", e)))
    }
}

// ---------------------------------------------------------------------------
// session.launch_research
// ---------------------------------------------------------------------------

struct LaunchResearch;

#[async_trait]
impl Action for LaunchResearch {
    fn name(&self) -> &'static str {
        "session.launch_research"
    }

    fn input_schema(&self) -> RootSchema {
        schemars::schema_for!(ResearchLaunchConfig)
    }

    fn validate_input(&self, input: &Value) -> Result<(), ActionError> {
        let config: ResearchLaunchConfig = deserialize_input(input.clone())?;
        validate_research_launch_config(&config)
    }

    async fn run(&self, ctx: &ActionContext, input: Value) -> Result<Value, ActionError> {
        let config: ResearchLaunchConfig = deserialize_input(input)?;
        let session = {
            let controller = ctx.state.session_controller.read();
            controller
                .launch_research(config)
                .map_err(ActionError::from)?
        };
        serde_json::to_value(session)
            .map_err(|e| ActionError::internal(format!("Failed to serialize session: {}", e)))
    }
}

// ---------------------------------------------------------------------------
// session.launch_swarm
// ---------------------------------------------------------------------------

struct LaunchSwarm;

#[async_trait]
impl Action for LaunchSwarm {
    fn name(&self) -> &'static str {
        "session.launch_swarm"
    }

    fn input_schema(&self) -> RootSchema {
        schemars::schema_for!(SwarmLaunchConfig)
    }

    fn validate_input(&self, input: &Value) -> Result<(), ActionError> {
        let config: SwarmLaunchConfig = deserialize_input(input.clone())?;
        validate_swarm_launch_config(&config)
    }

    async fn run(&self, ctx: &ActionContext, input: Value) -> Result<Value, ActionError> {
        let config: SwarmLaunchConfig = deserialize_input(input)?;
        let session = {
            let controller = ctx.state.session_controller.read();
            controller.launch_swarm(config).map_err(ActionError::from)?
        };
        serde_json::to_value(session)
            .map_err(|e| ActionError::internal(format!("Failed to serialize session: {}", e)))
    }
}

// ---------------------------------------------------------------------------
// session.launch_solo
// ---------------------------------------------------------------------------

struct LaunchSolo;

#[async_trait]
impl Action for LaunchSolo {
    fn name(&self) -> &'static str {
        "session.launch_solo"
    }

    fn input_schema(&self) -> RootSchema {
        schemars::schema_for!(HiveLaunchConfig)
    }

    fn validate_input(&self, input: &Value) -> Result<(), ActionError> {
        let config: HiveLaunchConfig = deserialize_input(input.clone())?;
        validate_hive_launch_config(&config)
    }

    async fn run(&self, ctx: &ActionContext, input: Value) -> Result<Value, ActionError> {
        let config: HiveLaunchConfig = deserialize_input(input)?;
        let session = {
            let controller = ctx.state.session_controller.read();
            controller.launch_solo(config).map_err(ActionError::from)?
        };
        serde_json::to_value(session)
            .map_err(|e| ActionError::internal(format!("Failed to serialize session: {}", e)))
    }
}

// ---------------------------------------------------------------------------
// session.launch_fusion
// ---------------------------------------------------------------------------

struct LaunchFusion;

#[async_trait]
impl Action for LaunchFusion {
    fn name(&self) -> &'static str {
        "session.launch_fusion"
    }

    fn input_schema(&self) -> RootSchema {
        schemars::schema_for!(FusionLaunchConfig)
    }

    fn validate_input(&self, input: &Value) -> Result<(), ActionError> {
        let config: FusionLaunchConfig = deserialize_input(input.clone())?;
        validate_fusion_launch_config(&config)
    }

    async fn run(&self, ctx: &ActionContext, input: Value) -> Result<Value, ActionError> {
        let config: FusionLaunchConfig = deserialize_input(input)?;
        let session = {
            let controller = ctx.state.session_controller.read();
            controller
                .launch_fusion(config)
                .map_err(ActionError::from)?
        };
        serde_json::to_value(session)
            .map_err(|e| ActionError::internal(format!("Failed to serialize session: {}", e)))
    }
}

// ---------------------------------------------------------------------------
// session.update_metadata
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// session.launch_debate
// ---------------------------------------------------------------------------

struct LaunchDebate;

#[async_trait]
impl Action for LaunchDebate {
    fn name(&self) -> &'static str {
        "session.launch_debate"
    }

    fn input_schema(&self) -> RootSchema {
        schemars::schema_for!(DebateLaunchConfig)
    }

    fn validate_input(&self, input: &Value) -> Result<(), ActionError> {
        let config: DebateLaunchConfig = deserialize_input(input.clone())?;
        validate_debate_launch_config(&config)
    }

    async fn run(&self, ctx: &ActionContext, input: Value) -> Result<Value, ActionError> {
        let config: DebateLaunchConfig = deserialize_input(input)?;
        let session = {
            let controller = ctx.state.session_controller.read();
            controller
                .launch_debate(config)
                .map_err(ActionError::from)?
        };
        serde_json::to_value(session)
            .map_err(|e| ActionError::internal(format!("Failed to serialize session: {}", e)))
    }
}

struct UpdateSessionMetadata;

#[async_trait]
impl Action for UpdateSessionMetadata {
    fn name(&self) -> &'static str {
        "session.update_metadata"
    }

    fn input_schema(&self) -> RootSchema {
        schemars::schema_for!(UpdateMetadataInput)
    }

    fn validate_input(&self, input: &Value) -> Result<(), ActionError> {
        let parsed: UpdateMetadataInput = deserialize_input(input.clone())?;
        validate_session_id_input(&parsed.id)?;
        validate_session_name(parsed.name.as_ref().and_then(|value| value.as_deref()))?;
        validate_session_color(parsed.color.as_ref().and_then(|value| value.as_deref()))?;
        Ok(())
    }

    async fn run(&self, ctx: &ActionContext, input: Value) -> Result<Value, ActionError> {
        let parsed: UpdateMetadataInput = deserialize_input(input)?;
        let session = {
            let controller = ctx.state.session_controller.read();
            controller
                .update_session_metadata(&parsed.id, parsed.name, parsed.color)
                .map_err(|e| {
                    if e.starts_with("Session not found") {
                        ActionError::not_found(e)
                    } else {
                        ActionError::internal(e)
                    }
                })?
        };
        serde_json::to_value(session)
            .map_err(|e| ActionError::internal(format!("Failed to serialize session: {}", e)))
    }
}

// ---------------------------------------------------------------------------
// session.update_metadata_info
// ---------------------------------------------------------------------------

struct UpdateSessionMetadataInfo;

#[async_trait]
impl Action for UpdateSessionMetadataInfo {
    fn name(&self) -> &'static str {
        "session.update_metadata_info"
    }

    fn input_schema(&self) -> RootSchema {
        schemars::schema_for!(UpdateMetadataInput)
    }

    fn validate_input(&self, input: &Value) -> Result<(), ActionError> {
        let parsed: UpdateMetadataInput = deserialize_input(input.clone())?;
        validate_session_id_input(&parsed.id)?;
        validate_session_name(parsed.name.as_ref().and_then(|value| value.as_deref()))?;
        validate_session_color(parsed.color.as_ref().and_then(|value| value.as_deref()))?;
        Ok(())
    }

    async fn run(&self, ctx: &ActionContext, input: Value) -> Result<Value, ActionError> {
        let parsed: UpdateMetadataInput = deserialize_input(input)?;
        let session = {
            let controller = ctx.state.session_controller.read();
            controller
                .update_session_metadata(&parsed.id, parsed.name, parsed.color)
                .map_err(|e| {
                    if e.starts_with("Session not found") {
                        ActionError::not_found(e)
                    } else {
                        ActionError::internal(e)
                    }
                })?
        };
        serde_json::to_value(session_info_from_session(session))
            .map_err(|e| ActionError::internal(format!("Failed to serialize session info: {}", e)))
    }
}

/// Shared by the Tauri `mark_plan_ready` command and
/// `POST /api/sessions/{id}/plan-ready`.
pub(crate) async fn dispatch_mark_plan_ready(
    registry: &ActionRegistry,
    ctx: &ActionContext,
    session_id: &str,
) -> Result<Value, ActionError> {
    registry
        .dispatch("session.mark_plan_ready", ctx, json!({ "id": session_id }))
        .await
}

/// Register every session action into the registry.
pub fn register(registry: &mut ActionRegistry) {
    registry.register(Box::new(ListSessions));
    registry.register(Box::new(GetSession));
    registry.register(Box::new(GetSessionInfo));
    registry.register(Box::new(StopSession));
    registry.register(Box::new(CloseSession));
    registry.register(Box::new(ContinueAfterPlanning));
    registry.register(Box::new(MarkPlanReady));
    registry.register(Box::new(LaunchHive));
    registry.register(Box::new(LaunchHiveV2));
    registry.register(Box::new(LaunchResearch));
    registry.register(Box::new(LaunchSwarm));
    registry.register(Box::new(LaunchSolo));
    registry.register(Box::new(LaunchFusion));
    registry.register(Box::new(LaunchDebate));
    registry.register(Box::new(UpdateSessionMetadata));
    registry.register(Box::new(UpdateSessionMetadataInfo));
}

#[cfg(test)]
mod tests {
    use super::{validate_qa_specialization, Action, LaunchHiveV2, LaunchSolo};
    use serde_json::json;

    #[test]
    fn managed_launch_actions_use_the_cursor_guard_capability() {
        let temp = tempfile::tempdir().unwrap();
        let mut input = json!({
            "project_path": temp.path(),
            "queen_config": {"cli": "cursor"},
            "workers": [],
            "prompt": null,
        });
        let expected = crate::adapters::validate_guard_cli("cursor", crate::guard::launch_mode());
        for action in [&LaunchHiveV2 as &dyn Action, &LaunchSolo] {
            assert_eq!(action.validate_input(&input).map_err(|err| err.to_string()), expected);
        }
        input["queen_config"]["cli"] = json!("claude");
        assert!(LaunchHiveV2.validate_input(&input).is_ok());

        input["with_planning"] = json!(true);
        input["planner_config"] = json!({"cli": "cursor"});
        assert_eq!(
            LaunchHiveV2.validate_input(&input).map_err(|err| err.to_string()),
            expected
        );
    }

    #[test]
    fn adversarial_qa_specialization_matches_the_launch_ui() {
        assert!(validate_qa_specialization("adversarial").is_ok());
        assert!(validate_qa_specialization("security").is_err());
    }
}
