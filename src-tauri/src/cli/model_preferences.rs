//! Read-only model preference resolver for `~/.claude/model-preferences.json`.
//!
//! Validates every candidate against `VALID_CLIS` and `preset_catalogue()`,
//! applies top-level `never`, maps effort per R6 without inventing uncatalogued
//! flags, and produces a serializable `ModelPreferencesSnapshot` frozen onto
//! each session at creation time. Missing or invalid preference files never fail
//! a launch: they fall back to built-in defaults with structured warnings.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::adapters::is_valid_cli;

use super::registry::CliRegistry;
use super::tier_ladder::{preset_catalogue, PresetDefinition};

const SUPPORTED_SCHEMA_VERSION: u32 = 1;
const EFFORT_SUFFIXES: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];
const CORE_RANKED_ROLES: &[&str] = &[
    "master_planner",
    "queen",
    "principal_design",
    "principal_mechanical_or_large",
];
const SET_ROLES: &[&str] = &["reviewer_legs", "scouts"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelPreferencesSourceKind {
    File,
    Builtin,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPreferencesSource {
    pub kind: ModelPreferencesSourceKind,
    pub path: Option<String>,
    pub mtime: Option<String>,
    pub schema_version: Option<u32>,
    pub updated: Option<String>,
    pub content_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestratorSpec {
    #[serde(default)]
    pub planner: Option<String>,
    #[serde(default)]
    pub executor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateStatus {
    Ok,
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateSkipReason {
    UnknownCli,
    NeverListed,
    UnknownModel,
    EffortUnavailable,
}

impl CandidateSkipReason {
    fn warning_code(self) -> PreferenceWarningCode {
        match self {
            Self::UnknownCli => PreferenceWarningCode::UnknownCli,
            Self::NeverListed => PreferenceWarningCode::NeverListed,
            Self::UnknownModel => PreferenceWarningCode::UnknownModel,
            Self::EffortUnavailable => PreferenceWarningCode::EffortUnavailable,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreferenceWarningCode {
    FileMissing,
    FileUnreadable,
    InvalidJson,
    UnsupportedSchemaVersion,
    RoleMissing,
    UnknownCli,
    NeverListed,
    UnknownModel,
    EffortUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedModelPreference {
    pub cli: String,
    pub model: String,
    pub effort: Option<String>,
    pub flags: Vec<String>,
    pub preset_id: Option<String>,
    pub orchestrator: Option<OrchestratorSpec>,
    pub when: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreferenceCandidateReport {
    pub cli: String,
    pub model: String,
    pub effort: Option<String>,
    pub flags: Vec<String>,
    pub preset_id: Option<String>,
    pub orchestrator: Option<OrchestratorSpec>,
    pub when: Option<String>,
    pub status: CandidateStatus,
    pub reason: Option<CandidateSkipReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedRolePreferences {
    pub resolved: Option<ResolvedModelPreference>,
    pub candidates: Vec<PreferenceCandidateReport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LineupSlot {
    pub slot: String,
    pub role: String,
    pub cli: String,
    pub model: String,
    pub effort: Option<String>,
    pub flags: Vec<String>,
    pub preset_id: Option<String>,
    pub orchestrator: Option<OrchestratorSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPrincipalPreference {
    pub role: String,
    pub source: ModelPreferencesSourceKind,
    pub cli: String,
    pub model: String,
    pub effort: Option<String>,
    pub flags: Vec<String>,
    pub preset_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreferenceNote {
    pub code: String,
    pub role: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreferenceWarning {
    pub code: PreferenceWarningCode,
    pub role: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPreferencesSnapshot {
    pub source: ModelPreferencesSource,
    pub snapshot_at: Option<String>,
    pub roles: BTreeMap<String, ResolvedRolePreferences>,
    pub default_lineup: Vec<LineupSlot>,
    pub session_principal: SessionPrincipalPreference,
    #[serde(default)]
    pub notes: Vec<PreferenceNote>,
    #[serde(default)]
    pub warnings: Vec<PreferenceWarning>,
}

#[derive(Debug, Deserialize)]
struct RawPreferencesFile {
    #[serde(default)]
    schema_version: Option<u32>,
    #[serde(default)]
    updated: Option<String>,
    #[serde(default)]
    roles: BTreeMap<String, RawRoleEntry>,
    #[serde(default)]
    never: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawRoleEntry {
    #[serde(default)]
    prefer: Vec<RawPreferenceCandidate>,
}

#[derive(Debug, Deserialize)]
struct RawPreferenceCandidate {
    cli: String,
    model: String,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    orchestrator: Option<OrchestratorSpec>,
    #[serde(default)]
    when: Option<String>,
}

/// Default location of the shared preference file (`~/.claude/model-preferences.json`).
///
/// Under `#[cfg(test)]`, returns `None` so unit and integration tests never read
/// the operator's real preference file (hazard H2); tests always inject a fixture
/// copy path explicitly.
pub fn default_model_preferences_path() -> Option<PathBuf> {
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        if let Some(override_path) = std::env::var_os("HIVE_MODEL_PREFERENCES_PATH")
            .filter(|value| !value.is_empty())
        {
            return Some(PathBuf::from(override_path));
        }
        let preferred = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        let fallback = if cfg!(windows) { "HOME" } else { "USERPROFILE" };
        std::env::var_os(preferred)
            .or_else(|| std::env::var_os(fallback))
            .map(|home| PathBuf::from(home).join(".claude").join("model-preferences.json"))
    }
}

/// Preview the live preference file without stamping `snapshotAt`.
pub fn resolve_live_model_preferences(override_path: Option<&Path>) -> ModelPreferencesSnapshot {
    let default_path;
    let effective = match override_path {
        Some(path) => Some(path),
        None => {
            default_path = default_model_preferences_path();
            default_path.as_deref()
        }
    };
    resolve_model_preferences_from_path(effective, None)
}

/// Resolve and freeze a snapshot stamped with the current UTC time.
pub fn snapshot_model_preferences(override_path: Option<&Path>) -> ModelPreferencesSnapshot {
    let default_path;
    let effective = match override_path {
        Some(path) => Some(path),
        None => {
            default_path = default_model_preferences_path();
            default_path.as_deref()
        }
    };
    resolve_model_preferences_from_path(effective, Some(Utc::now().to_rfc3339()))
}

/// Built-in fallback snapshot used for pre-PR sessions or when no file is usable.
pub fn builtin_model_preferences_snapshot(
    path: Option<String>,
    warning: Option<PreferenceWarning>,
    snapshot_at: Option<String>,
) -> ModelPreferencesSnapshot {
    let warnings = warning.into_iter().collect();
    ModelPreferencesSnapshot {
        source: ModelPreferencesSource {
            kind: ModelPreferencesSourceKind::Builtin,
            path,
            mtime: None,
            schema_version: None,
            updated: None,
            content_sha256: None,
        },
        snapshot_at,
        roles: BTreeMap::new(),
        default_lineup: builtin_default_lineup(),
        session_principal: builtin_session_principal(),
        notes: Vec::new(),
        warnings,
    }
}

/// Resolve model preferences from an explicit optional path. Never returns an error.
pub fn resolve_model_preferences_from_path(
    path: Option<&Path>,
    snapshot_at: Option<String>,
) -> ModelPreferencesSnapshot {
    let Some(path) = path else {
        return builtin_model_preferences_snapshot(
            None,
            Some(PreferenceWarning {
                code: PreferenceWarningCode::FileMissing,
                role: None,
                message: "Model preferences path is unavailable; using built-in defaults."
                    .to_string(),
            }),
            snapshot_at,
        );
    };

    let path_str = path.to_string_lossy().into_owned();
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return builtin_model_preferences_snapshot(
                Some(path_str.clone()),
                Some(PreferenceWarning {
                    code: PreferenceWarningCode::FileMissing,
                    role: None,
                    message: format!(
                        "Model preferences file not found at {path_str}; using built-in defaults."
                    ),
                }),
                snapshot_at,
            );
        }
        Err(err) => {
            return builtin_model_preferences_snapshot(
                Some(path_str.clone()),
                Some(PreferenceWarning {
                    code: PreferenceWarningCode::FileUnreadable,
                    role: None,
                    message: format!(
                        "Could not read model preferences file at {path_str} ({err}); using built-in defaults."
                    ),
                }),
                snapshot_at,
            );
        }
    };

    let mtime = fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .map(|ts| DateTime::<Utc>::from(ts).to_rfc3339());
    let content_sha256 = sha256_hex(&bytes);

    let raw: RawPreferencesFile = match serde_json::from_slice(&bytes) {
        Ok(parsed) => parsed,
        Err(err) => {
            return builtin_model_preferences_snapshot(
                Some(path_str.clone()),
                Some(PreferenceWarning {
                    code: PreferenceWarningCode::InvalidJson,
                    role: None,
                    message: format!(
                        "Invalid JSON in model preferences file {path_str}: {err}; using built-in defaults."
                    ),
                }),
                snapshot_at,
            );
        }
    };

    if raw.schema_version != Some(SUPPORTED_SCHEMA_VERSION) {
        return builtin_model_preferences_snapshot(
            Some(path_str.clone()),
            Some(PreferenceWarning {
                code: PreferenceWarningCode::UnsupportedSchemaVersion,
                role: None,
                message: format!(
                    "Unsupported model preferences schema_version {:?} (expected {}); using built-in defaults.",
                    raw.schema_version, SUPPORTED_SCHEMA_VERSION
                ),
            }),
            snapshot_at,
        );
    }

    let never_set: HashSet<String> = raw
        .never
        .iter()
        .map(|model| model.trim().to_ascii_lowercase())
        .filter(|model| !model.is_empty())
        .collect();

    let mut roles = BTreeMap::new();
    let mut warnings = Vec::new();
    let mut notes = Vec::new();

    for (role_name, role_entry) in &raw.roles {
        let is_set_role = SET_ROLES.contains(&role_name.as_str());
        let mut resolved: Option<ResolvedModelPreference> = None;
        let mut candidates = Vec::with_capacity(role_entry.prefer.len());

        for candidate in &role_entry.prefer {
            match validate_candidate(candidate, &never_set) {
                Ok(valid) => {
                    if !is_set_role && resolved.is_none() {
                        resolved = Some(valid.clone());
                    }
                    candidates.push(PreferenceCandidateReport {
                        cli: valid.cli,
                        model: valid.model,
                        effort: valid.effort,
                        flags: valid.flags,
                        preset_id: valid.preset_id,
                        orchestrator: valid.orchestrator,
                        when: valid.when,
                        status: CandidateStatus::Ok,
                        reason: None,
                    });
                }
                Err((reason, detail)) => {
                    warnings.push(PreferenceWarning {
                        code: reason.warning_code(),
                        role: Some(role_name.clone()),
                        message: detail,
                    });
                    candidates.push(PreferenceCandidateReport {
                        cli: candidate.cli.clone(),
                        model: candidate.model.clone(),
                        effort: candidate.effort.clone(),
                        flags: Vec::new(),
                        preset_id: None,
                        orchestrator: candidate.orchestrator.clone(),
                        when: candidate.when.clone(),
                        status: CandidateStatus::Skipped,
                        reason: Some(reason),
                    });
                }
            }
        }

        roles.insert(
            role_name.clone(),
            ResolvedRolePreferences {
                resolved,
                candidates,
            },
        );
    }

    for &core_role in CORE_RANKED_ROLES {
        let has_resolved = roles
            .get(core_role)
            .and_then(|role| role.resolved.as_ref())
            .is_some();
        if !has_resolved {
            warnings.push(PreferenceWarning {
                code: PreferenceWarningCode::RoleMissing,
                role: Some(core_role.to_string()),
                message: format!(
                    "Role '{core_role}' has no valid candidate in model preferences; falling back to built-in default where needed."
                ),
            });
        }
    }

    let session_principal = resolve_session_principal(&roles, &mut notes);
    let default_lineup = build_default_lineup(&roles);

    ModelPreferencesSnapshot {
        source: ModelPreferencesSource {
            kind: ModelPreferencesSourceKind::File,
            path: Some(path_str),
            mtime,
            schema_version: raw.schema_version,
            updated: raw.updated,
            content_sha256: Some(content_sha256),
        },
        snapshot_at,
        roles,
        default_lineup,
        session_principal,
        notes,
        warnings,
    }
}

fn validate_candidate(
    candidate: &RawPreferenceCandidate,
    never_set: &HashSet<String>,
) -> Result<ResolvedModelPreference, (CandidateSkipReason, String)> {
    let cli = candidate.cli.trim();
    let raw_model = candidate.model.trim();
    let effort = candidate
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);

    if !is_valid_cli(cli) {
        return Err((
            CandidateSkipReason::UnknownCli,
            format!("Skipped candidate with unknown CLI '{cli}'."),
        ));
    }

    let normalized_model = CliRegistry::normalize_model(cli, raw_model);
    if is_never_listed(never_set, cli, raw_model, normalized_model, effort.as_deref()) {
        return Err((
            CandidateSkipReason::NeverListed,
            format!("Skipped never-listed model '{raw_model}' for CLI '{cli}'."),
        ));
    }

    let preset = match cli {
        "antigravity" => match_antigravity_preset(raw_model, effort.as_deref())?,
        "codex" => match_codex_preset(normalized_model, effort.as_deref())?,
        "claude" => match_claude_preset(normalized_model, effort.as_deref())?,
        "cursor" => match_cursor_preset(normalized_model, effort.as_deref())?,
        _ => {
            return Err((
                CandidateSkipReason::UnknownCli,
                format!("Skipped candidate with unsupported CLI '{cli}'."),
            ));
        }
    };

    let resolved_effort = effort.or_else(|| extract_effort_suffix(preset.model).map(str::to_string));

    Ok(ResolvedModelPreference {
        cli: cli.to_string(),
        model: preset.model.to_string(),
        effort: resolved_effort,
        flags: preset.flags.iter().map(|flag| (*flag).to_string()).collect(),
        preset_id: Some(preset.id.to_string()),
        orchestrator: candidate.orchestrator.clone(),
        when: candidate.when.clone(),
    })
}

fn is_never_listed(
    never_set: &HashSet<String>,
    cli: &str,
    raw_model: &str,
    normalized_model: &str,
    effort: Option<&str>,
) -> bool {
    if never_set.contains(&raw_model.to_ascii_lowercase())
        || never_set.contains(&normalized_model.to_ascii_lowercase())
    {
        return true;
    }
    if cli == "antigravity" {
        if let Some(eff) = effort {
            let mapped = format!("{raw_model}-{eff}").to_ascii_lowercase();
            if never_set.contains(&mapped) {
                return true;
            }
        }
    }
    false
}

fn match_antigravity_preset(
    model: &str,
    effort: Option<&str>,
) -> Result<&'static PresetDefinition, (CandidateSkipReason, String)> {
    let agy_presets: Vec<&'static PresetDefinition> = preset_catalogue()
        .iter()
        .filter(|preset| preset.provider == "antigravity")
        .collect();

    if let Some(&preset) = agy_presets.iter().find(|preset| preset.model == model) {
        if let (Some(suffix), Some(requested)) = (extract_effort_suffix(model), effort) {
            if suffix != requested {
                return Err((
                    CandidateSkipReason::EffortUnavailable,
                    format!(
                        "Antigravity model '{model}' encodes effort '{suffix}', which conflicts with requested effort '{requested}'."
                    ),
                ));
            }
        }
        return Ok(preset);
    }

    if let Some(requested) = effort {
        let mapped = format!("{model}-{requested}");
        if let Some(&preset) = agy_presets.iter().find(|preset| preset.model == mapped) {
            return Ok(preset);
        }
    }

    let base = strip_effort_suffix(model);
    let prefix = format!("{base}-");
    let family_exists = agy_presets
        .iter()
        .any(|preset| preset.model == base || preset.model.starts_with(&prefix));
    if family_exists {
        return Err((
            CandidateSkipReason::EffortUnavailable,
            format!(
                "Antigravity model '{model}' with effort {:?} is not in the preset catalogue.",
                effort
            ),
        ));
    }

    Err((
        CandidateSkipReason::UnknownModel,
        format!("Unknown Antigravity model '{model}' (not in preset catalogue)."),
    ))
}

fn match_codex_preset(
    model: &str,
    effort: Option<&str>,
) -> Result<&'static PresetDefinition, (CandidateSkipReason, String)> {
    let codex_presets: Vec<&'static PresetDefinition> = preset_catalogue()
        .iter()
        .filter(|preset| preset.provider == "codex" && preset.model == model)
        .collect();

    if codex_presets.is_empty() {
        return Err((
            CandidateSkipReason::UnknownModel,
            format!("Unknown Codex model '{model}' (not in preset catalogue)."),
        ));
    }

    match effort {
        Some(eff) => {
            let expected_flag = format!("model_reasoning_effort=\"{eff}\"");
            codex_presets
                .into_iter()
                .find(|preset| preset.flags.iter().any(|flag| *flag == expected_flag))
                .ok_or_else(|| {
                    (
                        CandidateSkipReason::EffortUnavailable,
                        format!(
                            "Codex model '{model}' does not have an '{eff}' effort preset in the catalogue."
                        ),
                    )
                })
        }
        None => codex_presets
            .into_iter()
            .find(|preset| preset.flags.is_empty())
            .ok_or_else(|| {
                (
                    CandidateSkipReason::EffortUnavailable,
                    format!("Codex model '{model}' has no default-effort preset in the catalogue."),
                )
            }),
    }
}

fn match_claude_preset(
    model: &str,
    effort: Option<&str>,
) -> Result<&'static PresetDefinition, (CandidateSkipReason, String)> {
    let claude_presets: Vec<&'static PresetDefinition> = preset_catalogue()
        .iter()
        .filter(|preset| preset.provider == "claude" && preset.model == model)
        .collect();

    if claude_presets.is_empty() {
        return Err((
            CandidateSkipReason::UnknownModel,
            format!("Unknown Claude model '{model}' (not in preset catalogue)."),
        ));
    }

    match effort {
        Some(eff) => {
            let expected_json = format!("{{\"effortLevel\":\"{eff}\"}}");
            claude_presets
                .into_iter()
                .find(|preset| {
                    preset
                        .flags
                        .windows(2)
                        .any(|pair| pair[0] == "--settings" && pair[1] == expected_json)
                })
                .ok_or_else(|| {
                    (
                        CandidateSkipReason::EffortUnavailable,
                        format!(
                            "Claude model '{model}' does not have an '{eff}' effort preset in the catalogue."
                        ),
                    )
                })
        }
        None => claude_presets
            .into_iter()
            .find(|preset| preset.flags.is_empty())
            .ok_or_else(|| {
                (
                    CandidateSkipReason::EffortUnavailable,
                    format!("Claude model '{model}' has no default-effort preset in the catalogue."),
                )
            }),
    }
}

fn match_cursor_preset(
    model: &str,
    effort: Option<&str>,
) -> Result<&'static PresetDefinition, (CandidateSkipReason, String)> {
    let cursor_presets: Vec<&'static PresetDefinition> = preset_catalogue()
        .iter()
        .filter(|preset| preset.provider == "cursor")
        .collect();

    if let Some(&preset) = cursor_presets.iter().find(|preset| preset.model == model) {
        if let (Some(suffix), Some(requested)) = (extract_effort_suffix(model), effort) {
            if suffix != requested {
                return Err((
                    CandidateSkipReason::EffortUnavailable,
                    format!(
                        "Cursor model '{model}' encodes effort '{suffix}', which conflicts with requested effort '{requested}'."
                    ),
                ));
            }
        }
        return Ok(preset);
    }

    if let Some(requested) = effort {
        let mapped = format!("{model}-{requested}");
        if let Some(&preset) = cursor_presets.iter().find(|preset| preset.model == mapped) {
            return Ok(preset);
        }
    }

    let base = strip_effort_suffix(model);
    let prefix = format!("{base}-");
    if cursor_presets
        .iter()
        .any(|preset| preset.model == base || preset.model.starts_with(&prefix))
    {
        return Err((
            CandidateSkipReason::EffortUnavailable,
            format!(
                "Cursor model '{model}' with effort {:?} is not in the preset catalogue.",
                effort
            ),
        ));
    }

    Err((
        CandidateSkipReason::UnknownModel,
        format!("Unknown Cursor model '{model}' (not in preset catalogue)."),
    ))
}

fn extract_effort_suffix(model: &str) -> Option<&'static str> {
    EFFORT_SUFFIXES
        .iter()
        .copied()
        .find(|suffix| model.ends_with(&format!("-{suffix}")))
}

fn strip_effort_suffix(model: &str) -> &str {
    for suffix in EFFORT_SUFFIXES {
        if let Some(stripped) = model.strip_suffix(&format!("-{suffix}")) {
            return stripped;
        }
    }
    model
}

fn resolve_session_principal(
    roles: &BTreeMap<String, ResolvedRolePreferences>,
    notes: &mut Vec<PreferenceNote>,
) -> SessionPrincipalPreference {
    if let Some(resolved) = roles
        .get("principal")
        .and_then(|role| role.resolved.as_ref())
    {
        return SessionPrincipalPreference {
            role: "principal".to_string(),
            source: ModelPreferencesSourceKind::File,
            cli: resolved.cli.clone(),
            model: resolved.model.clone(),
            effort: resolved.effort.clone(),
            flags: resolved.flags.clone(),
            preset_id: resolved.preset_id.clone(),
        };
    }

    if let Some(resolved) = roles
        .get("principal_design")
        .and_then(|role| role.resolved.as_ref())
    {
        notes.push(PreferenceNote {
            code: "r4_principal_role_mapped".to_string(),
            role: Some("principal_design".to_string()),
            message: "Preference file defines no 'principal' role; using the first valid entry of 'principal_design' as the default session principal.".to_string(),
        });
        return SessionPrincipalPreference {
            role: "principal_design".to_string(),
            source: ModelPreferencesSourceKind::File,
            cli: resolved.cli.clone(),
            model: resolved.model.clone(),
            effort: resolved.effort.clone(),
            flags: resolved.flags.clone(),
            preset_id: resolved.preset_id.clone(),
        };
    }

    builtin_session_principal()
}

pub fn builtin_session_principal() -> SessionPrincipalPreference {
    SessionPrincipalPreference {
        role: "builtin".to_string(),
        source: ModelPreferencesSourceKind::Builtin,
        cli: "codex".to_string(),
        model: CliRegistry::default_model("codex")
            .unwrap_or("gpt-6.2-sol")
            .to_string(),
        effort: None,
        flags: Vec::new(),
        preset_id: Some("codex-gpt-6-2-sol".to_string()),
    }
}

pub fn builtin_default_lineup() -> Vec<LineupSlot> {
    vec![
        LineupSlot {
            slot: "P1".to_string(),
            role: "builtin".to_string(),
            cli: "antigravity".to_string(),
            model: "gemini-4-carbon-high".to_string(),
            effort: Some("high".to_string()),
            flags: Vec::new(),
            preset_id: Some("agy-gemini-4-carbon-high".to_string()),
            orchestrator: None,
        },
        LineupSlot {
            slot: "P2".to_string(),
            role: "builtin".to_string(),
            cli: "codex".to_string(),
            model: "gpt-6.2-sol".to_string(),
            effort: None,
            flags: Vec::new(),
            preset_id: Some("codex-gpt-6-2-sol".to_string()),
            orchestrator: None,
        },
        LineupSlot {
            slot: "P3".to_string(),
            role: "builtin".to_string(),
            cli: "antigravity".to_string(),
            model: "gemini-4-neon-high".to_string(),
            effort: Some("high".to_string()),
            flags: Vec::new(),
            preset_id: Some("agy-gemini-4-neon-high".to_string()),
            orchestrator: None,
        },
        LineupSlot {
            slot: "P4".to_string(),
            role: "builtin".to_string(),
            cli: "codex".to_string(),
            model: "gpt-6.2-sol".to_string(),
            effort: None,
            flags: Vec::new(),
            preset_id: Some("codex-gpt-6-2-sol".to_string()),
            orchestrator: None,
        },
    ]
}

fn build_default_lineup(roles: &BTreeMap<String, ResolvedRolePreferences>) -> Vec<LineupSlot> {
    let valid_for = |role_name: &str| -> Vec<&PreferenceCandidateReport> {
        roles
            .get(role_name)
            .map(|role| {
                role.candidates
                    .iter()
                    .filter(|candidate| candidate.status == CandidateStatus::Ok)
                    .collect()
            })
            .unwrap_or_default()
    };

    let design_valid = valid_for("principal_design");
    let mech_valid = valid_for("principal_mechanical_or_large");

    let mut picked: Vec<(String, &PreferenceCandidateReport)> = Vec::new();
    if let Some(&first_design) = design_valid.first() {
        picked.push(("principal_design".to_string(), first_design));
    }
    if let Some(&first_mech) = mech_valid.first() {
        picked.push(("principal_mechanical_or_large".to_string(), first_mech));
    }
    if let Some(&second_design) = design_valid.get(1) {
        picked.push(("principal_design".to_string(), second_design));
    }
    if let Some((role_name, codex_entry)) = design_valid
        .iter()
        .map(|entry| ("principal_design", *entry))
        .chain(
            mech_valid
                .iter()
                .map(|entry| ("principal_mechanical_or_large", *entry)),
        )
        .find(|(_, entry)| entry.cli == "codex")
    {
        picked.push((role_name.to_string(), codex_entry));
    }

    let mut seen: HashSet<(String, String, Vec<String>)> = HashSet::new();
    let mut slots: Vec<LineupSlot> = Vec::with_capacity(4);
    for (role_name, entry) in picked {
        let key = (entry.cli.clone(), entry.model.clone(), entry.flags.clone());
        if seen.insert(key) {
            slots.push(LineupSlot {
                slot: String::new(),
                role: role_name,
                cli: entry.cli.clone(),
                model: entry.model.clone(),
                effort: entry.effort.clone(),
                flags: entry.flags.clone(),
                preset_id: entry.preset_id.clone(),
                orchestrator: entry.orchestrator.clone(),
            });
        }
    }

    // Pad to 4 from built-in lineup, ensuring at least one codex seat for vendor diversity.
    let builtin = builtin_default_lineup();
    if slots.len() < 4 {
        for fallback in &builtin {
            if slots.len() >= 4 {
                break;
            }
            let key = (
                fallback.cli.clone(),
                fallback.model.clone(),
                fallback.flags.clone(),
            );
            if seen.insert(key) {
                slots.push(fallback.clone());
            }
        }
    }
    while slots.len() < 4 {
        slots.push(builtin[slots.len() % builtin.len()].clone());
    }

    if !slots.iter().any(|slot| slot.cli == "codex") {
        slots[3] = builtin[1].clone();
    }

    for (index, slot) in slots.iter_mut().enumerate() {
        slot.slot = format!("P{}", index + 1);
    }

    slots
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixture copy modeled on the real schema_version 1 file (never reads the operator's file).
    const FIXTURE_SCHEMA_V1_JSON: &str = r#"{
  "_readme": "Fixture copy of schema_version 1 preferences",
  "schema_version": 1,
  "updated": "2026-11-28",
  "note": "Operator note",
  "clis": {
    "antigravity": { "binary": "agy", "notes": "ignored unknown block" }
  },
  "roles": {
    "master_planner": {
      "description": "Master Planner",
      "prefer": [
        {
          "cli": "claude",
          "model": "opus",
          "effort": "max",
          "orchestrator": null,
          "when": "Default.",
          "t3": { "providerInstanceId": "claudeAgent", "model": "claude-opus-5-5" }
        },
        {
          "cli": "antigravity",
          "model": "gemini-pro-orchestrator-neon",
          "effort": "high",
          "orchestrator": { "planner": "gemini-4-neon", "executor": "unconfirmed (Hydrogen assumed)" },
          "when": "Google-led plan fallback."
        }
      ]
    },
    "queen": {
      "description": "Queen",
      "prefer": [
        { "cli": "claude", "model": "opus", "effort": "high", "orchestrator": null, "when": "Default." }
      ]
    },
    "principal_design": {
      "description": "Design principal",
      "prefer": [
        { "cli": "antigravity", "model": "gemini-4-neon-high", "effort": "high", "orchestrator": null, "when": "Default design lane.", "t3": { "ignored": true } },
        { "cli": "antigravity", "model": "gemini-4-carbon-high", "effort": "high", "orchestrator": null, "when": "Second Google seat." },
        { "cli": "codex", "model": "gpt-6.2-sol", "effort": "high", "orchestrator": null, "when": "Vendor diversity seat." }
      ]
    },
    "principal_mechanical_or_large": {
      "description": "Mechanical or large lane",
      "prefer": [
        { "cli": "antigravity", "model": "gemini-pro-orchestrator", "effort": "high", "orchestrator": { "planner": "gemini-4-carbon-high", "executor": "gemini-4-hydrogen-high" }, "when": "Large lanes." },
        { "cli": "antigravity", "model": "gemini-pro-orchestrator-neon", "effort": "high", "orchestrator": { "planner": "gemini-4-neon", "executor": "unconfirmed (Hydrogen assumed)" }, "when": "Hard planning." },
        { "cli": "antigravity", "model": "gemini-4-hydrogen-high", "effort": "high", "orchestrator": null, "when": "Small mechanical." },
        { "cli": "codex", "model": "gpt-6.2-sol", "effort": "medium", "orchestrator": null, "when": "Fallback." }
      ]
    },
    "reviewer_legs": {
      "description": "Review set",
      "prefer": [
        { "cli": "claude", "model": "claude-opus-5-5", "effort": "high", "orchestrator": null, "when": "Anthropic leg." },
        { "cli": "codex", "model": "gpt-6.2-sol", "effort": "high", "orchestrator": null, "when": "OpenAI leg." },
        { "cli": "antigravity", "model": "gemini-4-argon", "effort": "high", "orchestrator": null, "when": "Google leg." }
      ]
    },
    "scouts": {
      "description": "Scout set",
      "prefer": [
        { "cli": "codex", "model": "gpt-6.2-sol", "effort": "xhigh", "orchestrator": null, "lens": "deep", "when": "Deep lens." },
        { "cli": "antigravity", "model": "gemini-4-neon-high", "effort": "high", "orchestrator": null, "lens": "surface", "read_only": "--mode plan", "when": "Surface lens." },
        { "cli": "codex", "model": "gpt-6-luna", "effort": "xhigh", "orchestrator": null, "lens": "breadth", "when": "Breadth lens." }
      ]
    }
  },
  "never": ["gpt-6-astra", "gpt-6.2-astra"],
  "evidence": { "agy_version": "1.5.18" }
}"#;

    fn write_fixture(contents: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model-preferences.json");
        fs::write(&path, contents).unwrap();
        (dir, path)
    }

    #[test]
    fn valid_fixture_resolves_roles_lineup_r4_note_and_r6_mapping() {
        let (_dir, path) = write_fixture(FIXTURE_SCHEMA_V1_JSON);
        let snap = resolve_model_preferences_from_path(Some(&path), None);

        assert_eq!(snap.source.kind, ModelPreferencesSourceKind::File);
        assert_eq!(snap.source.schema_version, Some(1));
        assert_eq!(snap.source.updated.as_deref(), Some("2026-11-28"));
        assert!(snap.source.mtime.is_some());
        assert_eq!(snap.source.content_sha256.as_ref().map(String::len), Some(64));
        assert!(snap.snapshot_at.is_none());

        // master_planner: opus/max is not in catalogue -> effort_unavailable, drops to orchestrator-neon
        let mp = &snap.roles["master_planner"];
        assert_eq!(mp.candidates[0].status, CandidateStatus::Skipped);
        assert_eq!(mp.candidates[0].reason, Some(CandidateSkipReason::EffortUnavailable));
        let mp_resolved = mp.resolved.as_ref().expect("master_planner fallback must resolve");
        assert_eq!(mp_resolved.cli, "antigravity");
        assert_eq!(mp_resolved.model, "gemini-pro-orchestrator-neon");
        assert_eq!(
            mp_resolved.orchestrator.as_ref().and_then(|o| o.executor.as_deref()),
            Some("unconfirmed (Hydrogen assumed)")
        );

        // principal_design resolves to neon-high
        let pd = snap.roles["principal_design"].resolved.as_ref().unwrap();
        assert_eq!(pd.cli, "antigravity");
        assert_eq!(pd.model, "gemini-4-neon-high");
        assert_eq!(pd.preset_id.as_deref(), Some("agy-gemini-4-neon-high"));
        assert!(pd.flags.is_empty());

        // principal_mechanical_or_large resolves to gemini-pro-orchestrator
        let pm = snap.roles["principal_mechanical_or_large"].resolved.as_ref().unwrap();
        assert_eq!(pm.cli, "antigravity");
        assert_eq!(pm.model, "gemini-pro-orchestrator");
        assert_eq!(pm.preset_id.as_deref(), Some("agy-gemini-pro-orchestrator"));

        // reviewer_legs is a set (resolved=None) and maps bare gemini-4-argon + high -> gemini-4-argon-high (R6)
        let legs = &snap.roles["reviewer_legs"];
        assert!(legs.resolved.is_none());
        assert_eq!(legs.candidates.len(), 3);
        assert!(legs.candidates.iter().all(|c| c.status == CandidateStatus::Ok));
        assert_eq!(legs.candidates[2].model, "gemini-4-argon-high");
        assert_eq!(legs.candidates[2].preset_id.as_deref(), Some("agy-gemini-4-argon-high"));

        // scouts is a set (resolved=None) and tolerates extra lens/read_only keys
        let scouts = &snap.roles["scouts"];
        assert!(scouts.resolved.is_none());
        assert_eq!(scouts.candidates.len(), 3);
        assert!(scouts.candidates.iter().all(|c| c.status == CandidateStatus::Ok));

        // defaultLineup: P1 neon-high, P2 orchestrator, P3 carbon-high, P4 codex gpt-6.2-sol high
        assert_eq!(snap.default_lineup.len(), 4);
        assert_eq!(
            snap.default_lineup
                .iter()
                .map(|s| (s.slot.as_str(), s.cli.as_str(), s.model.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("P1", "antigravity", "gemini-4-neon-high"),
                ("P2", "antigravity", "gemini-pro-orchestrator"),
                ("P3", "antigravity", "gemini-4-carbon-high"),
                ("P4", "codex", "gpt-6.2-sol"),
            ]
        );
        assert_eq!(
            snap.default_lineup[3].flags,
            vec!["-c", "model_reasoning_effort=\"high\""]
        );

        // R4 / U2: sessionPrincipal maps to principal_design #1 with info note
        assert_eq!(snap.session_principal.role, "principal_design");
        assert_eq!(snap.session_principal.source, ModelPreferencesSourceKind::File);
        assert_eq!(snap.session_principal.cli, "antigravity");
        assert_eq!(snap.session_principal.model, "gemini-4-neon-high");
        assert!(snap
            .notes
            .iter()
            .any(|note| note.code == "r4_principal_role_mapped"));

        // Exact camelCase contract wire-shape verification
        let wire = serde_json::to_value(&snap).unwrap();
        assert!(wire.get("defaultLineup").is_some());
        assert!(wire.get("sessionPrincipal").is_some());
        assert!(wire.get("snapshotAt").is_some());
        assert!(wire["source"].get("schemaVersion").is_some());
        assert!(wire["source"].get("contentSha256").is_some());
    }

    #[test]
    fn missing_file_falls_back_to_builtin_with_warning() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.json");
        let snap = resolve_model_preferences_from_path(Some(&missing), None);

        assert_eq!(snap.source.kind, ModelPreferencesSourceKind::Builtin);
        assert_eq!(snap.session_principal.cli, "codex");
        assert_eq!(snap.session_principal.model, "gpt-6.2-sol");
        assert_eq!(snap.default_lineup.len(), 4);
        assert_eq!(snap.warnings.len(), 1);
        assert_eq!(snap.warnings[0].code, PreferenceWarningCode::FileMissing);
        assert!(snap.warnings[0].role.is_none());
    }

    #[test]
    fn invalid_json_falls_back_to_builtin_with_warning() {
        let (_dir, path) = write_fixture("{ not valid json");
        let snap = resolve_model_preferences_from_path(Some(&path), None);

        assert_eq!(snap.source.kind, ModelPreferencesSourceKind::Builtin);
        assert_eq!(snap.warnings.len(), 1);
        assert_eq!(snap.warnings[0].code, PreferenceWarningCode::InvalidJson);
    }

    #[test]
    fn unsupported_schema_version_falls_back_to_builtin_with_warning() {
        let (_dir, path) = write_fixture(r#"{"schema_version": 99, "roles": {}}"#);
        let snap = resolve_model_preferences_from_path(Some(&path), None);

        assert_eq!(snap.source.kind, ModelPreferencesSourceKind::Builtin);
        assert_eq!(snap.warnings.len(), 1);
        assert_eq!(
            snap.warnings[0].code,
            PreferenceWarningCode::UnsupportedSchemaVersion
        );
    }

    #[test]
    fn unknown_model_never_listed_unknown_cli_and_effort_unavailable_skip_to_next_candidate() {
        let fixture = r#"{
  "schema_version": 1,
  "updated": "2026-11-28",
  "never": ["gpt-6.2-astra", "gemini-4-argon-low"],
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
        { "cli": "bogus_cli", "model": "anything", "effort": "high" },
        { "cli": "codex", "model": "gpt-6.2-astra", "effort": "high" },
        { "cli": "antigravity", "model": "gemini-9-nonexistent", "effort": "high" },
        { "cli": "antigravity", "model": "gemini-4-neon-high", "effort": "low" },
        { "cli": "antigravity", "model": "gemini-4-carbon", "effort": "xhigh" },
        { "cli": "codex", "model": "gpt-6-luna", "effort": "ultra" },
        { "cli": "antigravity", "model": "gemini-4-neon-high", "effort": "high" }
      ]
    },
    "principal_mechanical_or_large": {
      "prefer": [
        { "cli": "antigravity", "model": "gemini-4-argon", "effort": "low" },
        { "cli": "codex", "model": "gpt-6.2-sol", "effort": "medium" }
      ]
    }
  }
}"#;
        let (_dir, path) = write_fixture(fixture);
        let snap = resolve_model_preferences_from_path(Some(&path), None);

        assert_eq!(snap.source.kind, ModelPreferencesSourceKind::File);

        let design = &snap.roles["principal_design"];
        let reasons: Vec<Option<CandidateSkipReason>> =
            design.candidates.iter().map(|c| c.reason).collect();
        assert_eq!(
            reasons,
            vec![
                Some(CandidateSkipReason::UnknownCli),
                Some(CandidateSkipReason::NeverListed),
                Some(CandidateSkipReason::UnknownModel),
                Some(CandidateSkipReason::EffortUnavailable),
                Some(CandidateSkipReason::EffortUnavailable),
                Some(CandidateSkipReason::EffortUnavailable),
                None,
            ]
        );
        let design_resolved = design.resolved.as_ref().unwrap();
        assert_eq!(design_resolved.cli, "antigravity");
        assert_eq!(design_resolved.model, "gemini-4-neon-high");

        // Effort-mapped agy model caught by `never` ("gemini-4-argon-low")
        let mech = &snap.roles["principal_mechanical_or_large"];
        assert_eq!(mech.candidates[0].reason, Some(CandidateSkipReason::NeverListed));
        let mech_resolved = mech.resolved.as_ref().unwrap();
        assert_eq!(mech_resolved.cli, "codex");
        assert_eq!(mech_resolved.model, "gpt-6.2-sol");
        assert_eq!(
            mech_resolved.flags,
            vec!["-c", "model_reasoning_effort=\"medium\""]
        );

        let codes: Vec<PreferenceWarningCode> = snap.warnings.iter().map(|w| w.code).collect();
        assert!(codes.contains(&PreferenceWarningCode::UnknownCli));
        assert!(codes.contains(&PreferenceWarningCode::NeverListed));
        assert!(codes.contains(&PreferenceWarningCode::UnknownModel));
        assert!(codes.contains(&PreferenceWarningCode::EffortUnavailable));
    }
}
