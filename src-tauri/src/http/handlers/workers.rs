use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path as FsPath;
use std::sync::Arc;
#[cfg(test)]
use std::sync::OnceLock;
use std::time::Duration;

use super::{validate_cli, validate_session_id};
use crate::cli::CliRegistry;
use crate::coordination::queue_manager::{ClaimOutcome, GuardedRelease};
use crate::coordination::{ReleaseAfterFailure, ReleaseOutcome, StateManager, WorkerStateInfo};
use crate::domain::{TierPolicy, WorkspaceStrategy};
use crate::http::error::ApiError;
use crate::http::state::AppState;
use crate::orchestrator::org_graph::definitions::role_prompt_template;
use crate::orchestrator::work_graph::review::MULTI_LENS_REVIEW_TEMPLATE;
use crate::orchestrator::work_graph::schema::{BindingRef, TaskTier};
use crate::orchestrator::work_graph::{NodeKind, TaskGraph};
use crate::pty::{AgentConfig, AgentRole, AgentStatus, WorkerRole};
use crate::session::{AddWorkerError, AddWorkerRejectionReason, Session, SessionController};
use crate::storage::queue::{
    QueueConflictAction, QueueConflictCoverage, QueueConflictRow, QueueResolutionUpdate,
    QueueStatus,
};

#[cfg(test)]
struct StartupDeathCleanupHook {
    reached: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
static STARTUP_DEATH_CLEANUP_HOOKS: OnceLock<
    parking_lot::Mutex<HashMap<String, StartupDeathCleanupHook>>,
> = OnceLock::new();

#[cfg(test)]
fn startup_death_cleanup_hooks(
) -> &'static parking_lot::Mutex<HashMap<String, StartupDeathCleanupHook>> {
    STARTUP_DEATH_CLEANUP_HOOKS.get_or_init(|| parking_lot::Mutex::new(HashMap::new()))
}

#[cfg(test)]
pub(crate) struct StartupDeathCleanupTestControl {
    worker_id: String,
    reached: tokio::sync::oneshot::Receiver<()>,
    release: Option<tokio::sync::oneshot::Sender<()>>,
}

#[cfg(test)]
impl StartupDeathCleanupTestControl {
    pub(crate) async fn wait_until_reached(
        &mut self,
    ) -> Result<(), tokio::sync::oneshot::error::RecvError> {
        (&mut self.reached).await
    }

    pub(crate) fn release(mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}

#[cfg(test)]
impl Drop for StartupDeathCleanupTestControl {
    fn drop(&mut self) {
        startup_death_cleanup_hooks().lock().remove(&self.worker_id);
    }
}

#[cfg(test)]
pub(crate) fn register_startup_death_cleanup_test_hook(
    worker_id: &str,
) -> StartupDeathCleanupTestControl {
    use std::collections::hash_map::Entry;

    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    match startup_death_cleanup_hooks()
        .lock()
        .entry(worker_id.to_string())
    {
        Entry::Vacant(entry) => {
            entry.insert(StartupDeathCleanupHook {
                reached: reached_tx,
                release: release_rx,
            });
        }
        Entry::Occupied(_) => {
            panic!("startup-death cleanup hook already registered for {worker_id}")
        }
    }

    StartupDeathCleanupTestControl {
        worker_id: worker_id.to_string(),
        reached: reached_rx,
        release: Some(release_tx),
    }
}

#[cfg(test)]
async fn wait_for_startup_death_cleanup_test_hook(worker_id: &str) {
    let hook = startup_death_cleanup_hooks().lock().remove(worker_id);
    if let Some(hook) = hook {
        let _ = hook.reached.send(());
        let _ = hook.release.await;
    }
}

struct QueueSchedulingFacts {
    prerequisite_task_ids: Vec<String>,
    resolution: QueueResolutionUpdate,
    conflicts: Vec<QueueConflictRow>,
    conflict_coverage: Option<QueueConflictCoverage>,
    reconcile_conflict_task_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExecutionChannel {
    Hive,
    Native,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TierResolutionSource {
    Node,
    Fallback,
    Override,
}

/// Structured record of the provider-native configuration selected for this spawn.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct ExecutedAs {
    pub(crate) provider: String,
    pub(crate) tier: TaskTier,
    pub(crate) model: String,
    pub(crate) flags: Vec<String>,
    pub(crate) channel: ExecutionChannel,
    pub(crate) source: TierResolutionSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedWorkerExecution {
    executed_as: ExecutedAs,
    parent_tier: TaskTier,
}

fn parent_tier(
    parent_role: &AgentRole,
    graph: Option<&TaskGraph>,
    parent_task_id: Option<&str>,
) -> (TaskTier, TierResolutionSource) {
    if matches!(
        parent_role,
        AgentRole::Queen | AgentRole::Planner { .. } | AgentRole::Prince
    ) {
        return (TaskTier::Critical, TierResolutionSource::Node);
    }

    if let Some(tier) = parent_task_id.and_then(|task_id| {
        graph?
            .nodes
            .iter()
            .find(|node| node.id == task_id)
            .map(|node| node.tier)
    }) {
        return (tier, TierResolutionSource::Node);
    }

    (TaskTier::Medium, TierResolutionSource::Fallback)
}

fn task_tier(
    policy: &TierPolicy,
    graph: Option<&TaskGraph>,
    task_id: Option<&str>,
) -> (TaskTier, TierResolutionSource) {
    let Some(node) = task_id.and_then(|task_id| {
        graph?
            .nodes
            .iter()
            .find(|candidate| candidate.id == task_id)
    }) else {
        return (TaskTier::Medium, TierResolutionSource::Fallback);
    };

    let is_review_lens = node.kind == NodeKind::Review
        && node
            .expansion
            .as_ref()
            .is_some_and(|expansion| expansion.template == MULTI_LENS_REVIEW_TEMPLATE);
    if !is_review_lens {
        return (node.tier, TierResolutionSource::Node);
    }

    let target = node
        .expansion
        .as_ref()
        .and_then(|expansion| expansion.parameters.get("target"))
        .and_then(|target_id| {
            graph?
                .nodes
                .iter()
                .find(|candidate| candidate.id == target_id.as_str())
        });
    match target {
        Some(target) => (
            std::cmp::max(target.tier, policy.review_floor),
            TierResolutionSource::Node,
        ),
        None => (policy.review_floor, TierResolutionSource::Fallback),
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_worker_execution(
    policy: &TierPolicy,
    provider: &str,
    parent_role: &AgentRole,
    graph: Option<&TaskGraph>,
    parent_task_id: Option<&str>,
    task_id: Option<&str>,
    requested_model: Option<&str>,
    requested_flags: Option<&[String]>,
) -> Option<ResolvedWorkerExecution> {
    if !policy.enabled {
        return None;
    }

    let (parent_tier, parent_source) = parent_tier(parent_role, graph, parent_task_id);
    let (tier, tier_source) = task_tier(policy, graph, task_id);
    let resolved = policy.ladder.get(provider)?.resolve_tier(provider, tier)?;
    let source = if requested_model.is_some() || requested_flags.is_some() {
        TierResolutionSource::Override
    } else if parent_source == TierResolutionSource::Fallback
        || tier_source == TierResolutionSource::Fallback
    {
        TierResolutionSource::Fallback
    } else {
        tier_source
    };

    Some(ResolvedWorkerExecution {
        executed_as: ExecutedAs {
            provider: provider.to_string(),
            tier,
            model: requested_model.unwrap_or(&resolved.model).to_string(),
            flags: requested_flags
                .map(<[String]>::to_vec)
                .unwrap_or(resolved.flags),
            channel: ExecutionChannel::Hive,
            source,
        },
        parent_tier,
    })
}

fn read_tier_graph(state: &AppState, session_id: &str) -> Option<TaskGraph> {
    let state_manager = StateManager::new(state.storage.session_dir(session_id));

    // The graph composition state is the authoritative artifact: `queue_scheduling_facts`
    // reads it first and only falls back to the legacy work graph when it is absent.
    // Tier routing must agree, or routing and scheduling can resolve against different
    // graphs and disagree about a node's tier.
    match state_manager.read_graph_composition_state() {
        Ok(Some(composition)) => return Some(composition.graph),
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(
                session_id,
                "Failed to read graph composition for tier routing: {error}"
            );
        }
    }

    match state_manager.read_work_graph() {
        Ok(graph) => graph,
        Err(error) => {
            tracing::warn!(
                session_id,
                "Failed to read legacy work graph for tier routing: {error}"
            );
            None
        }
    }
}

fn parent_plan_task_id(state: &AppState, session_id: &str, parent_id: &str) -> Option<String> {
    let queue_task_id = match state.queue_manager.queue_snapshot(session_id) {
        Ok(snapshot) => snapshot
            .rows
            .iter()
            .rev()
            .filter(|row| row.worker_id == parent_id && row.task_id.is_some())
            .next()
            .and_then(|row| row.task_id.clone()),
        Err(error) => {
            tracing::warn!(
                session_id,
                parent_id,
                "Failed to read parent queue binding for tier routing: {error}"
            );
            None
        }
    };
    if queue_task_id.is_some() {
        return queue_task_id;
    }

    let state_manager = StateManager::new(state.storage.session_dir(session_id));
    match state_manager.get_worker_assignment(parent_id) {
        Ok(Some(assignment)) => assignment.plan_task_id,
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(
                session_id,
                parent_id,
                "Failed to read parent assignment binding for tier routing: {error}"
            );
            None
        }
    }
}

fn has_explicit_effort_flag(cli: &str, flags: &[String]) -> bool {
    match cli {
        "codex" => flags.iter().any(|flag| {
            flag.starts_with("model_reasoning_effort=")
                || flag.starts_with("-c=model_reasoning_effort=")
                || flag.starts_with("--config=model_reasoning_effort=")
        }),
        "claude" => flags.windows(2).any(|pair| {
            pair[0] == "--settings"
                && serde_json::from_str::<Value>(&pair[1])
                    .ok()
                    .and_then(|value| value.as_object().map(|map| map.contains_key("effortLevel")))
                    .unwrap_or(false)
        }),
        _ => false,
    }
}

fn strip_inherited_effort_flags(cli: &str, flags: &mut Vec<String>) {
    match cli {
        "codex" => {
            let mut filtered = Vec::with_capacity(flags.len());
            let mut index = 0;
            while index < flags.len() {
                if matches!(flags[index].as_str(), "-c" | "--config")
                    && flags
                        .get(index + 1)
                        .is_some_and(|next| next.starts_with("model_reasoning_effort="))
                {
                    index += 2;
                    continue;
                }
                if flags[index].starts_with("-c=model_reasoning_effort=")
                    || flags[index].starts_with("--config=model_reasoning_effort=")
                {
                    index += 1;
                    continue;
                }
                filtered.push(flags[index].clone());
                index += 1;
            }
            *flags = filtered;
        }
        "claude" => {
            let mut filtered = Vec::with_capacity(flags.len());
            let mut index = 0;
            while index < flags.len() {
                if flags[index] == "--settings" {
                    if let Some(next) = flags.get(index + 1) {
                        if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(next) {
                            if map.remove("effortLevel").is_some() {
                                if !map.is_empty() {
                                    filtered.push(flags[index].clone());
                                    filtered.push(Value::Object(map).to_string());
                                }
                                index += 2;
                                continue;
                            }
                        }
                    }
                }
                filtered.push(flags[index].clone());
                index += 1;
            }
            *flags = filtered;
        }
        _ => {}
    }
}

struct PinnedPreset {
    source: &'static str,
    provider: String,
    label: String,
    model: String,
    flags: Vec<String>,
}

fn extract_effort_flag_value(cli: &str, flags: &[String]) -> Option<String> {
    match cli {
        "codex" => {
            let mut found = None;
            let mut index = 0;
            while index < flags.len() {
                if matches!(flags[index].as_str(), "-c" | "--config") {
                    if let Some(value) = flags
                        .get(index + 1)
                        .and_then(|next| next.strip_prefix("model_reasoning_effort="))
                    {
                        found = Some(value.trim_matches('"').to_ascii_lowercase());
                    }
                    index += 2;
                    continue;
                }
                if let Some(value) = flags[index]
                    .strip_prefix("-c=model_reasoning_effort=")
                    .or_else(|| flags[index].strip_prefix("--config=model_reasoning_effort="))
                {
                    found = Some(value.trim_matches('"').to_ascii_lowercase());
                }
                index += 1;
            }
            found
        }
        "claude" => flags
            .windows(2)
            .filter_map(|pair| {
                if pair[0] != "--settings" {
                    return None;
                }
                serde_json::from_str::<Value>(&pair[1])
                    .ok()?
                    .get("effortLevel")?
                    .as_str()
                    .map(str::to_ascii_lowercase)
            })
            .last(),
        _ => None,
    }
}

fn extract_effort_flag_value_str(cli: &str, flags: &[&str]) -> Option<String> {
    let owned: Vec<String> = flags.iter().map(|flag| (*flag).to_string()).collect();
    extract_effort_flag_value(cli, &owned)
}

fn identify_pinned_preset_label(provider: &str, model: &str, flags: &[String]) -> String {
    let normalized = CliRegistry::normalize_model(provider, model);
    let actual_effort = extract_effort_flag_value(provider, flags);
    if let Some(preset) = crate::cli::tier_ladder::preset_catalogue().iter().find(|preset| {
        preset.provider == provider
            && preset.model == normalized
            && extract_effort_flag_value_str(provider, preset.flags) == actual_effort
    }) {
        return preset.id.to_string();
    }
    match actual_effort {
        Some(effort) => format!("{provider}/{normalized} (effort={effort})"),
        None => format!("{provider}/{normalized}"),
    }
}

fn resolve_pinned_preset(
    session: &Session,
    bound_slot: Option<&AgentConfig>,
    tier_execution: Option<&ResolvedWorkerExecution>,
) -> Option<PinnedPreset> {
    if let Some(slot) = bound_slot {
        let fallback_model = slot
            .model
            .clone()
            .or_else(|| CliRegistry::default_model(&slot.cli).map(ToString::to_string));
        let (effective_model, effective_flags) = CliRegistry::resolve_model_and_flags(
            &slot.cli,
            fallback_model.as_deref(),
            None,
            &slot.flags,
        );
        let model = effective_model.or(fallback_model).unwrap_or_default();
        let label = identify_pinned_preset_label(&slot.cli, &model, &effective_flags);
        return Some(PinnedPreset {
            source: "principal_slot",
            provider: slot.cli.clone(),
            label,
            model,
            flags: effective_flags,
        });
    }

    let execution = tier_execution?;
    let provider = execution.executed_as.provider.as_str();
    let tier = execution.executed_as.tier;
    let ladder = session.execution_policy.tier_policy.ladder.get(provider)?;
    let preset_id = ladder.ladder.as_ref()?.preset_id(provider, tier)?;
    let resolved = ladder.resolve_tier(provider, tier)?;
    Some(PinnedPreset {
        source: "tier_preset",
        provider: provider.to_string(),
        label: preset_id.to_string(),
        model: resolved.model,
        flags: resolved.flags,
    })
}

fn validate_effort_against_pin(
    provider: &str,
    pin: &PinnedPreset,
    requested_model: Option<&str>,
    actual_flags: &[String],
    effort: &str,
) -> Result<(), ApiError> {
    let pin_kind = if pin.source == "principal_slot" {
        "slot preset"
    } else {
        "tier preset"
    };
    let conflict = || {
        ApiError::conflict_with_details(
            format!(
                "Requested effort '{effort}' conflicts with pinned {pin_kind} '{}' ({}/{}).",
                pin.label, pin.provider, pin.model
            ),
            HashMap::from([
                (
                    "reason".to_string(),
                    json!("effort_conflicts_with_pinned_preset"),
                ),
                ("pin_source".to_string(), json!(pin.source)),
                ("pinned_preset".to_string(), json!(pin.label)),
                ("provider".to_string(), json!(provider)),
                ("requested_effort".to_string(), json!(effort)),
            ]),
        )
    };
    if provider != pin.provider {
        return Err(conflict());
    }

    let target_model = requested_model
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(pin.model.as_str());
    let (effort_model, effort_flags) = crate::cli::model_preferences::resolve_effort_for_cli(
        provider,
        (!target_model.is_empty()).then_some(target_model),
        effort,
    )
    .map_err(|detail| {
        ApiError::bad_request(format!(
            "Cannot apply effort '{effort}' on pinned {pin_kind} '{}': {detail}",
            pin.label
        ))
    })?;

    let pin_model_norm = CliRegistry::normalize_model(provider, &pin.model);
    let expected_effort = extract_effort_flag_value(provider, &effort_flags);
    let same_model = pin_model_norm == effort_model;
    let same_pin_effort = extract_effort_flag_value(provider, &pin.flags) == expected_effort;
    let same_actual_effort = extract_effort_flag_value(provider, actual_flags) == expected_effort;
    if same_model && same_pin_effort && same_actual_effort {
        return Ok(());
    }
    Err(conflict())
}

fn append_or_merge_effort_flags(cli: &str, flags: &mut Vec<String>, effort_flags: Vec<String>) {
    if cli == "claude" {
        if let Some(level) = extract_effort_flag_value("claude", &effort_flags) {
            let mut index = 0;
            while index + 1 < flags.len() {
                if flags[index] == "--settings" {
                    if let Ok(Value::Object(mut map)) =
                        serde_json::from_str::<Value>(&flags[index + 1])
                    {
                        map.insert("effortLevel".to_string(), json!(level));
                        flags[index + 1] = Value::Object(map).to_string();
                        return;
                    }
                }
                index += 1;
            }
        }
    }
    flags.extend(effort_flags);
}

fn apply_worker_effort_override(
    cli: &str,
    effort: Option<&str>,
    explicit_flags: bool,
    model: &mut Option<String>,
    flags: &mut Vec<String>,
) -> Result<bool, ApiError> {
    let Some(effort) = effort else {
        return Ok(false);
    };
    let (resolved_model, effort_flags) =
        crate::cli::model_preferences::resolve_effort_for_cli(cli, model.as_deref(), effort)
            .map_err(ApiError::bad_request)?;
    *model = Some(resolved_model);
    if !explicit_flags {
        strip_inherited_effort_flags(cli, flags);
        append_or_merge_effort_flags(cli, flags, effort_flags);
    } else if !has_explicit_effort_flag(cli, flags) {
        append_or_merge_effort_flags(cli, flags, effort_flags);
    }
    Ok(true)
}

fn sync_executed_as_after_effort_override(
    tier_execution: &mut Option<ResolvedWorkerExecution>,
    model: Option<&str>,
    flags: &[String],
) {
    if let Some(execution) = tier_execution.as_mut() {
        if let Some(resolved_model) = model {
            execution.executed_as.model = resolved_model.to_string();
        }
        execution.executed_as.flags = flags.to_vec();
        execution.executed_as.source = TierResolutionSource::Override;
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_effort_to_launch_config(
    cli: &str,
    effort: Option<&str>,
    requested_model: Option<&str>,
    explicit_flags: bool,
    pin: Option<&PinnedPreset>,
    model: &mut Option<String>,
    flags: &mut Vec<String>,
    tier_execution: &mut Option<ResolvedWorkerExecution>,
) -> Result<(), ApiError> {
    let Some(effort) = effort else {
        return Ok(());
    };
    if let Some(pin) = pin {
        validate_effort_against_pin(cli, pin, requested_model, flags, effort)?;
    } else if apply_worker_effort_override(cli, Some(effort), explicit_flags, model, flags)? {
        sync_executed_as_after_effort_override(tier_execution, model.as_deref(), flags);
    }
    Ok(())
}

fn resolve_worker_execution_for_request(
    state: &AppState,
    session: &Session,
    graph: Option<&TaskGraph>,
    request: &AddWorkerRequest,
    bound_selection: Option<(&str, &str, &[String])>,
) -> Result<Option<ResolvedWorkerExecution>, ApiError> {
    let policy = &session.execution_policy.tier_policy;
    if !policy.enabled {
        return Ok(None);
    }

    let actual_parent_id = request
        .parent_id
        .clone()
        .unwrap_or_else(|| format!("{}-queen", session.id));
    let Some(parent) = session
        .agents
        .iter()
        .find(|agent| agent.id == actual_parent_id)
    else {
        return Ok(None);
    };
    let task_id = request.task_id.as_deref();
    let is_queen = matches!(parent.role, AgentRole::Queen);
    if let (true, Some((provider, model, flags))) = (is_queen, bound_selection) {
        let (tier, mut source) = task_tier(policy, graph, task_id);
        let (effective_model, flags) =
            CliRegistry::resolve_model_and_flags(provider, Some(model), None, flags);
        if request.cli.is_some()
            || request.model.is_some()
            || request.flags.is_some()
        {
            source = TierResolutionSource::Override;
        }
        return Ok(Some(ResolvedWorkerExecution {
            executed_as: ExecutedAs {
                provider: provider.to_string(),
                tier,
                model: effective_model.unwrap_or_else(|| model.to_string()),
                flags,
                channel: ExecutionChannel::Hive,
                source,
            },
            parent_tier: parent_tier(&parent.role, graph, None).0,
        }));
    }

    let provider = parent.config.cli.as_str();
    let parent_task_id = parent_plan_task_id(state, &session.id, &actual_parent_id);
    let mut execution = resolve_worker_execution(
        policy,
        provider,
        &parent.role,
        graph,
        parent_task_id.as_deref(),
        task_id,
        request.model.as_deref(),
        request.flags.as_deref(),
    );
    let pinned_provider = request
        .cli
        .as_deref()
        .or(bound_selection.map(|(provider, _, _)| provider));
    if let Some(requested) =
        pinned_provider.filter(|requested| *requested != provider && (execution.is_some() || !is_queen))
    {
        return Err(ApiError::conflict_with_details(
            format!(
                "Tier routing requires the parent provider `{provider}`. This dispatch pins `{requested}`."
            ),
            HashMap::from([
                (
                    "reason".to_string(),
                    json!("cli_conflicts_with_inherited_provider"),
                ),
                ("requested_cli".to_string(), json!(requested)),
                ("inherited_cli".to_string(), json!(provider)),
            ]),
        ));
    }
    if let (Some(execution), Some((_, model, flags))) = (execution.as_mut(), bound_selection) {
        let (effective_model, flags) =
            CliRegistry::resolve_model_and_flags(provider, Some(model), None, flags);
        execution.executed_as.model = effective_model.unwrap_or_else(|| model.to_string());
        execution.executed_as.flags = flags;
    }
    Ok(execution)
}

fn plan_task_id_from_task_file(path: &FsPath) -> Option<String> {
    let task_file = std::fs::read_to_string(path).ok()?;
    let (_, after_heading) = task_file.split_once("## Plan Task ID")?;
    let encoded = after_heading
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    serde_json::from_str(encoded).ok()
}

fn queue_scheduling_facts(
    state: &AppState,
    session_id: &str,
    task_id: Option<&str>,
    workspace_strategy: WorkspaceStrategy,
) -> Result<QueueSchedulingFacts, ApiError> {
    let Some(task_id) = task_id else {
        return Ok(QueueSchedulingFacts {
            prerequisite_task_ids: Vec::new(),
            resolution: QueueResolutionUpdate::Preserve,
            conflicts: Vec::new(),
            conflict_coverage: None,
            reconcile_conflict_task_id: None,
        });
    };
    let state_manager = StateManager::new(state.storage.session_dir(session_id));
    let composition = state_manager
        .read_graph_composition_state()
        .map_err(|error| {
            ApiError::internal(format!(
                "Could not read the authoritative graph composition for task {task_id}: {error}"
            ))
        })?;
    let legacy_graph = if composition.is_none() {
        state_manager.read_work_graph().map_err(|error| {
            ApiError::internal(format!(
                "Could not read the authoritative work graph for task {task_id}: {error}"
            ))
        })?
    } else {
        None
    };
    let graph = composition
        .as_ref()
        .map(|state| &state.graph)
        .or(legacy_graph.as_ref());

    let (prerequisite_task_ids, resolution) = if let Some(graph) = graph {
        if graph.nodes.iter().any(|node| node.id == task_id) {
            (
                graph
                    .edges
                    .iter()
                    .filter(|edge| {
                        edge.kind == crate::orchestrator::work_graph::EdgeKind::DependsOn
                            && edge.target == task_id
                    })
                    .map(|edge| edge.source.clone())
                    .collect(),
                QueueResolutionUpdate::Resolved,
            )
        } else if graph
            .edges
            .iter()
            .any(|edge| edge.kind == crate::orchestrator::work_graph::EdgeKind::DependsOn)
        {
            (
                Vec::new(),
                QueueResolutionUpdate::ResolutionIncomplete {
                    task_id: task_id.to_string(),
                    reason: format!(
                        "explicit task {task_id} is absent from the authoritative dependency-constrained work graph"
                    ),
                },
            )
        } else {
            (
                Vec::new(),
                QueueResolutionUpdate::ResolutionIncomplete {
                    task_id: task_id.to_string(),
                    reason: format!(
                        "explicit task {task_id} is absent from the authoritative work graph"
                    ),
                },
            )
        }
    } else {
        (Vec::new(), QueueResolutionUpdate::Preserve)
    };

    let (conflicts, conflict_coverage, reconcile_conflict_task_id) = if let Some(composition) =
        composition.as_ref()
    {
        use crate::orchestrator::work_graph::codegraph::{
            conflicting_ready_tasks, ConflictDetectionState, ParallelConflictAction,
        };
        let projected = conflict_analysis_projection(
            state
                .queue_manager
                .project_queue_statuses(session_id, &composition.graph)
                .map_err(|error| ApiError::internal(error.to_string()))?,
        );
        let active_task_ids =
            crate::orchestrator::work_graph::review::checkpoint_aware_claimable_nodes(&projected);
        let report =
            conflicting_ready_tasks(&projected, &composition.codegraph, workspace_strategy);
        let globally_unresolved = &composition.codegraph.unresolved_task_ids;
        let coverage = QueueConflictCoverage {
            state: match (report.state, globally_unresolved.is_empty()) {
                (ConflictDetectionState::Disabled, _) => "disabled",
                (_, false) => "partial",
                (ConflictDetectionState::Complete, true) => "complete",
                (ConflictDetectionState::Partial, true) => "partial",
            }
            .to_string(),
            unresolved_task_ids: {
                let mut ids = globally_unresolved.clone();
                ids.extend(report.unresolved_ready_task_ids);
                ids.sort();
                ids.dedup();
                ids
            },
        };
        let conflicts = report
            .decisions
            .into_iter()
            .flat_map(|decision| {
                let action = match decision.action {
                    ParallelConflictAction::Serialize => QueueConflictAction::Serialize,
                    ParallelConflictAction::WorktreeIsolate => QueueConflictAction::WorktreeIsolate,
                };
                let forward = QueueConflictRow {
                    session_id: session_id.to_string(),
                    task_id: decision.first_task_id.clone(),
                    conflicting_task_id: decision.second_task_id.clone(),
                    action,
                    reason: decision.reason.clone(),
                };
                let reverse = QueueConflictRow {
                    session_id: session_id.to_string(),
                    task_id: decision.second_task_id,
                    conflicting_task_id: decision.first_task_id,
                    action,
                    reason: decision.reason,
                };
                [forward, reverse]
            })
            .collect();
        let reconcile_conflict_task_id = (coverage.state == "complete"
            && active_task_ids.iter().any(|active| active == task_id))
        .then(|| task_id.to_string());
        (conflicts, Some(coverage), reconcile_conflict_task_id)
    } else {
        (Vec::new(), None, None)
    };

    Ok(QueueSchedulingFacts {
        prerequisite_task_ids,
        resolution,
        conflicts,
        conflict_coverage,
        reconcile_conflict_task_id,
    })
}

/// Map a pre-spawn rejection to an accurate HTTP status (#175d).
///
/// A session that simply is not accepting workers right now is a conflict the
/// caller can act on, not an internal error — the old blanket 500 gave the Queen
/// nothing to work with.
/// Last portion of a CLI's captured output, sized for an API error payload (#207).
fn tail_for_api(output: &str) -> String {
    const MAX_BYTES: usize = 2000;
    let trimmed = output.trim();
    if trimmed.len() <= MAX_BYTES {
        return trimmed.to_string();
    }
    let mut start = trimmed.len() - MAX_BYTES;
    while !trimmed.is_char_boundary(start) {
        start += 1;
    }
    trimmed[start..].to_string()
}

fn add_worker_error_to_api(err: AddWorkerError) -> ApiError {
    match err {
        AddWorkerError::SessionNotFound(id) => {
            ApiError::not_found(format!("Session {} not found", id))
        }
        AddWorkerError::Rejected(rejection) => match rejection.reason {
            AddWorkerRejectionReason::StateNotAcceptingWorkers => {
                let mut details: HashMap<String, Value> = HashMap::new();
                details.insert("reason".to_string(), json!("session_state"));
                details.insert(
                    "current_state".to_string(),
                    json!(rejection.current_state.clone()),
                );
                ApiError::conflict_with_details(rejection.error, details)
            }
            AddWorkerRejectionReason::TierExceedsDispatchCeiling => {
                let mut details: HashMap<String, Value> = HashMap::new();
                details.insert("reason".to_string(), json!("tier_exceeds_dispatch_ceiling"));
                ApiError::conflict_with_details(rejection.error, details)
            }
            _ => ApiError::bad_request(rejection.error),
        },
    }
}

fn deserialize_optional_trimmed_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(value.and_then(|raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }))
}

/// Request to add a worker to a session
#[derive(Debug, Clone, Deserialize)]
pub struct AddWorkerRequest {
    /// Role type: backend, frontend, coherence, simplify, reviewer, resolver, tester, etc.
    pub role_type: String,
    /// Optional custom label for the worker
    pub label: Option<String>,
    /// Stable worker name
    #[serde(default, deserialize_with = "deserialize_optional_trimmed_string")]
    pub name: Option<String>,
    /// One-line task summary used for deterministic labels
    #[serde(default, deserialize_with = "deserialize_optional_trimmed_string")]
    pub description: Option<String>,
    /// CLI to use. Defaults to the session's configured principal CLI.
    pub cli: Option<String>,
    /// Model to use (optional)
    pub model: Option<String>,
    /// Optional reasoning/effort level (e.g. "low", "medium", "high", "xhigh").
    /// Mapped to provider-native flags via the preset catalogue when no preset id is given.
    #[serde(default, deserialize_with = "deserialize_optional_trimmed_string")]
    pub effort: Option<String>,
    /// Additional CLI flags. Omit to inherit the session principal flags; use [] to clear them.
    pub flags: Option<Vec<String>>,
    /// Initial task/prompt for the worker
    pub initial_task: Option<String>,
    /// Stable work-graph node ID. Explicit or null; never inferred from free-text task prose.
    #[serde(default)]
    pub task_id: Option<String>,
    /// Parent agent ID (defaults to Queen)
    pub parent_id: Option<String>,
}

/// Response after adding a worker
#[derive(Debug, Clone, Serialize)]
pub struct AddWorkerResponse {
    pub worker_id: String,
    pub role: String,
    pub cli: String,
    pub status: String,
    pub task_file: String,
}

/// Parse a 1-based principal slot reference (`P1`, `P2`, `worker-3`) into a 0-based index.
fn parse_principal_slot_index(binding: &str) -> Option<usize> {
    let trimmed = binding.trim();
    if let Some(rest) = trimmed
        .strip_prefix('P')
        .or_else(|| trimmed.strip_prefix('p'))
    {
        let index: usize = rest.parse().ok()?;
        return index.checked_sub(1);
    }
    let prefix = "worker-";
    if trimmed.get(..prefix.len())?.eq_ignore_ascii_case(prefix) {
        let index: usize = trimmed[prefix.len()..].parse().ok()?;
        return index.checked_sub(1);
    }
    None
}

fn binding_role_for_task<'a>(
    graph: Option<&'a TaskGraph>,
    task_id: Option<&str>,
) -> Option<&'a str> {
    let task_id = task_id?;
    let node = graph?.nodes.iter().find(|node| node.id == task_id)?;
    match &node.binding {
        BindingRef::Role(role) => Some(role),
        BindingRef::Zone(_) => None,
    }
}

/// Spawn resolution order 1-5 (handoff §5):
/// 1. Explicit request `cli`, `model`, `flags`
/// 2. Bound plan slot via `task_id` + `BindingRef::Role` -> `principal_slots`
/// 3. Session snapshot's role preference (`model_preferences_snapshot.roles`)
/// 4. Session principal (`default_principal_*` / legacy `default_cli`)
/// 5. Built-in default (`codex` / `CliRegistry::default_model("codex")`)
fn resolve_worker_cli_model_flags(
    requested_cli: Option<&str>,
    requested_model: Option<&str>,
    requested_flags: Option<&[String]>,
    role_type: &str,
    bound_role: Option<&str>,
    bound_slot: Option<&AgentConfig>,
    snapshot: Option<&crate::cli::model_preferences::ModelPreferencesSnapshot>,
    principal_defaults: Option<&AgentConfig>,
) -> (String, Option<String>, Vec<String>) {
    let mut base: Option<(String, Option<String>, Vec<String>)> = None;

    // Step 2: bound plan slot via task_id + BindingRef::Role
    if let Some(slot) = bound_slot {
        let model = slot
            .model
            .clone()
            .or_else(|| CliRegistry::default_model(&slot.cli).map(ToString::to_string));
        base = Some((slot.cli.clone(), model, slot.flags.clone()));
    }

    // Step 3: session snapshot role preference (never reads the live preference file)
    if base.is_none() {
        if let Some(snap) = snapshot {
            let role_candidate = bound_role
                .and_then(|role| snap.roles.get(role))
                .and_then(|entry| entry.resolved.as_ref())
                .or_else(|| {
                    snap.roles
                        .get(role_type)
                        .and_then(|entry| entry.resolved.as_ref())
                });
            if let Some(resolved) = role_candidate {
                base = Some((
                    resolved.cli.clone(),
                    Some(resolved.model.clone()),
                    resolved.flags.clone(),
                ));
            }
        }
    }

    // Step 4: session principal
    if base.is_none() {
        if let Some(defaults) = principal_defaults {
            base = Some((
                defaults.cli.clone(),
                defaults.model.clone(),
                defaults.flags.clone(),
            ));
        }
    }

    // Step 5: built-in default
    let (base_cli, base_model, base_flags) = base.unwrap_or_else(|| {
        (
            "codex".to_string(),
            CliRegistry::default_model("codex").map(ToString::to_string),
            Vec::new(),
        )
    });

    // Step 1: explicit request overrides
    let inherits_base = match requested_cli {
        None => true,
        Some(requested) => requested == base_cli.as_str(),
    };
    let cli = requested_cli
        .map(ToString::to_string)
        .unwrap_or(base_cli);
    let model = requested_model.map(ToString::to_string).or_else(|| {
        if inherits_base {
            base_model
        } else {
            CliRegistry::default_model(&cli).map(ToString::to_string)
        }
    });
    let flags = requested_flags
        .map(|flags| flags.to_vec())
        .unwrap_or_else(|| {
            if inherits_base {
                base_flags
            } else {
                Vec::new()
            }
        });

    (cli, model, flags)
}

/// POST /api/sessions/{id}/workers - Add a new worker to a session
pub async fn add_worker(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(req): Json<AddWorkerRequest>,
) -> Result<(StatusCode, Json<AddWorkerResponse>), ApiError> {
    validate_session_id(&session_id)?;

    let (principal_defaults, session, principal_slots, prefs_snapshot) = {
        let controller = state.session_controller.read();
        let defaults = controller.get_session_principal_defaults(&session_id);
        let session = controller.get_session(&session_id);
        let slots = controller.get_session_principal_slots(&session_id);
        let snapshot = controller.get_session_model_preferences_snapshot(&session_id);
        (defaults, session, slots, snapshot)
    };
    let principal_defaults = principal_defaults
        .ok_or_else(|| ApiError::not_found(format!("Session {} not found", session_id)))?;
    let session = session
        .ok_or_else(|| ApiError::not_found(format!("Session {} not found", session_id)))?;
    let principal_slots = principal_slots.map_err(|_| {
        ApiError::internal("Cannot read configured principal slots for this session")
    })?;
    let prefs_snapshot = prefs_snapshot.map_err(|_| {
        ApiError::internal(crate::session::SessionController::FROZEN_MODEL_PREFERENCES_UNAVAILABLE)
    })?;

    let graph = (req.task_id.is_some() || session.execution_policy.tier_policy.enabled)
        .then(|| read_tier_graph(&state, &session_id))
        .flatten();
    let bound_role = binding_role_for_task(graph.as_ref(), req.task_id.as_deref());
    let bound_slot = bound_role
        .and_then(parse_principal_slot_index)
        .and_then(|index| principal_slots.get(index));
    let (mut cli, mut model, mut flags) = resolve_worker_cli_model_flags(
        req.cli.as_deref(),
        req.model.as_deref(),
        req.flags.as_deref(),
        &req.role_type,
        bound_role,
        bound_slot,
        prefs_snapshot.as_ref(),
        Some(&principal_defaults),
    );
    validate_cli(&cli)?;
    let bound_selection = bound_slot
        .and(model.as_deref())
        .map(|m| (cli.as_str(), m, flags.as_slice()));
    let mut tier_execution = resolve_worker_execution_for_request(
        &state,
        &session,
        graph.as_ref(),
        &req,
        bound_selection,
    )?;
    if let Some(execution) = tier_execution.as_ref() {
        cli = execution.executed_as.provider.clone();
        model = Some(execution.executed_as.model.clone());
        flags = execution.executed_as.flags.clone();
    }
    validate_cli(&cli)?;
    let pinned_preset = req
        .effort
        .as_deref()
        .and_then(|_| resolve_pinned_preset(&session, bound_slot, tier_execution.as_ref()));
    apply_effort_to_launch_config(
        &cli,
        req.effort.as_deref(),
        req.model.as_deref(),
        req.flags.is_some(),
        pinned_preset.as_ref(),
        &mut model,
        &mut flags,
        &mut tier_execution,
    )?;
    let dispatch_tiers = tier_execution
        .as_ref()
        .map(|execution| (execution.parent_tier, execution.executed_as.tier));

    let AddWorkerRequest {
        role_type,
        label,
        name,
        description,
        initial_task,
        task_id,
        parent_id,
        ..
    } = req;

    // Build role
    let role_label = label.unwrap_or_else(|| {
        // Capitalize first letter of role_type
        let mut chars = role_type.chars();
        match chars.next() {
            None => role_type.clone(),
            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        }
    });

    let role = WorkerRole {
        role_type: role_type.clone(),
        label: role_label.clone(),
        default_cli: cli.clone(),
        prompt_template: Some(role_prompt_template(&role_type)),
        resolved_definition: None,
    };

    // Build config
    let config = AgentConfig {
        cli: cli.clone(),
        model,
        flags,
        label: Some(role_label.clone()),
        name,
        description,
        role: Some(role.clone()),
        initial_prompt: initial_task.clone(),
    };

    // #175(d): VALIDATE BEFORE CLAIMING. The queue row used to be enqueued and
    // claimed before the controller checked whether the session could accept a
    // worker at all, and no failure path released it. A single rejected spawn
    // therefore stranded the worker index permanently.
    //
    // The pre-check shares one implementation with the real check inside
    // `add_worker`, so they cannot drift, and the common rejection now creates no
    // queue row at all.
    let (reservation, workspace_strategy) = {
        let controller = state.session_controller.read();
        let workspace_strategy = controller
            .get_session(&session_id)
            .ok_or_else(|| ApiError::not_found(format!("Session {} not found", session_id)))?
            .execution_policy
            .workspace_strategy;
        let reservation = controller
            .reserve_add_worker(&session_id, &role, parent_id.as_deref(), dispatch_tiers)
            .map_err(add_worker_error_to_api)?;
        (reservation, workspace_strategy)
    };

    // #126/#212: enqueue + atomically claim the task BEFORE spawning. Explicit task IDs get a
    // stable queue identity independent of the current roster slot: a dependency-pending task
    // must not monopolize `worker-1` or let a later task claim its row with different config.
    // Legacy null task IDs retain the historical worker-id key. The winning claim atomically
    // rebinds a task-backed row to the current reservation's worker ID.
    let predicted_index = reservation.index;
    let predicted_worker_id = reservation.worker_id.clone();
    let queue_id = task_id.as_deref().map_or_else(
        || predicted_worker_id.clone(),
        |task_id| {
            format!(
                "task:{}",
                uuid::Uuid::new_v5(
                    &uuid::Uuid::NAMESPACE_URL,
                    format!("hive-manager:queue-task:{session_id}:{task_id}").as_bytes(),
                )
            )
        },
    );
    let queued_worker_id = if task_id.is_some() {
        format!("pending:{queue_id}")
    } else {
        predicted_worker_id.clone()
    };
    let mut payload = json!({
        "role_type": role_type,
        "cli": cli,
        "model": config.model,
        "flags": config.flags,
        "parent_id": parent_id,
        "initial_task": initial_task,
        "task_id": task_id,
    });
    if let Some(execution) = tier_execution.as_ref() {
        payload["executed_as"] = json!(execution.executed_as);
    }

    // Persisted graph state is the only dependency/conflict source. These facts are derived
    // before enqueue but never authorize a claim: the row and all materialized facts commit in
    // one transaction, then the single SQL UPDATE remains the sole decision boundary.
    let scheduling =
        queue_scheduling_facts(&state, &session_id, task_id.as_deref(), workspace_strategy)?;

    state
        .queue_manager
        .enqueue_worker_with_scheduling(
            &queue_id,
            &session_id,
            &queued_worker_id,
            &role_type,
            &cli,
            payload,
            task_id.clone(),
            &scheduling.prerequisite_task_ids,
            &scheduling.resolution,
            &scheduling.conflicts,
            scheduling.conflict_coverage.as_ref(),
            scheduling.reconcile_conflict_task_id.as_deref(),
        )
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let epoch = match state
        .queue_manager
        .claim_and_reserve_spawn(
            &queue_id,
            &session_id,
            &predicted_worker_id,
            task_id.as_deref(),
        )
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        ClaimOutcome::Claimed { epoch } => epoch,
        ClaimOutcome::ResolutionIncomplete { task_id, reason } => {
            let mut details: HashMap<String, Value> = HashMap::new();
            details.insert("worker_id".to_string(), json!(predicted_worker_id));
            details.insert("session_id".to_string(), json!(session_id));
            details.insert("reason".to_string(), json!("resolution_incomplete"));
            details.insert("task_id".to_string(), json!(task_id));
            details.insert("detail".to_string(), json!(reason));
            details.insert("retryable".to_string(), json!(true));
            return Err(ApiError::conflict_with_details(
                "The explicit plan task is not yet resolvable in the authoritative dependency graph",
                details,
            ));
        }
        ClaimOutcome::ConflictsPending { conflicts } => {
            let mut details: HashMap<String, Value> = HashMap::new();
            details.insert("worker_id".to_string(), json!(predicted_worker_id));
            details.insert("session_id".to_string(), json!(session_id));
            details.insert("reason".to_string(), json!("conflicts_pending"));
            details.insert(
                "blocking_task_ids".to_string(),
                json!(conflicts
                    .iter()
                    .map(|conflict| conflict.task_id.clone())
                    .collect::<Vec<_>>()),
            );
            details.insert(
                "conflict_reasons".to_string(),
                json!(conflicts
                    .iter()
                    .map(|conflict| conflict.reason.clone())
                    .collect::<Vec<_>>()),
            );
            details.insert("retryable".to_string(), json!(true));
            return Err(ApiError::conflict_with_details(
                "Worker is waiting for a conflicting serialized task to finish",
                details,
            ));
        }
        ClaimOutcome::DependenciesPending { task_ids } => {
            let mut details: HashMap<String, Value> = HashMap::new();
            details.insert("worker_id".to_string(), json!(predicted_worker_id));
            details.insert("session_id".to_string(), json!(session_id));
            details.insert("reason".to_string(), json!("dependencies_pending"));
            details.insert("blocking_task_ids".to_string(), json!(task_ids));
            details.insert("retryable".to_string(), json!(true));
            return Err(ApiError::conflict_with_details(
                format!(
                    "Worker {} is waiting for queue readiness",
                    predicted_worker_id
                ),
                details,
            ));
        }
        ClaimOutcome::AlreadyClaimed => {
            let mut details: HashMap<String, Value> = HashMap::new();
            details.insert("worker_id".to_string(), json!(predicted_worker_id));
            details.insert("session_id".to_string(), json!(session_id));
            details.insert("reason".to_string(), json!("already_claimed"));
            return Err(ApiError::conflict_with_details(
                format!(
                    "Worker {} is already claimed and running",
                    predicted_worker_id
                ),
                details,
            ));
        }
    };

    // Add worker through session controller. The parking_lot guard is scoped out
    // before the release await below — it is !Send and cannot cross an await.
    let add_result = {
        let controller = state.session_controller.write();
        controller.add_worker_for_plan_task(
            &session_id,
            config,
            role.clone(),
            parent_id,
            Some(reservation.index),
            task_id.as_deref(),
            dispatch_tiers,
        )
    };

    let agent_info = match add_result {
        Ok(agent_info) => {
            // The expensive worktree/PTY creation finished. Refresh and hand off only this
            // exact epoch/worker, then clear its in-process spawn reservation. A failed handoff
            // retains the marker (fail closed); returning the already-live worker is safer than
            // turning a diagnostic/storage race into an operator retry and double spawn.
            match state
                .queue_manager
                .complete_spawn_handoff(&queue_id, epoch, &predicted_worker_id)
            {
                Ok(true) => {}
                Ok(false) => tracing::error!(
                    queue_id = %queue_id,
                    worker_id = %predicted_worker_id,
                    epoch,
                    "spawn succeeded but its fenced queue handoff did not match; retaining the fail-closed reservation"
                ),
                Err(error) => tracing::error!(
                    queue_id = %queue_id,
                    worker_id = %predicted_worker_id,
                    epoch,
                    %error,
                    "spawn succeeded but its fenced queue handoff failed; retaining the fail-closed reservation"
                ),
            }
            agent_info
        }
        Err(err) => {
            // #175(d): EVERY failure after a won claim must release it. Otherwise
            // the index is stranded and no further worker can ever be spawned.
            match state
                .queue_manager
                .release_after_failed_spawn(&session_id, &predicted_worker_id, &queue_id, epoch)
                .await
            {
                Ok(ReleaseAfterFailure::Exhausted { attempts }) => {
                    let mut details: HashMap<String, Value> = HashMap::new();
                    details.insert("worker_id".to_string(), json!(predicted_worker_id));
                    details.insert("session_id".to_string(), json!(session_id));
                    details.insert("reason".to_string(), json!("spawn_failed"));
                    details.insert("attempts".to_string(), json!(attempts));
                    details.insert(
                        "recovery".to_string(),
                        json!(format!(
                            "POST /api/sessions/{}/workers/{}/release",
                            session_id, predicted_worker_id
                        )),
                    );
                    return Err(ApiError::conflict_with_details(
                        format!(
                            "Worker {} failed to spawn {} times and has been retired: {}",
                            predicted_worker_id, attempts, err
                        ),
                        details,
                    ));
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(
                    worker_id = %predicted_worker_id,
                    error = %e,
                    "failed to release the queue claim after a failed spawn"
                ),
            }

            let mut details: HashMap<String, Value> = HashMap::new();
            details.insert("worker_id".to_string(), json!(predicted_worker_id));
            details.insert("session_id".to_string(), json!(session_id));
            if err.starts_with("Worker index race") {
                details.insert("reason".to_string(), json!("index_raced"));
                return Err(ApiError::conflict_with_details(err, details));
            }
            return Err(ApiError::internal_with_details(err, details));
        }
    };

    // #207 fix 2: the spawn call returning is not evidence the worker is running. In the
    // field, codex processes died within moments of starting ("database is locked") while
    // the roster reported them Running for ~50 minutes. Hold the response until the
    // process has survived a short startup grace window; if it dies inside the window,
    // fail loudly with the CLI's own output and recover the slot in place.
    let startup_grace = Duration::from_millis(if cfg!(test) { 250 } else { 1500 });
    let startup_poll = Duration::from_millis(50);
    let started_at = std::time::Instant::now();
    let died_during_startup = loop {
        let alive = { state.pty_manager.read().is_alive(&agent_info.id) };
        if !alive {
            break true;
        }
        if started_at.elapsed() >= startup_grace {
            break false;
        }
        tokio::time::sleep(startup_poll).await;
    };

    if died_during_startup {
        // Give the reader thread a beat to drain the PTY's final bytes, then capture the
        // output BEFORE killing: kill() drops the session, and with it the only record of
        // why the CLI died.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let cli_output =
            { state.pty_manager.read().recent_output(&agent_info.id) }.unwrap_or_default();
        {
            let _ = state.pty_manager.read().kill(&agent_info.id);
        }

        #[cfg(test)]
        wait_for_startup_death_cleanup_test_hook(&agent_info.id).await;

        // Free the slot so a retry respawns worker-N in place instead of advancing the
        // index and orphaning the original branch/task-file paths.
        let slot_freed = {
            let controller = state.session_controller.read();
            match controller.discard_worker_slot(&session_id, &agent_info.id) {
                Ok(_) => true,
                Err(error) => {
                    tracing::warn!(
                        worker_id = %agent_info.id,
                        %error,
                        "failed to discard the dead worker's roster slot"
                    );
                    false
                }
            }
        };

        let mut details: HashMap<String, Value> = HashMap::new();
        details.insert("worker_id".to_string(), json!(predicted_worker_id));
        details.insert("session_id".to_string(), json!(session_id));
        details.insert("reason".to_string(), json!("failed_to_start"));
        details.insert("slot_freed".to_string(), json!(slot_freed));
        details.insert("cli_output".to_string(), json!(tail_for_api(&cli_output)));

        match state
            .queue_manager
            .release_after_failed_spawn(&session_id, &predicted_worker_id, &queue_id, epoch)
            .await
        {
            Ok(ReleaseAfterFailure::Exhausted { attempts }) => {
                details.insert("attempts".to_string(), json!(attempts));
                return Err(ApiError::conflict_with_details(
                    format!(
                        "Worker {} failed to start {} times and has been retired",
                        predicted_worker_id, attempts
                    ),
                    details,
                ));
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(
                worker_id = %predicted_worker_id,
                error = %e,
                "failed to release the queue claim after a startup death"
            ),
        }

        return Err(ApiError::internal_with_details(
            if slot_freed {
                format!(
                    "Worker {} spawned but its process died during startup; the slot has \
                     been freed for an in-place retry",
                    predicted_worker_id
                )
            } else {
                format!(
                    "Worker {} spawned but its process died during startup; its roster \
                     slot could NOT be freed, so an in-place retry is not yet possible",
                    predicted_worker_id
                )
            },
            details,
        ));
    }

    // From here to the response there must be NO fallible early return: the PTY
    // is live, and releasing the claim past this point is a double-spawn vector.
    let (worker_id, worker_index) = {
        // Extract worker index from ID (format: session-id-worker-N)
        let index = agent_info
            .id
            .rsplit('-')
            .next()
            .and_then(|s| s.parse::<u8>().ok())
            .unwrap_or(predicted_index);
        (agent_info.id, index)
    };

    // Update workers.md file
    let session_path = state.storage.session_dir(&session_id);
    let state_manager = StateManager::new(session_path.clone());

    // Get all current workers and update the file
    {
        let controller = state.session_controller.read();
        if let Some(session) = controller.get_session(&session_id) {
            let workers: Vec<WorkerStateInfo> = session
                .agents
                .iter()
                .filter(|a| matches!(a.role, AgentRole::Worker { .. }))
                .map(|a| WorkerStateInfo {
                    id: a.id.clone(),
                    role: a.config.role.clone().unwrap_or_default(),
                    cli: a.config.cli.clone(),
                    status: format!("{:?}", a.status),
                    current_task: None,
                    last_update: chrono::Utc::now(),
                    last_heartbeat: None,
                })
                .collect();

            let _ = state_manager.update_workers_file(&workers);
        }
    }

    // Notify Queen about new worker
    let queen_id = format!("{}-queen", session_id);
    let worker_state = WorkerStateInfo {
        id: worker_id.clone(),
        role: role.clone(),
        cli: cli.clone(),
        status: "Running".to_string(),
        current_task: None,
        last_update: chrono::Utc::now(),
        last_heartbeat: None,
    };

    let _ = state.injection_manager.read().notify_queen_worker_added(
        &session_id,
        &queen_id,
        &worker_state,
    );

    let task_file = {
        let controller = state.session_controller.read();
        let session = controller
            .get_session(&session_id)
            .ok_or_else(|| ApiError::not_found(format!("Session {} not found", session_id)))?;
        SessionController::task_file_path_for_session_worker(&session, worker_index as usize)
            .map_err(ApiError::internal)?
            .to_string_lossy()
            .to_string()
    };

    Ok((
        StatusCode::CREATED,
        Json(AddWorkerResponse {
            worker_id,
            role: role_label,
            cli,
            status: "Running".to_string(),
            task_file,
        }),
    ))
}

/// POST /api/sessions/{id}/workers/{worker_id}/release
///
/// #175(e): recover a durable queue claim whose worker never made it onto the
/// roster. Before this there was no API at all — a leaked claim capped the
/// session permanently and only a backend restart cleared it.
///
/// Deliberately narrow: it releases the CLAIM, never the worker. It does not
/// touch the roster (which keeps the worker-index allocator monotone), does not
/// kill a PTY, and refuses outright if the worker is actually rostered — that
/// case belongs to `DELETE /api/sessions/{id}/agents/{agent_id}`.
pub async fn release_worker(
    State(state): State<Arc<AppState>>,
    Path((session_id, worker_id)): Path<(String, String)>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    validate_session_id(&session_id)?;
    super::validate_agent_id(&worker_id)?;

    // Claim-and-register and this entire roster-preparation + durable-release sequence share
    // one QueueManager mutex. A deny-only precheck would be TOCTOU: a new spawn reservation
    // could appear after the check but before the dead roster slot was discarded.
    let guarded = state
        .queue_manager
        .release_claim_with_preparation(&session_id, &worker_id, || {
            let (rostered, is_worker_slot, live_pty) = {
                let controller = state.session_controller.read();
                let session = controller.get_session(&session_id).ok_or_else(|| {
                    ApiError::not_found(format!("Session {} not found", session_id))
                })?;
                let rostered_agent = session.agents.iter().find(|a| a.id == worker_id);
                let rostered = rostered_agent.is_some();
                let is_worker_slot = rostered_agent
                    .map(|a| matches!(a.role, AgentRole::Worker { .. }))
                    .unwrap_or(false);
                let live_pty = state.pty_manager.read().is_alive(&worker_id);
                (rostered, is_worker_slot, live_pty)
            };

            // #207 fix 4: for worker slots, refusal requires a live process rather than mere
            // roster membership. Non-worker roster members keep unconditional refusal.
            if rostered && (live_pty || !is_worker_slot) {
                let mut details: HashMap<String, Value> = HashMap::new();
                details.insert("reason".to_string(), json!("rostered"));
                details.insert("worker_id".to_string(), json!(worker_id));
                return Err(ApiError::conflict_with_details(
                    format!(
                        "Worker {} is a live member of this session. Releasing its claim would strand \
                         the queue row. Use DELETE /api/sessions/{}/agents/{} to stop the agent instead.",
                        worker_id, session_id, worker_id
                    ),
                    details,
                ));
            }
            if live_pty {
                let mut details: HashMap<String, Value> = HashMap::new();
                details.insert("reason".to_string(), json!("live_pty"));
                details.insert("worker_id".to_string(), json!(worker_id));
                return Err(ApiError::conflict_with_details(
                    format!(
                        "Worker {} still has a live PTY; refusing to release its claim",
                        worker_id
                    ),
                    details,
                ));
            }

            // Rostered but dead: discard its slot before releasing the queue row. The manager
            // guard prevents a replacement claim from registering until both actions finish.
            if rostered {
                let discard = {
                    let controller = state.session_controller.read();
                    controller.discard_worker_slot(&session_id, &worker_id)
                };
                if let Err(error) = discard {
                    let mut details: HashMap<String, Value> = HashMap::new();
                    details.insert("reason".to_string(), json!("slot_has_work"));
                    details.insert("worker_id".to_string(), json!(worker_id));
                    return Err(ApiError::conflict_with_details(error, details));
                }
            }
            Ok(rostered)
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let (discarded_rostered_slot, outcome) = match guarded {
        GuardedRelease::SpawnInFlight(reservation) => {
            let mut details: HashMap<String, Value> = HashMap::new();
            details.insert("reason".to_string(), json!("spawn_in_flight"));
            details.insert("worker_id".to_string(), json!(worker_id));
            details.insert("queue_id".to_string(), json!(reservation.queue_id));
            details.insert("epoch".to_string(), json!(reservation.epoch));
            details.insert("retryable".to_string(), json!(true));
            return Err(ApiError::conflict_with_details(
                "The worker claim is still constructing its worktree/PTY; release is denied until handoff",
                details,
            ));
        }
        GuardedRelease::PreparationFailed(error) => return Err(error),
        GuardedRelease::Complete { prepared, outcome } => (prepared, outcome),
    };

    match outcome {
        ReleaseOutcome::Released { previous } => Ok((
            StatusCode::OK,
            Json(json!({
                "session_id": session_id,
                "worker_id": worker_id,
                "released": true,
                "previous_status": previous.as_tag(),
                "new_status": "queued",
                "discarded_rostered_slot": discarded_rostered_slot,
            })),
        )),
        ReleaseOutcome::AlreadyQueued => Ok((
            StatusCode::OK,
            Json(json!({
                "session_id": session_id,
                "worker_id": worker_id,
                "released": false,
                "previous_status": "queued",
                "new_status": "queued",
                "discarded_rostered_slot": discarded_rostered_slot,
            })),
        )),
        ReleaseOutcome::SpawnInFlight { epoch } => {
            let mut details: HashMap<String, Value> = HashMap::new();
            details.insert("reason".to_string(), json!("spawn_in_flight"));
            details.insert("worker_id".to_string(), json!(worker_id));
            details.insert("epoch".to_string(), json!(epoch));
            details.insert("retryable".to_string(), json!(true));
            Err(ApiError::conflict_with_details(
                "The worker claim is still constructing its worktree/PTY; release is denied until handoff",
                details,
            ))
        }
        ReleaseOutcome::Terminal { status } => Ok((
            StatusCode::OK,
            Json(json!({
                "session_id": session_id,
                "worker_id": worker_id,
                "released": false,
                "previous_status": status.as_tag(),
                "new_status": status.as_tag(),
                "discarded_rostered_slot": discarded_rostered_slot,
            })),
        )),
        // Launch-time workers predate the durable queue and have no row; if we just
        // discarded such a worker's dead slot, that recovery is the meaningful outcome
        // and deserves a 200, not a 404 (#207).
        ReleaseOutcome::NoRow if discarded_rostered_slot => Ok((
            StatusCode::OK,
            Json(json!({
                "session_id": session_id,
                "worker_id": worker_id,
                "released": false,
                "previous_status": "none",
                "new_status": "none",
                "discarded_rostered_slot": true,
            })),
        )),
        ReleaseOutcome::NoRow => Err(ApiError::not_found(format!(
            "No queue row for worker {} in session {}",
            worker_id, session_id
        ))),
    }
}

/// GET /api/sessions/{id}/workers - List workers in a session
pub async fn list_workers(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    validate_session_id(&session_id)?;

    // The durable queue is authoritative for task-backed scheduling. A startup-death release
    // can outlive failed roster cleanup, so project only the exact dead task-backed roster entry
    // away once its row is durably queued under the canonical pending binding.
    let queue = state
        .queue_manager
        .queue_snapshot(&session_id)
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let released_pending_task_ids: HashSet<String> = queue
        .rows
        .iter()
        .filter(|row| {
            row.status == QueueStatus::Queued
                && row.task_id.is_some()
                && row.worker_id == format!("pending:{}", row.id)
        })
        .filter_map(|row| row.task_id.clone())
        .collect();

    let controller = state.session_controller.read();

    let session = controller
        .get_session(&session_id)
        .ok_or_else(|| ApiError::not_found(format!("Session {} not found", session_id)))?;
    drop(controller);

    let mut workers = Vec::new();
    for agent in session
        .agents
        .iter()
        .filter(|agent| matches!(agent.role, AgentRole::Worker { .. }))
    {
        let index = agent.id.rsplit('-').next().unwrap_or("0");
        let task_file = SessionController::task_file_path_for_session_worker(
            &session,
            index.parse::<usize>().unwrap_or(0),
        )
        .map_err(ApiError::internal)?;
        let released_task_id = if matches!(&agent.status, AgentStatus::Running) {
            plan_task_id_from_task_file(&task_file)
                .filter(|task_id| released_pending_task_ids.contains(task_id))
        } else {
            None
        };
        if let Some(task_id) =
            released_task_id.filter(|_| !state.pty_manager.read().is_alive(&agent.id))
        {
            tracing::warn!(
                session_id = %session_id,
                worker_id = %agent.id,
                task_id = %task_id,
                "suppressed dead roster entry after its task-backed queue row was released"
            );
            continue;
        }
        workers.push(json!({
            "id": agent.id,
            "role": agent.config.role.as_ref().map(|role| &role.label).unwrap_or(&"Worker".to_string()),
            "cli": agent.config.cli,
            "status": format!("{:?}", agent.status),
            "work_state": agent.work_state.unwrap_or_default(),
            "latest_input_at": state.session_controller.read().latest_input_at(&session_id, &agent.id)
                .map(|at| at.to_rfc3339()),
            "task_file": task_file.to_string_lossy().to_string()
        }));
    }

    Ok(Json(json!({
        "session_id": session_id,
        "workers": workers,
        "count": workers.len()
    })))
}

/// Analytical graph for conflict materialization: tasks claimable now plus peers already
/// running. A running task already passed readiness when it was claimed, so its incoming
/// dependency edges are dropped here; otherwise a prerequisite that later projects as
/// `Failed` (an exhausted queue row) would remove a live peer from conflict analysis and
/// let reconciliation delete its `serialize` edge. This never affects the SQL claim decision.
fn conflict_analysis_projection(mut projected: TaskGraph) -> TaskGraph {
    use crate::orchestrator::work_graph::{EdgeKind, NodeStatus};
    let running: HashSet<String> = projected
        .nodes
        .iter()
        .filter(|node| node.status == NodeStatus::Running)
        .map(|node| node.id.clone())
        .collect();
    projected
        .edges
        .retain(|edge| !(edge.kind == EdgeKind::DependsOn && running.contains(&edge.target)));
    for node in &mut projected.nodes {
        if node.status == NodeStatus::Running {
            node.status = NodeStatus::Ready;
        }
    }
    projected
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::InjectionManager;
    use crate::domain::HiveExecutionPolicy;
    use crate::events::EventBus;
    use crate::orchestrator::work_graph::{
        BindingRef, CompositeExpansion, NodeContract, NodeStatus, WorkNode,
    };
    use crate::pty::{AgentStatus, PtyManager};
    use crate::session::{AgentInfo, AuthStrategy, SessionState, SessionType};
    use crate::storage::{ApplicationStateDb, QueueRepo, SessionStorage};
    use chrono::Utc;
    use parking_lot::RwLock;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Arc;
    use tempfile::TempDir;

    fn enabled_policy() -> TierPolicy {
        let ladder = crate::cli::tier_ladder::embedded_resolved_tier_ladder();
        let mut policy = TierPolicy {
            enabled: true,
            ..TierPolicy::default()
        };
        policy.ladder.insert("claude".to_string(), ladder.clone());
        policy.ladder.insert("codex".to_string(), ladder);
        policy
    }

    fn node(id: &str, kind: NodeKind, tier: TaskTier) -> WorkNode {
        WorkNode::new(
            id,
            kind,
            id,
            NodeContract::default(),
            BindingRef::Role("backend".to_string()),
            NodeStatus::Ready,
        )
        .with_tier(tier)
    }

    #[test]
    fn running_peer_with_failed_prerequisite_stays_in_conflict_analysis() {
        use crate::orchestrator::work_graph::review::checkpoint_aware_claimable_nodes;
        use crate::orchestrator::work_graph::{EdgeKind, EdgeProvenance, WorkEdge};
        let mut prerequisite = node("T0", NodeKind::Task, TaskTier::Medium);
        prerequisite.status = NodeStatus::Failed;
        let mut running = node("T1", NodeKind::Task, TaskTier::Medium);
        running.status = NodeStatus::Running;
        let ready = node("T2", NodeKind::Task, TaskTier::Medium);
        // A queued dependent of the same failed prerequisite must stay excluded.
        let blocked = node("T3", NodeKind::Task, TaskTier::Medium);
        let graph = TaskGraph::new(
            vec![prerequisite, running, ready, blocked],
            vec![
                WorkEdge::new("T0", "T1", EdgeKind::DependsOn, EdgeProvenance::Planner),
                WorkEdge::new("T0", "T3", EdgeKind::DependsOn, EdgeProvenance::Planner),
            ],
        );
        let projected = conflict_analysis_projection(graph);
        assert_eq!(checkpoint_aware_claimable_nodes(&projected), vec!["T1", "T2"]);
    }

    fn worker_parent() -> AgentRole {
        AgentRole::Worker {
            index: 1,
            parent: Some("session-queen".to_string()),
        }
    }

    fn test_app_state() -> (TempDir, Arc<AppState>) {
        let directory = TempDir::new().unwrap();
        let storage =
            Arc::new(SessionStorage::new_with_base(directory.path().to_path_buf()).unwrap());
        let config = Arc::new(tokio::sync::RwLock::new(storage.load_config().unwrap()));
        let pty_manager = Arc::new(RwLock::new(PtyManager::new()));
        let session_controller = Arc::new(RwLock::new(SessionController::new(Arc::clone(
            &pty_manager,
        ))));
        session_controller.write().set_storage(Arc::clone(&storage));
        let injection_manager = Arc::new(RwLock::new(InjectionManager::new(
            Arc::clone(&pty_manager),
            SessionStorage::new_with_base(directory.path().to_path_buf()).unwrap(),
        )));
        let event_bus = EventBus::new(storage.base_dir().clone());
        let app_state_db = Arc::new(ApplicationStateDb::open(storage.base_dir()).unwrap());
        let queue_repo = Arc::new(QueueRepo::new(Arc::clone(&app_state_db)));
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
        (directory, state)
    }

    #[tokio::test]
    async fn parent_binding_prefers_queue_then_falls_back_to_assignment() {
        let (_directory, state) = test_app_state();
        let session_id = "tier-parent-binding";
        let state_manager = StateManager::new(state.storage.session_dir(session_id));
        state_manager
            .record_assignment(
                "queue-parent",
                "assignment",
                Some("assignment-task".to_string()),
            )
            .unwrap();
        state_manager
            .record_assignment(
                "assignment-parent",
                "assignment",
                Some("fallback-task".to_string()),
            )
            .unwrap();
        state
            .queue_manager
            .enqueue_worker(
                "queue-row",
                session_id,
                "queue-parent",
                "backend",
                "codex",
                json!({}),
                Some("queue-task".to_string()),
            )
            .await
            .unwrap();

        assert_eq!(
            parent_plan_task_id(&state, session_id, "queue-parent").as_deref(),
            Some("queue-task")
        );
        assert_eq!(
            parent_plan_task_id(&state, session_id, "assignment-parent").as_deref(),
            Some("fallback-task")
        );
    }

    #[test]
    fn codex_low_node_resolves_terra_with_medium_effort() {
        let graph = TaskGraph::new(
            vec![
                node("parent", NodeKind::Task, TaskTier::Medium),
                node("target", NodeKind::Task, TaskTier::Low),
            ],
            Vec::new(),
        );
        let resolved = resolve_worker_execution(
            &enabled_policy(),
            "codex",
            &worker_parent(),
            Some(&graph),
            Some("parent"),
            Some("target"),
            None,
            None,
        )
        .unwrap();

        assert_eq!(resolved.executed_as.tier, TaskTier::Low);
        assert_eq!(resolved.executed_as.model, "gpt-6-luna");
        assert_eq!(
            resolved.executed_as.flags,
            ["-c", "model_reasoning_effort=\"medium\""]
        );
        assert_eq!(resolved.executed_as.source, TierResolutionSource::Node);
    }

    #[test]
    fn claude_low_node_resolves_haiku() {
        let graph = TaskGraph::new(
            vec![
                node("parent", NodeKind::Task, TaskTier::Medium),
                node("target", NodeKind::Task, TaskTier::Low),
            ],
            Vec::new(),
        );
        let resolved = resolve_worker_execution(
            &enabled_policy(),
            "claude",
            &worker_parent(),
            Some(&graph),
            Some("parent"),
            Some("target"),
            None,
            None,
        )
        .unwrap();

        assert_eq!(resolved.executed_as.model, "claude-haiku-5-5");
        assert!(resolved.executed_as.flags.is_empty());
    }

    #[test]
    fn unsupported_provider_and_disabled_policy_are_no_ops() {
        let graph = TaskGraph::new(
            vec![node("target", NodeKind::Task, TaskTier::Low)],
            Vec::new(),
        );
        let mut unsupported = enabled_policy();
        unsupported.ladder.insert(
            "cursor".to_string(),
            crate::cli::tier_ladder::embedded_resolved_tier_ladder(),
        );
        assert!(resolve_worker_execution(
            &unsupported,
            "cursor",
            &AgentRole::Queen,
            Some(&graph),
            None,
            Some("target"),
            None,
            None,
        )
        .is_none());

        let disabled = TierPolicy::default();
        assert!(resolve_worker_execution(
            &disabled,
            "codex",
            &AgentRole::Queen,
            Some(&graph),
            None,
            Some("target"),
            None,
            None,
        )
        .is_none());
    }

    #[test]
    fn orchestration_parent_is_critical_and_unbound_coding_parent_records_fallback() {
        let graph = TaskGraph::new(
            vec![
                node("parent", NodeKind::Task, TaskTier::Low),
                node("target", NodeKind::Task, TaskTier::Low),
            ],
            Vec::new(),
        );
        let orchestration = resolve_worker_execution(
            &enabled_policy(),
            "codex",
            &AgentRole::Planner { index: 1 },
            Some(&graph),
            Some("parent"),
            Some("target"),
            None,
            None,
        )
        .unwrap();
        assert_eq!(orchestration.parent_tier, TaskTier::Critical);
        assert_eq!(orchestration.executed_as.source, TierResolutionSource::Node);

        let coding = resolve_worker_execution(
            &enabled_policy(),
            "codex",
            &worker_parent(),
            Some(&graph),
            Some("missing-parent"),
            Some("target"),
            None,
            None,
        )
        .unwrap();
        assert_eq!(coding.parent_tier, TaskTier::Medium);
        assert_eq!(coding.executed_as.source, TierResolutionSource::Fallback);
    }

    #[test]
    fn review_lens_uses_target_tier_and_review_floor() {
        let mut review = node("review", NodeKind::Review, TaskTier::Medium);
        review.expansion = Some(CompositeExpansion {
            template: MULTI_LENS_REVIEW_TEMPLATE.to_string(),
            parameters: BTreeMap::from([("target".to_string(), "target".to_string())]),
        });
        let graph = TaskGraph::new(
            vec![
                node("parent", NodeKind::Task, TaskTier::Critical),
                node("target", NodeKind::Task, TaskTier::Low),
                review,
            ],
            Vec::new(),
        );
        let resolved = resolve_worker_execution(
            &enabled_policy(),
            "codex",
            &worker_parent(),
            Some(&graph),
            Some("parent"),
            Some("review"),
            None,
            None,
        )
        .unwrap();

        assert_eq!(resolved.executed_as.tier, TaskTier::High);
        assert_eq!(resolved.executed_as.model, "gpt-6.2-sol");
        assert_eq!(
            resolved.executed_as.flags,
            ["-c", "model_reasoning_effort=\"xhigh\""]
        );
        assert_eq!(resolved.executed_as.source, TierResolutionSource::Node);
    }

    #[test]
    fn dangling_review_target_uses_floor_and_records_fallback() {
        let mut review = node("review", NodeKind::Review, TaskTier::Low);
        review.expansion = Some(CompositeExpansion {
            template: MULTI_LENS_REVIEW_TEMPLATE.to_string(),
            parameters: BTreeMap::from([("target".to_string(), "missing".to_string())]),
        });
        let graph = TaskGraph::new(
            vec![node("parent", NodeKind::Task, TaskTier::Critical), review],
            Vec::new(),
        );
        let resolved = resolve_worker_execution(
            &enabled_policy(),
            "codex",
            &worker_parent(),
            Some(&graph),
            Some("parent"),
            Some("review"),
            None,
            None,
        )
        .unwrap();

        assert_eq!(resolved.executed_as.tier, TaskTier::High);
        assert_eq!(resolved.executed_as.source, TierResolutionSource::Fallback);
    }

    #[test]
    fn explicit_model_and_flags_win_and_record_override() {
        let graph = TaskGraph::new(
            vec![
                node("parent", NodeKind::Task, TaskTier::High),
                node("target", NodeKind::Task, TaskTier::Low),
            ],
            Vec::new(),
        );
        let flags = vec!["--custom".to_string()];
        let resolved = resolve_worker_execution(
            &enabled_policy(),
            "codex",
            &worker_parent(),
            Some(&graph),
            Some("parent"),
            Some("target"),
            Some("requested-model"),
            Some(&flags),
        )
        .unwrap();

        assert_eq!(resolved.executed_as.model, "requested-model");
        assert_eq!(resolved.executed_as.flags, flags);
        assert_eq!(resolved.executed_as.source, TierResolutionSource::Override);
    }

    fn ceiling_session(enabled: bool) -> Session {
        let now = Utc::now();
        let mut execution_policy = HiveExecutionPolicy::default();
        execution_policy.tier_policy.enabled = enabled;
        Session {
            id: "session".to_string(),
            name: None,
            color: None,
            session_type: SessionType::Hive { worker_count: 1 },
            project_path: PathBuf::from("."),
            state: SessionState::Running,
            created_at: now,
            last_activity_at: now,
            agents: vec![AgentInfo {
                work_state: None,
                transcript_spawned_at: None,
                provider_session_id: None,
                transcript_session_id: None,
                id: "parent".to_string(),
                role: worker_parent(),
                status: AgentStatus::Running,
                config: AgentConfig {
                    cli: "codex".to_string(),
                    ..AgentConfig::default()
                },
                parent_id: Some("session-queen".to_string()),
                role_definition_id: None,
                role_definition_version: None,
                commit_sha: None,
                base_commit_sha: None,
            }],
            default_cli: "codex".to_string(),
            default_model: None,
            default_principal_cli: None,
            default_principal_model: None,
            default_principal_flags: Vec::new(),
            execution_policy,
            qa_workers: Vec::new(),
            max_qa_iterations: 3,
            qa_timeout_secs: 300,
            qa_inconclusive_at: None,
            auth_strategy: AuthStrategy::default(),
            worktree_path: None,
            worktree_branch: None,
            no_git: false,
            agent_resume_report: Vec::new(),
            resume_report: None,
        }
    }

    #[tokio::test]
    async fn work_state_is_separate_from_workers_process_status_and_roster() {
        let (directory, state) = test_app_state();
        let mut session = ceiling_session(false);
        session.project_path = directory.path().to_path_buf();
        session.no_git = true;
        session.agents[0].id = "session-worker-1".into();
        state.pty_manager.read().create_session(
            session.agents[0].id.clone(), session.agents[0].role.clone(),
            "fixture-cli", &[], None, 80, 24).unwrap();
        state.session_controller.read().insert_test_session(session);
        state.session_controller.read().update_heartbeat(
            "session", "session-worker-1", "completed", Some("Finished fixture work")).unwrap();

        let Json(response) = list_workers(State(Arc::clone(&state)), Path("session".into()))
            .await.unwrap_or_else(|error| panic!("worker list failed: {}", error.message));
        assert_eq!(response["workers"][0]["status"], "Running", "ruling 6 preserves process truth");
        assert_eq!(response["workers"][0]["work_state"], "finished");
        let roster = state.session_controller.read().get_session("session").unwrap();
        assert_eq!(serde_json::to_value(&roster.agents[0]).unwrap()["work_state"], "finished");

        let submitted = chrono::Utc::now();
        {
            let controller = state.session_controller.read();
            controller.record_injection_submission("session", "session-worker-1", submitted, true).unwrap();
            controller.record_injection_delivery("session", "session-worker-1", submitted,
                &crate::delivery::Delivery::confirmed("fixture-turn".into())).unwrap();
            assert_eq!(controller.get_session("session").unwrap().agents[0].work_state,
                Some(crate::session::work_state::WorkState::Working));
        }
        let Json(response) = list_workers(State(state.clone()), Path("session".into())).await
            .unwrap_or_else(|error| panic!("worker list failed: {}", error.message));
        assert_eq!(response["workers"][0]["work_state"], "working");
        assert_eq!(response["workers"][0]["latest_input_at"], submitted.to_rfc3339());

        // Same ID, different process: the predecessor's completed heartbeat is not proof.
        state.pty_manager.read().kill("session-worker-1").unwrap();
        state.pty_manager.read().create_session("session-worker-1".into(),
            roster.agents[0].role.clone(), "fixture-cli", &[], None, 80, 24).unwrap();
        let Json(response) = list_workers(State(Arc::clone(&state)), Path("session".into()))
            .await.unwrap_or_else(|error| panic!("worker list failed: {}", error.message));
        assert_eq!(response["workers"][0]["status"], "Running");
        assert_eq!(response["workers"][0]["work_state"], "working");
        assert!(response["workers"][0]["latest_input_at"].is_null());
    }

    #[test]
    fn dispatch_ceiling_rejection_maps_to_409() {
        let rejection = SessionController::check_add_worker_preconditions(
            &ceiling_session(true),
            &WorkerRole::default(),
            Some("parent"),
            Some((TaskTier::Medium, TaskTier::High)),
        )
        .unwrap_err();
        let error = add_worker_error_to_api(AddWorkerError::Rejected(rejection));

        assert_eq!(error.status, StatusCode::CONFLICT);
        assert_eq!(
            error.details.as_ref().unwrap()["reason"],
            "tier_exceeds_dispatch_ceiling"
        );
    }

    #[test]
    fn disabled_policy_ignores_dispatch_tier_tuple() {
        let mut session = ceiling_session(false);
        session.agents[0].role = AgentRole::Queen;
        assert!(SessionController::check_add_worker_preconditions(
            &session,
            &WorkerRole::default(),
            Some("parent"),
            Some((TaskTier::Medium, TaskTier::High)),
        )
        .is_ok());
    }

    #[test]
    fn disabled_policy_preserves_legacy_worker_parent_rejection() {
        let rejection = SessionController::check_add_worker_preconditions(
            &ceiling_session(false),
            &WorkerRole::default(),
            Some("parent"),
            None,
        )
        .unwrap_err();

        assert_eq!(
            rejection.reason,
            AddWorkerRejectionReason::ParentCannotParent
        );
    }

    #[test]
    fn worker_parent_requires_resolved_dispatch_context() {
        let rejection = SessionController::check_add_worker_preconditions(
            &ceiling_session(true),
            &WorkerRole::default(),
            Some("parent"),
            None,
        )
        .unwrap_err();

        assert_eq!(
            rejection.reason,
            AddWorkerRejectionReason::ParentCannotParent
        );
    }

    #[tokio::test]
    async fn bespoke_2_mid_hive_preference_file_edit_does_not_move_spawn() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;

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
                "bespoke 2 fixture",
            ],
        ] {
            let output = std::process::Command::new("git")
                .args(&args)
                .current_dir(project.path())
                .output()
                .unwrap();
            assert!(output.status.success());
        }

        let storage_root = tempfile::tempdir().unwrap();
        let pref_dir = tempfile::tempdir().unwrap();
        let pref_path = pref_dir.path().join("model-preferences.json");
        let initial_prefs = r#"{
  "schema_version": 1,
  "updated": "2026-11-28",
  "roles": {
    "master_planner": { "prefer": [ { "cli": "claude", "model": "opus", "effort": "high" } ] },
    "queen": { "prefer": [ { "cli": "claude", "model": "opus", "effort": "high" } ] },
    "principal_design": { "prefer": [ { "cli": "antigravity", "model": "gemini-4-neon-high", "effort": "high" } ] },
    "principal_mechanical_or_large": { "prefer": [ { "cli": "antigravity", "model": "gemini-pro-orchestrator", "effort": "high" } ] }
  },
  "never": []
}"#;
        std::fs::write(&pref_path, initial_prefs).unwrap();

        let (app, controller, _storage) =
            crate::http::tests::setup_test_app_with_controller_at(storage_root.path().to_path_buf())
                .await;
        controller
            .read()
            .set_model_preferences_path_override(Some(pref_path.clone()));

        let create_body = serde_json::json!({
            "project_path": project.path().to_string_lossy(),
            "mode": "hive",
            "objective": "Bespoke 2 snapshot immutability test",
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
                    .body(Body::from(create_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_resp.status(), StatusCode::CREATED);
        let create_bytes = axum::body::to_bytes(create_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let created: Value = serde_json::from_slice(&create_bytes).unwrap();
        let session_id = created["session_id"].as_str().unwrap().to_string();

        // Mutate the live preference file AFTER session creation.
        let edited_prefs = r#"{
  "schema_version": 1,
  "updated": "2026-11-29",
  "roles": {
    "master_planner": { "prefer": [ { "cli": "claude", "model": "opus", "effort": "high" } ] },
    "queen": { "prefer": [ { "cli": "claude", "model": "opus", "effort": "high" } ] },
    "principal_design": { "prefer": [ { "cli": "codex", "model": "gpt-6.2-sol", "effort": "high" } ] },
    "principal_mechanical_or_large": { "prefer": [ { "cli": "codex", "model": "gpt-6.2-sol", "effort": "medium" } ] }
  },
  "never": []
}"#;
        std::fs::write(&pref_path, edited_prefs).unwrap();

        // Confirm the live file genuinely changed so this test cannot pass vacuously.
        let live = controller.read().resolve_live_model_preferences();
        assert_eq!(
            live.roles["principal_mechanical_or_large"]
                .resolved
                .as_ref()
                .unwrap()
                .cli,
            "codex"
        );

        // Spawn a worker for principal_mechanical_or_large with no explicit cli/model.
        let spawn_body = serde_json::json!({
            "role_type": "principal_mechanical_or_large",
            "initial_task": "Verify snapshot immutability",
        });
        let spawn_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{session_id}/workers"))
                    .header("content-type", "application/json")
                    .body(Body::from(spawn_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let spawn_status = spawn_resp.status();
        let spawn_bytes = axum::body::to_bytes(spawn_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            spawn_status,
            StatusCode::CREATED,
            "bespoke_2 spawn failed: {}",
            String::from_utf8_lossy(&spawn_bytes)
        );
        let spawned: Value = serde_json::from_slice(&spawn_bytes).unwrap();
        let worker_id = spawned["worker_id"].as_str().unwrap();

        let session = controller.read().get_session(&session_id).unwrap();
        let worker = session
            .agents
            .iter()
            .find(|agent| agent.id == worker_id)
            .expect("spawned worker must exist");
        assert_eq!(
            worker.config.cli, "antigravity",
            "spawn must read the frozen session snapshot, never the edited live file"
        );
        assert_eq!(
            worker.config.model.as_deref(),
            Some("gemini-pro-orchestrator")
        );
    }

    #[tokio::test]
    async fn bespoke_3_p3_bound_spawn_without_cli_gets_slot_3_agy_neon_high() {
        use axum::{body::Body, http::Request};
        use crate::orchestrator::work_graph::schema::{
            NodeContract, NodeStatus, WorkNode,
        };
        use tower::ServiceExt;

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
                "bespoke 3 fixture",
            ],
        ] {
            let output = std::process::Command::new("git")
                .args(&args)
                .current_dir(project.path())
                .output()
                .unwrap();
            assert!(output.status.success());
        }

        let storage_root = tempfile::tempdir().unwrap();
        let (app, controller, storage) =
            crate::http::tests::setup_test_app_with_controller_at(storage_root.path().to_path_buf())
                .await;

        // Mixed lineup [agy/carbon-high, codex/sol, agy/neon-high].
        let create_body = serde_json::json!({
            "project_path": project.path().to_string_lossy(),
            "mode": "hive",
            "objective": "Bespoke 3 bound-slot test",
            "workers": [
                { "cli": "antigravity", "model": "gemini-4-carbon-high", "flags": [] },
                { "cli": "codex", "model": "gpt-6.2-sol", "flags": [] },
                { "cli": "antigravity", "model": "gemini-4-neon-high", "flags": [] }
            ],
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
                    .body(Body::from(create_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_resp.status(), StatusCode::CREATED);
        let create_bytes = axum::body::to_bytes(create_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let created: Value = serde_json::from_slice(&create_bytes).unwrap();
        let session_id = created["session_id"].as_str().unwrap().to_string();

        // Persist a work graph with task T3 bound to BindingRef::Role("P3").
        let graph = TaskGraph::new(
            vec![WorkNode::new(
                "T3",
                NodeKind::Task,
                "Slot 3 work",
                NodeContract::default(),
                BindingRef::Role("P3".to_string()),
                NodeStatus::Pending,
            )],
            Vec::new(),
        );
        StateManager::new(storage.session_dir(&session_id))
            .write_work_graph(&graph)
            .unwrap();

        // Spawn with task_id = T3 and NO explicit cli/model.
        let spawn_body = serde_json::json!({
            "role_type": "backend",
            "task_id": "T3",
            "initial_task": "Execute T3 on bound slot P3",
        });
        let spawn_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{session_id}/workers"))
                    .header("content-type", "application/json")
                    .body(Body::from(spawn_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let spawn_status = spawn_resp.status();
        let spawn_bytes = axum::body::to_bytes(spawn_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            spawn_status,
            StatusCode::CREATED,
            "bespoke_2 spawn failed: {}",
            String::from_utf8_lossy(&spawn_bytes)
        );
        let spawned: Value = serde_json::from_slice(&spawn_bytes).unwrap();
        let worker_id = spawned["worker_id"].as_str().unwrap();

        let session = controller.read().get_session(&session_id).unwrap();
        let worker = session
            .agents
            .iter()
            .find(|agent| agent.id == worker_id)
            .expect("spawned worker must exist");
        assert_eq!(worker.config.cli, "antigravity");
        assert_eq!(
            worker.config.model.as_deref(),
            Some("gemini-4-neon-high"),
            "P3-bound spawn without cli must receive slot 3 (gemini-4-neon-high), not slot 1 (gemini-4-carbon-high)"
        );
    }

    #[test]
    fn principal_slot_index_handles_unicode_and_ascii_prefixes() {
        assert_eq!(parse_principal_slot_index("designéquipe"), None);
        assert_eq!(parse_principal_slot_index("WORKER-3"), Some(2));
        assert_eq!(parse_principal_slot_index("P1"), Some(0));
        assert_eq!(parse_principal_slot_index("p2"), Some(1));
        for invalid in ["P0", "WORKER-0", "worker-", "P"] {
            assert_eq!(parse_principal_slot_index(invalid), None);
        }
    }

    #[tokio::test]
    async fn tier_routing_keeps_the_queens_bound_slot_and_queued_tuple() {
        let (directory, state) = test_app_state();
        let mut session = ceiling_session(true);
        session.project_path = directory.path().to_path_buf();
        session.no_git = true;
        session.execution_policy.workspace_strategy = WorkspaceStrategy::None;
        session.execution_policy.tier_policy.ladder = enabled_policy().ladder;
        session.execution_policy.tier_policy.ladder.insert(
            "antigravity".to_string(),
            crate::cli::resolve_tier_ladder(directory.path(), None),
        );
        let queen = &mut session.agents[0];
        queen.id = "session-queen".to_string();
        queen.role = AgentRole::Queen;
        queen.parent_id = None;
        queen.config.cli = "antigravity".to_string();
        queen.config.model = Some("gemini-4-neon-high".to_string());

        let slot_flags = vec![
            "-c".to_string(),
            "model_reasoning_effort=\"high\"".to_string(),
        ];
        let mut configured_flags = slot_flags.clone();
        configured_flags.push("--model=gpt-6-luna".to_string());
        {
            let controller = state.session_controller.read();
            controller.set_session_principal_slots(
                &session.id,
                vec![
                    queen.config.clone(),
                    AgentConfig {
                        cli: "codex".to_string(),
                        model: Some("gpt-6.2-sol".to_string()),
                        flags: configured_flags,
                        ..AgentConfig::default()
                    },
                ],
            ).unwrap();
            controller.insert_test_session(session);
        }

        let mut bound = node("T-bound", NodeKind::Task, TaskTier::High);
        bound.binding = BindingRef::Role("P2".to_string());
        let mut unavailable_slot = node("T-unbound", NodeKind::Task, TaskTier::High);
        unavailable_slot.binding = BindingRef::Role("P3".to_string());
        let mut child = node("T-child", NodeKind::Task, TaskTier::Low);
        child.binding = bound.binding.clone();
        let mut override_child = node("T-override", NodeKind::Task, TaskTier::Low);
        override_child.binding = bound.binding.clone();
        StateManager::new(state.storage.session_dir("session"))
            .write_work_graph(&TaskGraph::new(
                vec![bound, unavailable_slot, child, override_child],
                Vec::new(),
            ))
            .unwrap();

        let post = |body: Value| {
            add_worker(
                State(Arc::clone(&state)),
                Path("session".to_string()),
                Json(serde_json::from_value(body).unwrap()),
            )
        };
        let (_, Json(bound)) = post(json!({ "role_type": "researcher", "task_id": "T-bound" }))
            .await
            .unwrap_or_else(|error| panic!("bound spawn: {}", error.message));
        let (_, Json(unbound)) = post(json!({ "role_type": "researcher", "task_id": "T-unbound" }))
            .await
            .unwrap_or_else(|error| panic!("unbound spawn: {}", error.message));
        for requested_cli in [Some("codex"), None] {
            let conflict = post(json!({
                "role_type": "researcher",
                "task_id": "T-child",
                "parent_id": unbound.worker_id,
                "cli": requested_cli,
            }))
            .await
            .expect_err("a non-Queen parent must keep its inherited provider");
            assert_eq!(conflict.status, StatusCode::CONFLICT);
            assert_eq!(
                conflict.details.unwrap()["reason"],
                "cli_conflicts_with_inherited_provider"
            );
        }

        let (_, Json(child)) = post(json!({
            "role_type": "researcher",
            "task_id": "T-child",
            "parent_id": bound.worker_id,
        }))
        .await
        .unwrap_or_else(|error| panic!("bound child spawn: {}", error.message));
        let (_, Json(override_child)) = post(json!({
            "role_type": "researcher",
            "task_id": "T-override",
            "parent_id": bound.worker_id,
            "flags": [],
        }))
        .await
        .unwrap_or_else(|error| panic!("explicit flags spawn: {}", error.message));

        let roster = state.session_controller.read().get_session("session").unwrap();
        let queue = state.queue_manager.queue_snapshot("session").unwrap();
        for (id, provider, model, flags, tier, source) in [
            (
                bound.worker_id,
                "codex",
                "gpt-6.2-sol",
                slot_flags.clone(),
                TaskTier::High,
                TierResolutionSource::Node,
            ),
            (
                unbound.worker_id,
                "antigravity",
                "gemini-4-neon-high",
                Vec::new(),
                TaskTier::High,
                TierResolutionSource::Node,
            ),
            (
                child.worker_id,
                "codex",
                "gpt-6.2-sol",
                slot_flags,
                TaskTier::Low,
                TierResolutionSource::Node,
            ),
            (
                override_child.worker_id,
                "codex",
                "gpt-6.2-sol",
                Vec::new(),
                TaskTier::Low,
                TierResolutionSource::Override,
            ),
        ] {
            let worker = roster.agents.iter().find(|agent| agent.id == id).unwrap();
            assert_eq!(worker.config.cli, provider);
            assert_eq!(worker.config.model.as_deref(), Some(model));
            assert_eq!(worker.config.flags, flags);
            let row = queue.rows.iter().find(|row| row.worker_id == id).unwrap();
            assert_eq!(
                row.payload["executed_as"],
                json!(ExecutedAs {
                    provider: provider.to_string(),
                    model: model.to_string(),
                    flags,
                    tier,
                    channel: ExecutionChannel::Hive,
                    source,
                })
            );
        }
        assert_eq!(queue.rows.len(), 4);
    }

    #[tokio::test]
    async fn corrupt_principal_slots_fail_closed_before_worker_admission() {
        use axum::response::IntoResponse;

        let (directory, state) = test_app_state();
        let mut session = ceiling_session(false);
        session.project_path = directory.path().to_path_buf();
        session.no_git = true;
        session.execution_policy.workspace_strategy = WorkspaceStrategy::None;
        session.default_model = Some("gpt-6-luna".into());
        state.session_controller.read().insert_test_session(session);

        let mut broken_task = node("T-broken", NodeKind::Task, TaskTier::Low);
        broken_task.binding = BindingRef::Role("P2".into());
        let mut legacy_task = node("T-legacy", NodeKind::Task, TaskTier::Low);
        legacy_task.binding = broken_task.binding.clone();
        let mut restored_task = node("T-restored", NodeKind::Task, TaskTier::Low);
        restored_task.binding = broken_task.binding.clone();
        let session_dir = state.storage.create_session_dir("session").unwrap();
        StateManager::new(session_dir.clone())
            .write_work_graph(&TaskGraph::new(
                vec![broken_task, legacy_task, restored_task],
                Vec::new(),
            ))
            .unwrap();

        let post = |task_id: &str| {
            add_worker(
                State(Arc::clone(&state)),
                Path("session".into()),
                Json(serde_json::from_value(json!({
                    "role_type": "researcher", "task_id": task_id,
                })).unwrap()),
            )
        };
        let sidecar = session_dir.join("principal-slots.json");
        for is_directory in [false, true] {
            if is_directory {
                std::fs::create_dir(&sidecar).unwrap();
            } else {
                std::fs::write(&sidecar, b"{ invalid").unwrap();
            }
            let error = post("T-broken")
                .await
                .expect_err("unreadable configured slots must prevent admission");
            let response = error.into_response();
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                json!({"error": "Cannot read configured principal slots for this session"})
            );
            let session = state
                .session_controller
                .read()
                .get_session("session")
                .unwrap();
            assert_eq!(session.agents.len(), 1);
            assert_eq!(session.agents[0].id, "parent");
            assert!(state
                .queue_manager
                .queue_snapshot("session")
                .unwrap()
                .rows
                .is_empty());
            if is_directory {
                std::fs::remove_dir(&sidecar).unwrap();
            } else {
                std::fs::remove_file(&sidecar).unwrap();
            }
        }

        let legacy = post("T-legacy")
            .await
            .unwrap_or_else(|error| panic!("{}", error.message));
        assert_eq!(legacy.0, StatusCode::CREATED);
        let slot_flags = ["-c", "model_reasoning_effort=\"high\""];
        let slots: Vec<crate::storage::PersistedAgentConfig> = serde_json::from_value(json!([
            {"cli": "codex", "flags": []},
            {"cli": "codex", "model": "gpt-6.2-sol", "flags": slot_flags}
        ]))
        .unwrap();
        state
            .storage
            .save_principal_slots("session", &slots)
            .unwrap();
        let restored = post("T-restored")
            .await
            .unwrap_or_else(|error| panic!("{}", error.message));
        assert_eq!(restored.0, StatusCode::CREATED);
        let session = state.session_controller.read().get_session("session").unwrap();
        for (Json(response), model, flags) in [
            (legacy.1, "gpt-6-luna", &[][..]),
            (restored.1, "gpt-6.2-sol", &slot_flags[..]),
        ] {
            let worker = session
                .agents
                .iter()
                .find(|agent| agent.id == response.worker_id)
                .unwrap();
            assert_eq!(worker.config.cli, "codex");
            assert_eq!(worker.config.model.as_deref(), Some(model));
            assert_eq!(worker.config.flags, flags);
        }
    }

    #[test]
    fn tier_routing_for_antigravity_parent_resolves_agy_preset() {
        use crate::orchestrator::work_graph::schema::{
            NodeContract, NodeStatus, WorkNode,
        };

        let (directory, state) = test_app_state();
        let mut session = ceiling_session(true);
        session.project_path = directory.path().to_path_buf();
        session.agents[0].id = "session-queen".to_string();
        session.agents[0].role = AgentRole::Queen;
        session.agents[0].config.cli = "antigravity".to_string();
        session.agents[0].config.model = Some("gemini-4-neon-high".to_string());
        session.execution_policy.tier_policy.ladder.insert(
            "antigravity".to_string(),
            crate::cli::resolve_tier_ladder(directory.path(), None),
        );

        let graph = TaskGraph::new(
            vec![
                WorkNode::new(
                    "T-high",
                    NodeKind::Task,
                    "High tier agy task",
                    NodeContract::default(),
                    BindingRef::Role("P1".to_string()),
                    NodeStatus::Pending,
                )
                .with_tier(TaskTier::High),
                WorkNode::new(
                    "T-crit",
                    NodeKind::Task,
                    "Critical tier agy task",
                    NodeContract::default(),
                    BindingRef::Role("P2".to_string()),
                    NodeStatus::Pending,
                )
                .with_tier(TaskTier::Critical),
            ],
            Vec::new(),
        );
        StateManager::new(state.storage.session_dir(&session.id))
            .write_work_graph(&graph)
            .unwrap();

        let request = |task_id| {
            serde_json::from_value(json!({
                "role_type": "backend",
                "parent_id": "session-queen",
                "task_id": task_id,
            }))
            .unwrap()
        };
        let graph = read_tier_graph(&state, &session.id);
        let high = resolve_worker_execution_for_request(
            &state,
            &session,
            graph.as_ref(),
            &request("T-high"),
            None,
        )
        .unwrap_or_else(|error| panic!("{}", error.message))
        .expect("antigravity parent must resolve high tier");
        assert_eq!(high.executed_as.provider, "antigravity");
        assert_eq!(high.executed_as.model, "gemini-4-neon-high");
        assert!(high.executed_as.flags.is_empty());

        let critical = resolve_worker_execution_for_request(
            &state,
            &session,
            graph.as_ref(),
            &request("T-crit"),
            None,
        )
        .unwrap_or_else(|error| panic!("{}", error.message))
        .expect("antigravity parent must resolve critical tier");
        assert_eq!(critical.executed_as.provider, "antigravity");
        assert_eq!(critical.executed_as.model, "gemini-pro-orchestrator-neon");
        assert!(critical.executed_as.flags.is_empty());
    }

    #[tokio::test]
    async fn codex_worker_request_with_effort_high_and_no_preset_id_emits_reasoning_effort_flag() {
        let (directory, state) = test_app_state();
        let mut session = ceiling_session(false);
        session.project_path = directory.path().to_path_buf();
        session.no_git = false;
        session.worktree_path = Some(directory.path().to_string_lossy().into_owned());
        session.execution_policy.workspace_strategy = WorkspaceStrategy::SharedCell;
        session.agents[0].id = "session-queen".to_string();
        session.agents[0].role = AgentRole::Queen;
        session.agents[0].parent_id = None;
        session.agents[0].config.cli = "codex".to_string();
        session.agents[0].config.model = Some("gpt-6.2-sol".to_string());
        state.session_controller.read().insert_test_session(session);

        let task_graph = TaskGraph::new(
            vec![node("T-med", NodeKind::Task, TaskTier::Medium)],
            Vec::new(),
        );
        StateManager::new(state.storage.session_dir("session"))
            .write_work_graph(&task_graph)
            .unwrap();

        let (_, Json(added)) = add_worker(
            State(Arc::clone(&state)),
            Path("session".to_string()),
            Json(
                serde_json::from_value(json!({
                    "role_type": "backend",
                    "cli": "codex",
                    "model": "gpt-6.2-sol",
                    "effort": "high",
                    "task_id": "T-med",
                }))
                .unwrap(),
            ),
        )
        .await
        .unwrap_or_else(|error| panic!("unpinned effort spawn failed: {}", error.message));

        let roster = state.session_controller.read().get_session("session").unwrap();
        let worker = roster
            .agents
            .iter()
            .find(|agent| agent.id == added.worker_id)
            .unwrap();
        assert_eq!(worker.config.cli, "codex");
        assert_eq!(worker.config.model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(
            worker.config.flags,
            vec!["-c", "model_reasoning_effort=\"high\""]
        );

        let (cmd, args) = crate::session::SessionController::build_command(&worker.config);
        assert_eq!(cmd, "codex");
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-c" && pair[1] == "model_reasoning_effort=\"high\""),
            "expected -c model_reasoning_effort=\"high\" in {args:?}"
        );

        let invalid = add_worker(
            State(Arc::clone(&state)),
            Path("session".to_string()),
            Json(
                serde_json::from_value(json!({
                    "role_type": "backend",
                    "cli": "codex",
                    "model": "gpt-6.2-sol",
                    "effort": "bogus",
                }))
                .unwrap(),
            ),
        )
        .await
        .expect_err("invalid effort must be rejected");
        assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn effort_on_pinned_slot_or_tier_preset_rejects_conflict_accepts_match_and_applies_unpinned()
    {
        let medium_flags = vec![
            "-c".to_string(),
            "model_reasoning_effort=\"medium\"".to_string(),
        ];
        let high_flags = vec![
            "-c".to_string(),
            "model_reasoning_effort=\"high\"".to_string(),
        ];

        for tier_enabled in [false, true] {
            let (directory, state) = test_app_state();
            let mut session = ceiling_session(tier_enabled);
            session.project_path = directory.path().to_path_buf();
            session.no_git = false;
            session.worktree_path = Some(directory.path().to_string_lossy().into_owned());
            session.execution_policy.workspace_strategy = WorkspaceStrategy::SharedCell;
            session.default_cli = "codex".to_string();
            session.default_model = Some("gpt-6.2-sol".to_string());
            if tier_enabled {
                session.execution_policy.tier_policy = enabled_policy();
            }
            session.agents[0].id = "session-queen".to_string();
            session.agents[0].role = AgentRole::Queen;
            session.agents[0].parent_id = None;
            session.agents[0].config.cli = "codex".to_string();
            session.agents[0].config.model = Some("gpt-6.2-sol".to_string());
            {
                let controller = state.session_controller.read();
                controller
                    .set_session_principal_slots(
                        &session.id,
                        vec![
                            session.agents[0].config.clone(),
                            AgentConfig {
                                cli: "codex".to_string(),
                                model: Some("gpt-6.2-sol".to_string()),
                                flags: medium_flags.clone(),
                                ..AgentConfig::default()
                            },
                        ],
                    )
                    .unwrap();
                controller.insert_test_session(session);
            }

            let mut bound = node("T-bound", NodeKind::Task, TaskTier::Medium);
            bound.binding = BindingRef::Role("P2".to_string());
            let low = node("T-low", NodeKind::Task, TaskTier::Low);
            let unpinned = node("T-unpinned", NodeKind::Task, TaskTier::Medium);
            StateManager::new(state.storage.session_dir("session"))
                .write_work_graph(&TaskGraph::new(vec![bound, low, unpinned], Vec::new()))
                .unwrap();

            let post = |body: Value| {
                add_worker(
                    State(Arc::clone(&state)),
                    Path("session".to_string()),
                    Json(serde_json::from_value(body).unwrap()),
                )
            };

            // 1. Pinned slot + conflicting effort -> 409 naming the pinned preset.
            let slot_conflict = post(json!({
                "role_type": "backend",
                "task_id": "T-bound",
                "effort": "high",
            }))
            .await
            .expect_err("conflicting effort on pinned slot must be rejected");
            assert_eq!(slot_conflict.status, StatusCode::CONFLICT);
            assert!(
                slot_conflict.message.contains("codex-gpt-6-2-sol-medium"),
                "tier_enabled={tier_enabled}: {}",
                slot_conflict.message
            );
            assert_eq!(
                slot_conflict.details.as_ref().unwrap()["pinned_preset"],
                "codex-gpt-6-2-sol-medium"
            );

            // 2. Pinned slot + matching effort -> accepted with pinned selection.
            let (_, Json(bound_ok)) = post(json!({
                "role_type": "backend",
                "task_id": "T-bound",
                "effort": "medium",
            }))
            .await
            .unwrap_or_else(|error| panic!("matching effort on pinned slot: {}", error.message));

            let roster = state.session_controller.read().get_session("session").unwrap();
            let bound_worker = roster
                .agents
                .iter()
                .find(|agent| agent.id == bound_ok.worker_id)
                .unwrap();
            assert_eq!(bound_worker.config.cli, "codex");
            assert_eq!(bound_worker.config.model.as_deref(), Some("gpt-6.2-sol"));
            assert_eq!(bound_worker.config.flags, medium_flags);

            if tier_enabled {
                let queue = state.queue_manager.queue_snapshot("session").unwrap();
                let bound_row = queue
                    .rows
                    .iter()
                    .find(|row| row.worker_id == bound_ok.worker_id)
                    .unwrap();
                assert_eq!(
                    bound_row.payload["executed_as"],
                    json!(ExecutedAs {
                        provider: "codex".to_string(),
                        tier: TaskTier::Medium,
                        model: "gpt-6.2-sol".to_string(),
                        flags: medium_flags.clone(),
                        channel: ExecutionChannel::Hive,
                        source: TierResolutionSource::Node,
                    })
                );

                // 3a. Unbound Low task pinned by tier preset + conflicting effort -> 409 naming preset.
                let tier_conflict = post(json!({
                    "role_type": "backend",
                    "task_id": "T-low",
                    "effort": "high",
                }))
                .await
                .expect_err("conflicting effort on tier-pinned Low task must be rejected");
                assert_eq!(tier_conflict.status, StatusCode::CONFLICT);
                assert!(
                    tier_conflict.message.contains("codex-gpt-6-luna-medium"),
                    "{}",
                    tier_conflict.message
                );

                // 3b. Unbound Low task + matching effort -> accepted; executed_as matches launch.
                let (_, Json(low_ok)) = post(json!({
                    "role_type": "backend",
                    "task_id": "T-low",
                    "effort": "medium",
                }))
                .await
                .unwrap_or_else(|error| panic!("matching effort on Low task: {}", error.message));
                let roster = state.session_controller.read().get_session("session").unwrap();
                let low_worker = roster
                    .agents
                    .iter()
                    .find(|agent| agent.id == low_ok.worker_id)
                    .unwrap();
                assert_eq!(low_worker.config.cli, "codex");
                assert_eq!(low_worker.config.model.as_deref(), Some("gpt-6-luna"));
                assert_eq!(low_worker.config.flags, medium_flags);
                let queue = state.queue_manager.queue_snapshot("session").unwrap();
                let low_row = queue
                    .rows
                    .iter()
                    .find(|row| row.worker_id == low_ok.worker_id)
                    .unwrap();
                assert_eq!(
                    low_row.payload["executed_as"],
                    json!(ExecutedAs {
                        provider: "codex".to_string(),
                        tier: TaskTier::Low,
                        model: "gpt-6-luna".to_string(),
                        flags: medium_flags.clone(),
                        channel: ExecutionChannel::Hive,
                        source: TierResolutionSource::Node,
                    })
                );
            } else {
                // 4. Unpinned slot + effort -> applies effort.
                let (_, Json(unpinned_ok)) = post(json!({
                    "role_type": "backend",
                    "task_id": "T-unpinned",
                    "effort": "high",
                }))
                .await
                .unwrap_or_else(|error| panic!("unpinned slot effort: {}", error.message));
                let roster = state.session_controller.read().get_session("session").unwrap();
                let worker = roster
                    .agents
                    .iter()
                    .find(|agent| agent.id == unpinned_ok.worker_id)
                    .unwrap();
                assert_eq!(worker.config.cli, "codex");
                assert_eq!(worker.config.model.as_deref(), Some("gpt-6.2-sol"));
                assert_eq!(worker.config.flags, high_flags);
            }
        }
    }

    #[tokio::test]
    async fn tier_routing_resolves_claude_parent_provider_before_mapping_effort() {
        let (directory, state) = test_app_state();
        let mut session = ceiling_session(true);
        session.project_path = directory.path().to_path_buf();
        session.no_git = false;
        session.worktree_path = Some(directory.path().to_string_lossy().into_owned());
        session.execution_policy.workspace_strategy = WorkspaceStrategy::SharedCell;
        session.execution_policy.tier_policy = enabled_policy();
        // Codex session default, Claude parent.
        session.default_cli = "codex".to_string();
        session.default_model = Some("gpt-6.2-sol".to_string());
        session.default_principal_cli = Some("codex".to_string());
        session.default_principal_model = Some("gpt-6.2-sol".to_string());
        session.agents[0].id = "session-queen".to_string();
        session.agents[0].role = AgentRole::Queen;
        session.agents[0].parent_id = None;
        session.agents[0].config.cli = "claude".to_string();
        session.agents[0].config.model = Some("opus".to_string());
        state.session_controller.read().insert_test_session(session);

        let graph = TaskGraph::new(
            vec![
                node("T-med", NodeKind::Task, TaskTier::Medium),
                node("T-high", NodeKind::Task, TaskTier::High),
            ],
            Vec::new(),
        );
        StateManager::new(state.storage.session_dir("session"))
            .write_work_graph(&graph)
            .unwrap();

        let post = |body: Value| {
            add_worker(
                State(Arc::clone(&state)),
                Path("session".to_string()),
                Json(serde_json::from_value(body).unwrap()),
            )
        };

        // Fallback Medium tier on Claude resolves to claude-sonnet-5-5, which has no `high`
        // effort preset. Must reject clearly under Claude without leaking Codex model/flags.
        let unsupported = post(json!({
            "role_type": "backend",
            "effort": "high",
        }))
        .await
        .expect_err("Claude sonnet has no high effort preset and must reject");
        assert_eq!(unsupported.status, StatusCode::BAD_REQUEST);
        assert!(
            unsupported.message.contains("claude-sonnet-5-5"),
            "{}",
            unsupported.message
        );
        assert!(!unsupported.message.contains("gpt-6.2-sol"));

        // High tier on Claude resolves to opus-high: effort "high" matches Claude's catalogue
        // and launches Claude with opus + --settings {"effortLevel":"high"}.
        let (_, Json(high_ok)) = post(json!({
            "role_type": "backend",
            "task_id": "T-high",
            "effort": "high",
        }))
        .await
        .unwrap_or_else(|error| panic!("Claude high-tier effort match failed: {}", error.message));
        let expected_claude_flags = vec![
            "--settings".to_string(),
            "{\"effortLevel\":\"high\"}".to_string(),
        ];
        let roster = state.session_controller.read().get_session("session").unwrap();
        let worker = roster
            .agents
            .iter()
            .find(|agent| agent.id == high_ok.worker_id)
            .unwrap();
        assert_eq!(worker.config.cli, "claude");
        assert_eq!(worker.config.model.as_deref(), Some("opus"));
        assert_eq!(worker.config.flags, expected_claude_flags);
        let queue = state.queue_manager.queue_snapshot("session").unwrap();
        let row = queue
            .rows
            .iter()
            .find(|row| row.worker_id == high_ok.worker_id)
            .unwrap();
        assert_eq!(
            row.payload["executed_as"],
            json!(ExecutedAs {
                provider: "claude".to_string(),
                tier: TaskTier::High,
                model: "opus".to_string(),
                flags: expected_claude_flags,
                channel: ExecutionChannel::Hive,
                source: TierResolutionSource::Node,
            })
        );

        // Conflicting effort on Claude High tier (opus-high vs low) -> 409 naming opus-high.
        let conflict = post(json!({
            "role_type": "backend",
            "task_id": "T-high",
            "effort": "low",
        }))
        .await
        .expect_err("conflicting effort on Claude opus-high tier must reject");
        assert_eq!(conflict.status, StatusCode::CONFLICT);
        assert!(conflict.message.contains("opus-high"), "{}", conflict.message);
    }

    #[test]
    fn claude_effort_override_preserves_other_settings_keys_and_leaves_unparseable_json_unchanged() {
        let mut strip_only = vec![
            "--settings".to_string(),
            "{\"effortLevel\":\"low\",\"theme\":\"dark\"}".to_string(),
        ];
        strip_inherited_effort_flags("claude", &mut strip_only);
        assert_eq!(strip_only.len(), 2);
        assert_eq!(strip_only[0], "--settings");
        assert_eq!(
            serde_json::from_str::<Value>(&strip_only[1]).unwrap(),
            json!({ "theme": "dark" })
        );

        let mut effort_only = vec![
            "--settings".to_string(),
            "{\"effortLevel\":\"low\"}".to_string(),
        ];
        strip_inherited_effort_flags("claude", &mut effort_only);
        assert!(effort_only.is_empty());

        let mut model = Some("opus".to_string());
        let mut flags = vec![
            "--settings".to_string(),
            "{\"effortLevel\":\"low\",\"theme\":\"dark\"}".to_string(),
        ];
        assert!(
            apply_worker_effort_override("claude", Some("high"), false, &mut model, &mut flags)
                .unwrap_or_else(|error| panic!("claude effort override failed: {}", error.message))
        );
        assert_eq!(model.as_deref(), Some("opus"));
        assert_eq!(flags.len(), 2);
        assert_eq!(flags[0], "--settings");
        assert_eq!(
            serde_json::from_str::<Value>(&flags[1]).unwrap(),
            json!({ "effortLevel": "high", "theme": "dark" })
        );

        // Unparseable JSON is kept unchanged and requested effort is still applied normally.
        let mut unparseable_model = Some("opus".to_string());
        let mut unparseable_flags = vec!["--settings".to_string(), "{not-json".to_string()];
        assert!(apply_worker_effort_override(
            "claude",
            Some("high"),
            false,
            &mut unparseable_model,
            &mut unparseable_flags,
        )
        .unwrap_or_else(|error| panic!(
            "claude effort override with unparseable settings failed: {}",
            error.message
        )));
        assert_eq!(
            unparseable_flags,
            vec![
                "--settings",
                "{not-json",
                "--settings",
                "{\"effortLevel\":\"high\"}",
            ]
        );
    }

    #[test]
    fn effort_override_updates_executed_as_model_flags_and_source() {
        let medium_flags = vec![
            "-c".to_string(),
            "model_reasoning_effort=\"medium\"".to_string(),
        ];
        let high_flags = vec![
            "-c".to_string(),
            "model_reasoning_effort=\"high\"".to_string(),
        ];
        let mut model = Some("gpt-6.2-sol".to_string());
        let mut flags = medium_flags.clone();
        let mut tier_execution = Some(ResolvedWorkerExecution {
            executed_as: ExecutedAs {
                provider: "codex".to_string(),
                tier: TaskTier::Medium,
                model: "gpt-6.2-sol".to_string(),
                flags: medium_flags,
                channel: ExecutionChannel::Hive,
                source: TierResolutionSource::Node,
            },
            parent_tier: TaskTier::Critical,
        });

        apply_effort_to_launch_config(
            "codex",
            Some("high"),
            None,
            false,
            None,
            &mut model,
            &mut flags,
            &mut tier_execution,
        )
        .unwrap_or_else(|error| panic!("effort override should update executed_as: {}", error.message));

        assert_eq!(model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(flags, high_flags);
        let executed_as = tier_execution.expect("tier_execution preserved").executed_as;
        assert_eq!(executed_as.model, "gpt-6.2-sol");
        assert_eq!(executed_as.flags, high_flags);
        assert_eq!(executed_as.source, TierResolutionSource::Override);
    }
}
