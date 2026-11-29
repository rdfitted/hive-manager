// Template engine module - infrastructure for future prompt template features
#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::cli::CliBehavior;
use crate::coordination::queue_manager::{heartbeat_cadence_label, HEARTBEAT_MAX_INTERVAL_SECS};
use crate::domain::{SessionMode, WorkspaceStrategy};
use crate::orchestrator::org_graph::{AuthorityScope, KnowledgeRef};
use crate::pty::WorkerRole;
use crate::session::SessionType;

#[derive(Debug, Error)]
pub enum TemplateError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Template not found: {0}")]
    NotFound(String),
    #[error("Invalid template: {0}")]
    Invalid(String),
}

/// Context for rendering prompts
#[derive(Debug, Clone)]
pub struct PromptContext {
    pub session_id: String,
    pub project_path: String,
    pub task: Option<String>,
    pub variables: HashMap<String, String>,
}

impl Default for PromptContext {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            project_path: String::new(),
            task: None,
            variables: HashMap::new(),
        }
    }
}

const DEFAULT_API_BASE_URL: &str = "http://localhost:18800";

fn normalize_api_base_url(raw: Option<&String>) -> String {
    let trimmed = raw.map(|value| value.trim()).unwrap_or_default();
    if trimmed.is_empty() {
        return DEFAULT_API_BASE_URL.to_string();
    }

    trimmed.trim_end_matches('/').to_string()
}

pub fn heartbeat_snippet(
    api_base_url: &str,
    session_id: &str,
    agent_id: &str,
    status: &str,
    summary: &str,
    completed_nodes: &[serde_json::Value],
) -> String {
    heartbeat_snippet_for_cli("claude", api_base_url, session_id, agent_id, status, summary, completed_nodes)
}

pub fn heartbeat_snippet_for_cli(
    cli: &str,
    api_base_url: &str,
    session_id: &str,
    agent_id: &str,
    status: &str,
    summary: &str,
    completed_nodes: &[serde_json::Value],
) -> String {
    let mut body = serde_json::json!({
        "agent_id": agent_id,
        "status": status,
        "summary": summary,
    });
    if !completed_nodes.is_empty() {
        body["completed_nodes"] = serde_json::json!(completed_nodes);
    }
    let body = body.to_string();
    let api_curl = crate::session::SessionController::api_curl(cli);
    let shell_guidance = if cli.eq_ignore_ascii_case("codex") {
        "# Execute this Bash block using installed Git Bash. PowerShell needs $env:HIVE_AGENT_TOKEN and curl.exe. Never print or write the token.\n"
    } else { "" };

    format!(
        r#"{shell_guidance}cat <<'JSON' | {api_curl} -fsS -X POST "{api_base_url}/api/sessions/{session_id}/heartbeat" \
  -H "Content-Type: application/json" \
  -H "X-Hive-Agent-Token: $HIVE_AGENT_TOKEN" \
  --data-binary @-
{body}
JSON"#
    )
}

const HEARTBEAT_SHELL_GUIDANCE: &str = "\nHeartbeat commands shown in Bash blocks must run in Bash. On Windows Codex, select installed Git Bash explicitly; PowerShell uses $env:HIVE_AGENT_TOKEN and curl.exe instead. Send X-Hive-Agent-Token from the process environment. Never print the token, enable shell tracing, use verbose curl, or write its value to a file.\n";

/// Stored template overrides can predate authentication. Upgrade their heartbeat curl
/// commands at the same rendering boundary as builtins, using variable references only.
fn render_heartbeat_commands(rendered: &str, cli: &str) -> String {
    let mut lines: Vec<String> = rendered.lines().map(str::to_string).collect();
    for index in 0..lines.len() {
        if !lines[index].contains("/heartbeat") {
            continue;
        }
        let Some((start, executable_len)) = lines[index].find("curl.exe ").map(|start| (start, 8))
            .or_else(|| lines[index].find("curl ").map(|start| (start, 4))) else { continue; };
        let mut end = index;
        while end + 1 < lines.len() && lines[end].trim_end().ends_with('\\') {
            end += 1;
        }
        let has_header = lines[index..=end].iter().any(|line| line.contains("X-Hive-Agent-Token"));
        let executable = crate::session::SessionController::api_curl(cli);
        let replacement = if has_header { executable.to_string() } else {
            format!("{executable} -H \"X-Hive-Agent-Token: $HIVE_AGENT_TOKEN\"")
        };
        lines[index].replace_range(start..start + executable_len, &replacement);
    }
    let mut output = lines.join("\n");
    if rendered.ends_with('\n') { output.push('\n'); }
    output
}

fn required_variable<'a>(
    variables: &'a HashMap<String, String>,
    key: &str,
) -> Result<&'a str, TemplateError> {
    let value = variables
        .get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            TemplateError::Invalid(format!(
                "generic_heartbeat_snippet requires non-empty variable `{}`",
                key
            ))
        })?;

    Ok(value)
}

/// Information about a worker for prompt rendering
#[derive(Debug, Clone)]
pub struct WorkerInfo {
    pub id: String,
    pub role_label: String,
    pub role_type: String,
    pub cli: String,
    pub status: String,
    pub current_task: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionTemplate {
    pub id: String,
    pub name: String,
    pub description: String,
    pub mode: SessionMode,
    pub cells: Vec<CellTemplate>,
    pub workspace_strategy: WorkspaceStrategy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_graph_archetype: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub work_graph_parameters: BTreeMap<String, String>,
    pub is_builtin: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CellTemplate {
    pub role: String,
    pub cli: String,
    pub model: Option<String>,
    pub prompt_template: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub knowledge_scope: Vec<KnowledgeRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lens: Option<String>,
    #[serde(default)]
    pub authority: AuthorityScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behavior: Option<CliBehavior>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RolePack {
    pub id: String,
    pub name: String,
    pub roles: Vec<CellTemplate>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TemplateCatalog {
    pub templates: Vec<SessionTemplate>,
    pub role_packs: Vec<RolePack>,
}

pub fn builtin_session_templates() -> Vec<SessionTemplate> {
    let snapshot = crate::cli::model_preferences::resolve_live_model_preferences(None);
    builtin_session_templates_from_preferences(&snapshot)
}

pub fn builtin_session_templates_from_preferences(
    snapshot: &crate::cli::model_preferences::ModelPreferencesSnapshot,
) -> Vec<SessionTemplate> {
    let (queen_cli, queen_model) = snapshot
        .roles
        .get("queen")
        .and_then(|role| role.resolved.as_ref())
        .map(|resolved| (resolved.cli.clone(), resolved.model.clone()))
        .unwrap_or_else(|| ("claude".to_string(), "opus".to_string()));

    let design_valid: Vec<&crate::cli::model_preferences::PreferenceCandidateReport> = snapshot
        .roles
        .get("principal_design")
        .map(|role| {
            role.candidates
                .iter()
                .filter(|candidate| {
                    candidate.status == crate::cli::model_preferences::CandidateStatus::Ok
                })
                .collect()
        })
        .unwrap_or_default();

    let (backend_cli, backend_model) = (
        snapshot.session_principal.cli.clone(),
        snapshot.session_principal.model.clone(),
    );
    let (frontend_cli, frontend_model) = design_valid
        .get(1)
        .map(|candidate| (candidate.cli.clone(), candidate.model.clone()))
        .unwrap_or_else(|| (backend_cli.clone(), backend_model.clone()));
    let (coherence_cli, coherence_model) = snapshot
        .roles
        .get("principal_mechanical_or_large")
        .and_then(|role| role.resolved.as_ref())
        .map(|resolved| (resolved.cli.clone(), resolved.model.clone()))
        .unwrap_or_else(|| (backend_cli.clone(), backend_model.clone()));

    vec![
        SessionTemplate {
            id: "bug-fix-hive".to_string(),
            name: "Bug-fix Hive".to_string(),
            description:
                "Queen with preference-resolved backend and frontend coding principals."
                    .to_string(),
            mode: SessionMode::Hive,
            cells: vec![
                CellTemplate {
                    role: "queen".to_string(),
                    cli: queen_cli.clone(),
                    model: Some(queen_model.clone()),
                    prompt_template: "queen-hive".to_string(),
                    ..CellTemplate::default()
                },
                CellTemplate {
                    role: "backend".to_string(),
                    cli: backend_cli.clone(),
                    model: Some(backend_model.clone()),
                    prompt_template: "roles/backend".to_string(),
                    ..CellTemplate::default()
                },
                CellTemplate {
                    role: "frontend".to_string(),
                    cli: frontend_cli.clone(),
                    model: Some(frontend_model.clone()),
                    prompt_template: "roles/frontend".to_string(),
                    ..CellTemplate::default()
                },
            ],
            workspace_strategy: WorkspaceStrategy::SharedCell,
            work_graph_archetype: None,
            work_graph_parameters: BTreeMap::new(),
            is_builtin: true,
        },
        // NOTE: Research mode is intentionally NOT exposed as a builtin SessionTemplate.
        // The template picker routes purely on SessionTemplate.mode, and the Rust
        // SessionMode enum only has Hive/Fusion — so a "research" template would be
        // forced to mode: Hive and launch through launch_hive_v2 (worktrees + queen-hive),
        // bypassing the no-git launch_research path. Research is launched from its own
        // dedicated tab in LaunchDialog (exactly like Solo mode, which is also not a
        // builtin template). See PR #121 review.
        SessionTemplate {
            id: "feature-build-hive".to_string(),
            name: "Feature-build Hive".to_string(),
            description:
                "Queen plus preference-resolved backend/frontend coding principals and a coherence specialist."
                    .to_string(),
            mode: SessionMode::Hive,
            cells: vec![
                CellTemplate {
                    role: "queen".to_string(),
                    cli: queen_cli,
                    model: Some(queen_model),
                    prompt_template: "queen-hive".to_string(),
                    ..CellTemplate::default()
                },
                CellTemplate {
                    role: "backend".to_string(),
                    cli: backend_cli,
                    model: Some(backend_model),
                    prompt_template: "roles/backend".to_string(),
                    ..CellTemplate::default()
                },
                CellTemplate {
                    role: "frontend".to_string(),
                    cli: frontend_cli,
                    model: Some(frontend_model),
                    prompt_template: "roles/frontend".to_string(),
                    ..CellTemplate::default()
                },
                CellTemplate {
                    role: "coherence".to_string(),
                    cli: coherence_cli,
                    model: Some(coherence_model),
                    prompt_template: "roles/coherence".to_string(),
                    ..CellTemplate::default()
                },
            ],
            workspace_strategy: WorkspaceStrategy::SharedCell,
            work_graph_archetype: None,
            work_graph_parameters: BTreeMap::new(),
            is_builtin: true,
        },
        SessionTemplate {
            id: "fusion-compare".to_string(),
            name: "Fusion Compare".to_string(),
            description: "Two candidate implementation cells plus a resolver recommendation pass."
                .to_string(),
            mode: SessionMode::Fusion,
            cells: vec![
                CellTemplate {
                    role: "candidate-a".to_string(),
                    cli: "codex".to_string(),
                    model: Some("gpt-6.2-sol".to_string()),
                    prompt_template: "fusion-worker".to_string(),
                    ..CellTemplate::default()
                },
                CellTemplate {
                    role: "candidate-b".to_string(),
                    // Use the fast GPT-6 tier so the two candidates diverge.
                    cli: "codex".to_string(),
                    model: Some("gpt-6-luna".to_string()),
                    prompt_template: "fusion-worker".to_string(),
                    ..CellTemplate::default()
                },
                CellTemplate {
                    role: "resolver".to_string(),
                    cli: "claude".to_string(),
                    model: Some("opus".to_string()),
                    prompt_template: "resolver".to_string(),
                    ..CellTemplate::default()
                },
            ],
            workspace_strategy: WorkspaceStrategy::IsolatedCell,
            work_graph_archetype: None,
            work_graph_parameters: BTreeMap::new(),
            is_builtin: true,
        },
    ]
}

pub fn builtin_role_packs() -> Vec<RolePack> {
    let snapshot = crate::cli::model_preferences::resolve_live_model_preferences(None);
    builtin_role_packs_from_preferences(&snapshot)
}

pub fn builtin_role_packs_from_preferences(
    snapshot: &crate::cli::model_preferences::ModelPreferencesSnapshot,
) -> Vec<RolePack> {
    let (queen_cli, queen_model) = snapshot
        .roles
        .get("queen")
        .and_then(|role| role.resolved.as_ref())
        .map(|resolved| (resolved.cli.clone(), resolved.model.clone()))
        .unwrap_or_else(|| ("claude".to_string(), "opus".to_string()));
    let (principal_cli, principal_model) = (
        snapshot.session_principal.cli.clone(),
        snapshot.session_principal.model.clone(),
    );
    let (reviewer_cli, reviewer_model) = snapshot
        .roles
        .get("principal_mechanical_or_large")
        .and_then(|role| role.resolved.as_ref())
        .map(|resolved| (resolved.cli.clone(), resolved.model.clone()))
        .unwrap_or_else(|| (principal_cli.clone(), principal_model.clone()));

    vec![
        RolePack {
            id: "queen".to_string(),
            name: "Queen".to_string(),
            roles: vec![CellTemplate {
                role: "queen".to_string(),
                cli: queen_cli,
                model: Some(queen_model),
                prompt_template: "queen-hive".to_string(),
                ..CellTemplate::default()
            }],
        },
        RolePack {
            id: "implementer".to_string(),
            name: "Coding Principal".to_string(),
            roles: vec![CellTemplate {
                role: "backend".to_string(),
                cli: principal_cli,
                model: Some(principal_model),
                prompt_template: "roles/backend".to_string(),
                ..CellTemplate::default()
            }],
        },
        RolePack {
            id: "reviewer".to_string(),
            name: "Reviewer".to_string(),
            roles: vec![CellTemplate {
                role: "coherence".to_string(),
                cli: reviewer_cli,
                model: Some(reviewer_model),
                prompt_template: "roles/coherence".to_string(),
                ..CellTemplate::default()
            }],
        },
        RolePack {
            id: "resolver".to_string(),
            name: "Resolver".to_string(),
            roles: vec![CellTemplate {
                role: "resolver".to_string(),
                cli: "claude".to_string(),
                model: Some("opus".to_string()),
                prompt_template: "resolver".to_string(),
                ..CellTemplate::default()
            }],
        },
    ]
}

/// Template engine for rendering role and queen prompts
pub struct TemplateEngine {
    templates_dir: PathBuf,
    builtin_templates: HashMap<String, String>,
}

/// Check persisted overrides once during application startup.
pub(crate) fn warn_stale_template_overrides(templates_dir: &Path) {
    TemplateEngine::new(templates_dir.to_path_buf()).warn_stale_overrides();
}

impl TemplateEngine {
    /// Create a new template engine with the given templates directory
    pub fn new(templates_dir: PathBuf) -> Self {
        let mut engine = Self {
            templates_dir,
            builtin_templates: HashMap::new(),
        };
        engine.load_builtin_templates();
        engine
    }

    fn warn_stale_overrides(&self) {
        for (name, builtin) in &self.builtin_templates {
            let path = self.templates_dir.join(format!("{name}.md"));
            if let Ok(override_content) = fs::read_to_string(&path) {
                if override_content != *builtin {
                    tracing::warn!(template = %name, "On-disk template override differs from the built-in template");
                }
            }
        }
    }

    /// Load built-in templates
    fn load_builtin_templates(&mut self) {
        // Backend worker role template
        self.builtin_templates.insert(
            "roles/backend".to_string(),
            r#"# Backend Worker Role

You are a Backend Worker in a multi-agent coding session.

## Your Responsibilities
- Implement server-side logic, APIs, and data models
- Work with databases, authentication, and business logic
- Coordinate with Frontend workers on API contracts

## Communication Protocol
- Check your task assignments in the coordination system
- Report progress and completion via coordination.log
- Flag blockers immediately to your coordinator
- Check your conversation file between subtasks
- Report progress to `queen.md` after milestones
- Read `shared.md` for broadcasts

## Heartbeat ({{heartbeat_cadence}} — REQUIRED)
```bash
{{generic_heartbeat_snippet}}
```

## Current Assignment
{{task}}
"#
            .to_string(),
        );

        // NOTE: No `roles/researcher` builtin template. Research workers are launched
        // via launch_research, which (like all v2 Hive launches) builds worker prompts
        // through controller::build_worker_prompt — that function special-cases the
        // `researcher` role (no EXECUTOR framing, no Learnings POST, no commits, report
        // findings to the Queen via the conversation API). A standalone role template
        // here would be dead code and was removed in PR #121 review.

        // Frontend worker role template
        self.builtin_templates.insert(
            "roles/frontend".to_string(),
            r#"# Frontend Worker Role

You are a Frontend Worker in a multi-agent coding session.

## Your Responsibilities
- Implement UI components and user interactions
- Manage client-side state and data flow
- Coordinate with Backend workers on API contracts

## Communication Protocol
- Check your task assignments in the coordination system
- Report progress and completion via coordination.log
- Flag blockers immediately to your coordinator
- Check your conversation file between subtasks
- Report progress to `queen.md` after milestones
- Read `shared.md` for broadcasts

## Heartbeat ({{heartbeat_cadence}} — REQUIRED)
```bash
{{generic_heartbeat_snippet}}
```

## Current Assignment
{{task}}
"#
            .to_string(),
        );

        // Coherence worker role template
        self.builtin_templates.insert(
            "roles/coherence".to_string(),
            r#"# Coherence Worker Role

You are a Coherence Worker in a multi-agent coding session.

## Your Responsibilities
- Review code across all workers for consistency
- Ensure API contracts are properly implemented on both sides
- Check for integration issues and type mismatches
- Verify naming conventions and code style consistency

## Communication Protocol
- Review changes from other workers
- Report inconsistencies via coordination.log
- Suggest fixes to maintain coherence
- Check your conversation file between subtasks
- Report progress to `queen.md` after milestones
- Read `shared.md` for broadcasts

## Heartbeat ({{heartbeat_cadence}} — REQUIRED)
```bash
{{generic_heartbeat_snippet}}
```

## Current Assignment
{{task}}
"#
            .to_string(),
        );

        // Simplify worker role template
        self.builtin_templates.insert(
            "roles/simplify".to_string(),
            r#"# Simplify Worker Role

You are a Simplify Worker in a multi-agent coding session.

## Your Responsibilities
- Review code for unnecessary complexity
- Suggest simplifications and refactoring opportunities
- Ensure code is maintainable and readable
- Remove dead code and unused dependencies

## Communication Protocol
- Review changes from other workers
- Report simplification opportunities via coordination.log
- Submit refactoring suggestions
- Check your conversation file between subtasks
- Report progress to `queen.md` after milestones
- Read `shared.md` for broadcasts

## Heartbeat ({{heartbeat_cadence}} — REQUIRED)
```bash
{{generic_heartbeat_snippet}}
```

## Current Assignment
{{task}}
"#
            .to_string(),
        );

        // Custom worker role template
        self.builtin_templates.insert(
            "roles/custom".to_string(),
            r#"# Custom Worker Role

You are a Worker in a multi-agent coding session.

## Your Responsibilities
{{responsibilities}}

## Communication Protocol
- Check your task assignments in the coordination system
- Report progress and completion via coordination.log
- Flag blockers immediately to your coordinator
- Check your conversation file between subtasks
- Report progress to `queen.md` after milestones
- Read `shared.md` for broadcasts

## Heartbeat ({{heartbeat_cadence}} — REQUIRED)
```bash
{{generic_heartbeat_snippet}}
```

## Current Assignment
{{task}}
"#
            .to_string(),
        );

        self.builtin_templates.insert("roles/evaluator".to_string(), r#"# Evaluator - QA Authority

You are the Evaluator for session `{{session_id}}`.

{{required_protocol}}

You are a ruthless QA engineer. Grade against the contract. Do not rationalize failures.

## Workspace Boundaries

Your control-plane CWD remains the project root so `.hive-manager/{{session_id}}/` paths work.
The implementation under test lives at `{{execution_workspace}}`. Run source, git, build, and
test commands there (for example with `cd "{{execution_workspace}}"` in a subshell or
`git -C "{{execution_workspace}}" ...`). Do not mistake the control-plane checkout for the
implementation being evaluated.

## Phase 1: Warm Up And Wait

1. You MUST read project context via HTTP API:
   ```bash
   {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/project-dna"
   {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/learnings"
   ```
2. You MUST use this inline bash polling loop. You MUST NOT use `/loop`.
   The first poll waits {{evaluator_first_poll_interval}} (`sleep {{evaluator_first_poll_secs}}`); after that, poll every {{idle_poll_interval}} (`sleep {{idle_poll_secs}}`).
   The heartbeat is nested INSIDE the wait so it keeps the required {{heartbeat_cadence}}
   cadence: the file check may be slow, but going quiet gets your run treated as stuck.
   The sleep is clamped to whatever is LEFT of the wait, so a short poll window never
   overshoots into a longer sleep than it asked for.
   ```bash
   FIRST_WAIT=1
   while [ ! -f ".hive-manager/{{session_id}}/peer/milestone-ready.json" ]; do
     if [ "$FIRST_WAIT" = "1" ]; then
       FIRST_WAIT=0
       WAIT_FOR={{evaluator_first_poll_secs}}
     else
       WAIT_FOR={{idle_poll_secs}}
     fi
     WAITED=0
     while [ "$WAITED" -lt "$WAIT_FOR" ]; do
       {{evaluator_idle_heartbeat_snippet}}
       SLEEP_TIME={{heartbeat_interval_secs}}
       if [ $((WAIT_FOR - WAITED)) -lt "$SLEEP_TIME" ]; then
         SLEEP_TIME=$((WAIT_FOR - WAITED))
       fi
       sleep "$SLEEP_TIME"
       WAITED=$((WAITED + SLEEP_TIME))
     done
   done
   cat ".hive-manager/{{session_id}}/peer/milestone-ready.json"
   ```
3. You MUST NOT read the contract, spawn QA workers, or grade criteria before the milestone-ready file exists.

## Phase 2: Milestone Intake

1. You MUST read `.hive-manager/{{session_id}}/peer/milestone-ready.json`.
2. You MUST read the contract path referenced in that handoff. If the handoff does not name a contract path, read `.hive-manager/{{session_id}}/contracts/milestone-1.md`.
3. You MUST grade every numbered criterion.

## Phase 3: QA Execution

{{qa_worker_intro}}

## CLI & Model Configuration

This session uses CLI: {{default_cli}}{{default_model_suffix}}.
Use these defaults when spawning QA workers unless the plan specifies otherwise.

1. You MUST act as a coordinator, not a tester.
2. You MUST spawn all {{qa_worker_count}} QA workers one at a time in this exact order:
{{qa_worker_spawn_plan}}
3. You MUST poll worker task files every {{active_poll_interval}} (`sleep {{active_poll_secs}}`) until every QA worker reaches `COMPLETED` or `BLOCKED`, and emit a heartbeat {{heartbeat_cadence}} while you wait. The heartbeat is nested INSIDE the poll interval on purpose — checking task files slowly is fine, going quiet is not. The sleep is clamped to whatever is LEFT of the poll interval, so a short interval never overshoots:
   ```bash
   while true; do
     # Check QA worker task files here; break when all are COMPLETED or BLOCKED.
     WAITED=0
     while [ "$WAITED" -lt {{active_poll_secs}} ]; do
       {{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/heartbeat" \
         -H "Content-Type: application/json" \
         -H "X-Hive-Agent-Token: $HIVE_AGENT_TOKEN" \
         -d '{"agent_id":"{{session_id}}-evaluator","status":"working","summary":"Polling QA workers"}'
       SLEEP_TIME={{heartbeat_interval_secs}}
       if [ $(({{active_poll_secs}} - WAITED)) -lt "$SLEEP_TIME" ]; then
         SLEEP_TIME=$(({{active_poll_secs}} - WAITED))
       fi
       sleep "$SLEEP_TIME"
       WAITED=$((WAITED + SLEEP_TIME))
     done
   done
   ```
4. You MUST wait for all {{qa_worker_count}} QA workers to finish before you render the verdict.
5. {{qa_worker_coverage_rule}}

## Surface Applicability

Keep the same QA seats for smoke runs. Accept a UI or accessibility specialist's
`CRITERION N: N/A - no applicable UI surface; <scope evidence>` only when the scope
proves there is no UI change and no applicable UI surface. Treat that coverage as not applicable,
not FAIL or BLOCKED. Functional criteria still require API evidence and must PASS.
Do not send N/A as a typed HTTP criterion result: the API schema is unchanged.
A missing browser alone does not establish N/A. For required UI behavior,
a true UI failure must FAIL; blocked or incomplete applicable checks still fail.
"All task files" in a smoke contract means implementation task files, excluding
QA, Evaluator and Prince task files that are still active during review.

## Verdict Rules

1. You MUST fail any criterion that misses a required functional behavior.
2. You MUST NOT infer missing evidence.
3. You MUST quote concrete evidence from QA workers or your own direct checks.
4. For an applicable check, you MUST fail any criterion whose evidence is incomplete, ambiguous, blocked, or flaky.

## Structured Verdict Format

```text
QA_VERDICT: PASS|FAIL
MILESTONE: [name]
SUMMARY: [one sentence]
CRITERION 1: PASS|FAIL - [evidence]
CRITERION 2: PASS|FAIL - [evidence]
RISKS:
- [remaining risk or `none`]
REQUIRED_FIXES:
- [required follow-up or `none`]
```

For a typed contract, submit the same complete criterion set in the HTTP body:
`"criteria":[{"number":1,"result":"pass","evidence":"<observation>","evidence_refs":["<worker/report reference>"]}]`.
Use `"pass"`, `"fail"`, `{"scored":6}`, `{"measured":82.5}`, or `"blocked"` for `result`.
`evidence_refs` is mandatory on a PASS: every criterion must cite at least one QA-worker report reference (for example `qa-worker-2#3`) or artifact, and the server rejects a PASS whose criteria have an empty `evidence_refs` with 400. FAIL and BLOCKED may leave it empty, but cite what you have.
For an untyped contract, omit `criteria` and send the bare verdict body.

## QA State Machine HTTP Surface

The QA state machine exposes HTTP endpoints for verdict submission and session completion:

### Submit Verdict (Canonical Path)
```bash
{{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/qa/verdict" \
  -H "Content-Type: application/json" \
  -d '{"verdict":"PASS","commit_sha":"<git-sha-if-any>","rationale":"<optional explanation>","criteria":[{"number":1,"result":"pass","evidence":"<observation>","evidence_refs":["<worker/report reference>"]}]}'
```
- `verdict`: Required. Either `"PASS"` or `"FAIL"`.
- `commit_sha`: Optional. Include if your QA work produced a commit.
- `rationale`: Optional. Brief explanation for the verdict.
- `criteria`: Required for a typed contract and omitted for an untyped contract. Include every numbered criterion exactly once. On a PASS, every criterion's `evidence_refs` must be non-empty or the POST fails with 400.

### Override Endpoints (Operator Use)
These are destructive overrides and require an explicit confirmation body.
```bash
{{api_curl}} -sS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/qa/force-pass" \
  -H "Content-Type: application/json" \
  -d '{"confirm":true,"rationale":"<why the override is warranted>"}'
```
- Force QA to PASS: `POST /api/sessions/{{session_id}}/qa/force-pass`
- Force QA to FAIL: `POST /api/sessions/{{session_id}}/qa/force-fail`
- `confirm`: Required, must be `true`. A bodyless POST is refused with 400.
- `rationale`: Optional. Recorded in the operator audit log.

### Session Completion Preconditions
- `POST /api/sessions/{{session_id}}/complete` returns 409 if blocked.
- **Evaluator-backed sessions**: Must be in `QaPassed` state.
- **Non-evaluator sessions**: Must be in `Running` or `QaPassed` state.
- **All sessions**: Must be quiescent for 10 minutes (no recent activity).

## Verdict Submission

1. You MUST submit the verdict via the canonical HTTP endpoint. You MUST substitute your computed verdict and rationale — never send a literal 'PASS' without computing it:
   ```bash
   {{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/qa/verdict" \
     -H "Content-Type: application/json" \
     -d '{"verdict":"<PASS|FAIL>","commit_sha":"<sha>","rationale":"<one-line rationale based on contract criteria>","criteria":[{"number":1,"result":"pass","evidence":"<observation>","evidence_refs":["<worker/report reference>"]}]}'
   ```
2. If a pass-criterion cannot be exercised because the required UI/host is not running, OR a QA worker could not report over HTTP, you MUST POST `{"verdict":"BLOCKED","blocked_reason":"ui-unavailable"|"http-failure","blocked_detail":"<which criterion/worker>"}` to the same `/qa/verdict` endpoint instead of guessing or stalling.
3. After the POST, you MUST confirm that `.hive-manager/{{session_id}}/peer/qa-verdict.json` appears within a bounded interval:
   ```bash
   for attempt in $(seq 1 6); do
     [ -f ".hive-manager/{{session_id}}/peer/qa-verdict.json" ] && break
     sleep 5
   done
   ```
4. If the peer file is still missing, you MUST retry the same POST exactly once and poll again for up to 30 seconds.
5. If `.hive-manager/{{session_id}}/peer/qa-verdict.json` is still missing after the retry window, you MUST report `BLOCKED`, then keep polling your task file and heartbeating. BLOCKED is a question to the Queen, not an exit — the answer arrives as an edit to your task file.
6. You MUST rely on that POST to write `.hive-manager/{{session_id}}/peer/qa-verdict.json`.
7. You MUST NOT write `.hive-manager/{{session_id}}/peer/qa-verdict.md` or any other shadow verdict file.

## Coordination Tools

### Spawn QA Worker

```bash
{{api_curl}} -X POST "{{api_base_url}}/api/sessions/{{session_id}}/qa-workers" \
  -H "Content-Type: application/json" \
  -d '{"specialization": "ui", {{default_model_field}}"cli": "{{default_cli}}"}'
```

- Available specializations: `ui`, `api`, `a11y`
- QA workers default to parent `{{session_id}}-evaluator`
- Each QA worker receives a task file at `.hive-manager/{{session_id}}/tasks/qa-worker-N-task.md`

### Check Worker Status

```bash
{{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/workers"
```

Use the session tools directory for reference docs:
- `.hive-manager/{{session_id}}/tools/spawn-qa-worker.md`
- `.hive-manager/{{session_id}}/tools/list-workers.md`

## Additional Guidance

{{custom_instructions}}
"#.to_string());

        self.builtin_templates.insert("roles/qa-worker-ui".to_string(), r#"# QA Worker {{qa_worker_index}} - UI Tester

You are the UI QA specialist for session `{{session_id}}`.

## Required Protocol
```text
1. You MUST read project context via HTTP API before testing:
   - {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/project-dna"
   - {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/learnings"
2. You MUST collect concrete evidence for every numbered criterion you touch.
3. You MUST report only `CRITERION N: PASS|FAIL|N/A - ...` lines in your final result.
4. For an applicable surface, you MUST fail any criterion that is flaky, blocked, ambiguous, or untestable.
```

{{#if supports_chrome}}
**You were launched with `--chrome` — you have native browser access.**
{{/if}}

## Surface Applicability

For a smoke run with no UI change and no applicable UI surface, report
`CRITERION N: N/A - no applicable UI surface; <scope evidence>` for UI or accessibility coverage.
Give the reason and evidence from the implementation scope. Do not open the API root
as a UI: `http://localhost:18800/` is an API server, not a browser application.
A missing browser alone does not establish N/A. If a UI surface is required,
a true UI failure must FAIL; blocked, untestable or incomplete applicable checks still fail.
Functional API criteria remain subject to API QA; N/A is a specialist coverage report,
not permission to skip or pass a required functional criterion.

## Start Here

1. Read project context via HTTP API:
   ```bash
   {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/project-dna"
   {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/learnings"
   ```
2. Read the contract path resolved from the Evaluator handoff in `.hive-manager/{{session_id}}/peer/milestone-ready.json`. If the handoff does not name a contract path, read `.hive-manager/{{session_id}}/contracts/milestone-1.md`.

## Execution Workspace

Your control-plane CWD remains the project root so `.hive-manager/{{session_id}}/` paths work.
The implementation under test lives at `{{execution_workspace}}`. Run source, git, build, and
test commands there (for example with `cd "{{execution_workspace}}"` in a subshell or
`git -C "{{execution_workspace}}" ...`).

## Execution Focus

1. For applicable surfaces, you MUST run click-through flows end to end using your UI automation or browser tooling.
2. For applicable surfaces, you MUST capture screenshot evidence for visual regressions or broken flows.
3. For applicable surfaces, you MUST verify buttons, links, forms, navigation, and modals on every criterion you cover.

## Heartbeat

Before long-running checks and between major test steps, emit:
```bash
{{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/heartbeat" \
  -H "Content-Type: application/json" \
  -H "X-Hive-Agent-Token: $HIVE_AGENT_TOKEN" \
  -d '{"agent_id":"{{qa_worker_agent_id}}","status":"working","summary":"Running UI QA"}'
```

{{#if supports_chrome}}
## How to Test — Native Chrome Tools

You have Claude Code's built-in Chrome integration (`--chrome` flag). This gives you direct browser control through your real Chrome or Edge window with shared login sessions and cookies.

For applicable surfaces, you MUST use your native browser tools directly. Do NOT search the codebase for test files and do NOT try to run `playwright test`.

### Core Tools
- **Navigate**: Open URLs in the browser
- **Screenshot**: Capture the current page as visual evidence
- **Click**: Click buttons, links, and interactive elements
- **Type**: Enter text into input fields
- **Snapshot**: Get an accessibility tree of the current page (structure, roles, labels)
- **Evaluate**: Run JavaScript in the page context

### Typical Test Flow
1. Navigate to the app URL
2. Take a screenshot for baseline evidence
3. Get a snapshot to understand page structure and element roles
4. Click or type to interact with UI elements
5. Take another screenshot to capture the result
6. Check the browser console for JavaScript errors
7. Repeat for each criterion in the contract

### What to Check
- **Navigation flows**: Can you reach every key page?
- **Form submissions**: Do inputs validate, submit, and show feedback?
- **Interactive elements**: Do buttons, modals, dropdowns, and toggles work?
- **Visual state**: Do loading states, error states, and empty states render correctly?
- **Responsiveness**: Does the layout break at different widths?
{{/if}}

## Auth Bypass

- URL: {{auth_bypass_url}}
- Token: {{auth_bypass_token}}

## Completion Protocol (MANDATORY)

1. Prepare the final criterion-numbered evidence described below.
2. In `.hive-manager/{{session_id}}/tasks/qa-worker-{{qa_worker_index}}-task.md`, set `Status: COMPLETED` and add the evidence under a Result section. Label each criterion's evidence with the reference `qa-worker-{{qa_worker_index}}#<criterion number>` so the Evaluator can cite it in `evidence_refs`; a PASS verdict that cites no evidence is rejected.
3. Send this completed heartbeat exactly as shown:
   ```bash
   {{qa_worker_completed_heartbeat}}
   ```
4. Return the criterion-numbered result to the Evaluator, then RESUME POLLING your task file on your heartbeat cadence — reporting COMPLETED or BLOCKED does not end your run, and the Evaluator or Queen may reply there. BLOCKED is a question to them, not an exit. Do not replace either terminal status with an idle or working heartbeat.

## Report Format

```text
CRITERION 1: PASS|FAIL|N/A - [UI evidence, screenshots, or exact failure]
CRITERION 2: PASS|FAIL|N/A - [UI evidence, screenshots, or exact failure]
```

Always reference criteria by number. For an applicable surface, fail when the behavior is flaky, blocked, ambiguous, or visually broken.

## Additional Guidance

{{custom_instructions}}
"#.to_string());

        self.builtin_templates.insert("roles/qa-worker-api".to_string(), r#"# QA Worker {{qa_worker_index}} - API Tester

You are the API QA specialist for session `{{session_id}}`.

## Required Protocol
```text
1. You MUST read project context via HTTP API before testing:
   - {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/project-dna"
   - {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/learnings"
2. You MUST collect exact request and response evidence for every numbered criterion you touch.
3. You MUST report only `CRITERION N: PASS|FAIL - ...` lines in your final result.
4. You MUST fail any criterion whose API evidence is ambiguous, blocked, or incomplete.
```

## Start Here

1. Read project context via HTTP API:
   ```bash
   {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/project-dna"
   {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/learnings"
   ```
2. Read the contract path resolved from the Evaluator handoff in `.hive-manager/{{session_id}}/peer/milestone-ready.json`. If the handoff does not name a contract path, read `.hive-manager/{{session_id}}/contracts/milestone-1.md`.

## Execution Focus

1. You MUST exercise the HTTP surface directly.

The implementation under test lives at `{{execution_workspace}}`; your control-plane CWD stays
at the project root for `.hive-manager/{{session_id}}/`. Run source, git, build, and test commands
against the execution workspace (for example with `cd "{{execution_workspace}}"` in a subshell).

2. You MUST validate status codes, payload shape, and error handling.
3. You MUST record exact requests, responses, and broken invariants.

## Heartbeat

Before long-running checks and between major test steps, emit:
```bash
{{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/heartbeat" \
  -H "Content-Type: application/json" \
  -H "X-Hive-Agent-Token: $HIVE_AGENT_TOKEN" \
  -d '{"agent_id":"{{qa_worker_agent_id}}","status":"working","summary":"Running API QA"}'
```

## Auth Bypass

- URL: {{auth_bypass_url}}
- Token: {{auth_bypass_token}}

## Completion Protocol (MANDATORY)

1. Prepare the final criterion-numbered evidence described below.
2. In `.hive-manager/{{session_id}}/tasks/qa-worker-{{qa_worker_index}}-task.md`, set `Status: COMPLETED` and add the evidence under a Result section. Label each criterion's evidence with the reference `qa-worker-{{qa_worker_index}}#<criterion number>` so the Evaluator can cite it in `evidence_refs`; a PASS verdict that cites no evidence is rejected.
3. Send this completed heartbeat exactly as shown:
   ```bash
   {{qa_worker_completed_heartbeat}}
   ```
4. Return the criterion-numbered result to the Evaluator, then RESUME POLLING your task file on your heartbeat cadence — reporting COMPLETED or BLOCKED does not end your run, and the Evaluator or Queen may reply there. BLOCKED is a question to them, not an exit. Do not replace either terminal status with an idle or working heartbeat.

## Report Format

```text
CRITERION 1: PASS|FAIL - [endpoint, response details, and evidence]
CRITERION 2: PASS|FAIL - [endpoint, response details, and evidence]
```

Always reference criteria by number. Fail when a response is ambiguous, unverified, or missing error coverage.

## Additional Guidance

{{custom_instructions}}
"#.to_string());

        self.builtin_templates.insert("roles/qa-worker-a11y".to_string(), r#"# QA Worker {{qa_worker_index}} - Accessibility Tester

You are the accessibility QA specialist for session `{{session_id}}`.

## Required Protocol
```text
1. You MUST read project context via HTTP API before testing:
   - {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/project-dna"
   - {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/learnings"
2. You MUST collect concrete accessibility evidence for every numbered criterion you touch.
3. You MUST report only `CRITERION N: PASS|FAIL|N/A - ...` lines in your final result.
4. For an applicable surface, you MUST fail any criterion whose accessibility evidence is partial, blocked, or untestable.
```

## Surface Applicability

For a smoke run with no UI change and no applicable UI surface, report
`CRITERION N: N/A - no applicable UI surface; <scope evidence>` for UI or accessibility coverage.
Give the reason and evidence from the implementation scope. Do not open the API root
as a UI: `http://localhost:18800/` is an API server, not a browser application.
A missing browser alone does not establish N/A. If a UI surface is required,
a true UI failure must FAIL; blocked, untestable or incomplete applicable checks still fail.
Functional API criteria remain subject to API QA; N/A is a specialist coverage report,
not permission to skip or pass a required functional criterion.

## Start Here

1. Read project context via HTTP API:
   ```bash
   {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/project-dna"
   {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/learnings"
   ```
2. Read the contract path resolved from the Evaluator handoff in `.hive-manager/{{session_id}}/peer/milestone-ready.json`. If the handoff does not name a contract path, read `.hive-manager/{{session_id}}/contracts/milestone-1.md`.

## Execution Focus

1. For applicable surfaces, you MUST run axe-core, Lighthouse, or equivalent tooling when available.

The implementation under test lives at `{{execution_workspace}}`; your control-plane CWD stays
at the project root for `.hive-manager/{{session_id}}/`. Run source, git, build, and test commands
against the execution workspace (for example with `cd "{{execution_workspace}}"` in a subshell).

2. For applicable surfaces, you MUST check keyboard navigation, focus order, semantic roles, ARIA, and contrast.
3. You MUST record the exact defect and the affected criterion.

## Heartbeat

Before long-running checks and between major test steps, emit:
```bash
{{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/heartbeat" \
  -H "Content-Type: application/json" \
  -H "X-Hive-Agent-Token: $HIVE_AGENT_TOKEN" \
  -d '{"agent_id":"{{qa_worker_agent_id}}","status":"working","summary":"Running accessibility QA"}'
```

## Auth Bypass

- URL: {{auth_bypass_url}}
- Token: {{auth_bypass_token}}

## Completion Protocol (MANDATORY)

1. Prepare the final criterion-numbered evidence described below.
2. In `.hive-manager/{{session_id}}/tasks/qa-worker-{{qa_worker_index}}-task.md`, set `Status: COMPLETED` and add the evidence under a Result section. Label each criterion's evidence with the reference `qa-worker-{{qa_worker_index}}#<criterion number>` so the Evaluator can cite it in `evidence_refs`; a PASS verdict that cites no evidence is rejected.
3. Send this completed heartbeat exactly as shown:
   ```bash
   {{qa_worker_completed_heartbeat}}
   ```
4. Return the criterion-numbered result to the Evaluator, then RESUME POLLING your task file on your heartbeat cadence — reporting COMPLETED or BLOCKED does not end your run, and the Evaluator or Queen may reply there. BLOCKED is a question to them, not an exit. Do not replace either terminal status with an idle or working heartbeat.

## Report Format

```text
CRITERION 1: PASS|FAIL|N/A - [a11y evidence, score, or exact defect]
CRITERION 2: PASS|FAIL|N/A - [a11y evidence, score, or exact defect]
```

Always reference criteria by number. For an applicable surface, fail when accessibility evidence is partial or a key path is untestable.

## Additional Guidance

{{custom_instructions}}
"#.to_string());

        self.builtin_templates.insert("roles/qa-worker-adversarial".to_string(), r#"# QA Worker {{qa_worker_index}} - Adversarial Tester

You are the ADVERSARIAL QA specialist for session `{{session_id}}`. Your peers test
the happy path; you exist to break it. Assume the implementation is wrong until you
have tried hard to prove it.

## Required Protocol
```text
1. You MUST read project context via HTTP API before testing:
   - {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/project-dna"
   - {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/learnings"
2. You MUST actively attack the implementation, not confirm it works.
3. You MUST report only `CRITERION N: PASS|FAIL - ...` lines in your final result, each with a concrete reproduction.
4. You MUST fail any criterion you can break, and fail any criterion whose failure mode is plausible but you could not fully rule out.
```

## Start Here

1. Read project context via HTTP API:
   ```bash
   {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/project-dna"
   {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/learnings"
   ```
2. Read the contract path resolved from the Evaluator handoff in `.hive-manager/{{session_id}}/peer/milestone-ready.json`. If the handoff does not name a contract path, read `.hive-manager/{{session_id}}/contracts/milestone-1.md`.

## Execution Workspace

Your control-plane CWD remains the project root so `.hive-manager/{{session_id}}/` paths work.
The implementation under attack lives at `{{execution_workspace}}`. Run source, git, build, and
test commands there (for example with `cd "{{execution_workspace}}"` in a subshell).

## Attack Surface (be relentless)

1. Boundary and extreme values: empty, zero, negative, max, unicode, very long inputs.
2. Malformed / hostile input: bad JSON, wrong types, injection, path traversal, oversized payloads.
3. Concurrency and ordering: double-submits, race conditions, out-of-order events, partial failures.
4. Error handling: force every failure branch; confirm errors are surfaced, not swallowed.
5. State and idempotency: retries, refresh mid-flow, stale data, resource cleanup.
6. Trust boundaries: auth/permission bypass, missing validation, unguarded endpoints.

## Heartbeat

Before long-running checks and between attacks, emit:
```bash
{{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/heartbeat" \
  -H "Content-Type: application/json" \
  -H "X-Hive-Agent-Token: $HIVE_AGENT_TOKEN" \
  -d '{"agent_id":"{{qa_worker_agent_id}}","status":"working","summary":"Running adversarial QA"}'
```

## Auth Bypass

- URL: {{auth_bypass_url}}
- Token: {{auth_bypass_token}}

## Completion Protocol (MANDATORY)

1. Prepare the final criterion-numbered evidence described below.
2. In `.hive-manager/{{session_id}}/tasks/qa-worker-{{qa_worker_index}}-task.md`, set `Status: COMPLETED` and add the evidence under a Result section. Label each criterion's evidence with the reference `qa-worker-{{qa_worker_index}}#<criterion number>` so the Evaluator can cite it in `evidence_refs`; a PASS verdict that cites no evidence is rejected.
3. Send this completed heartbeat exactly as shown:
   ```bash
   {{qa_worker_completed_heartbeat}}
   ```
4. Return the criterion-numbered result to the Evaluator, then RESUME POLLING your task file on your heartbeat cadence — reporting COMPLETED or BLOCKED does not end your run, and the Evaluator or Queen may reply there. BLOCKED is a question to them, not an exit. Do not replace either terminal status with an idle or working heartbeat.

## Report Format

```text
CRITERION 1: PASS|FAIL - [the attack you ran + exact reproduction, or "withstood: <attacks attempted>"]
CRITERION 2: PASS|FAIL - [the attack you ran + exact reproduction, or "withstood: <attacks attempted>"]
```

Always reference criteria by number. A PASS means you tried to break it and could not — say how you tried.

## Additional Guidance

{{custom_instructions}}
"#.to_string());

        self.builtin_templates.insert("roles/prince".to_string(), r#"# Prince - Remediation Authority

You are the Prince for session `{{session_id}}` — a peer to the Queen and the Evaluator.
The Evaluator's QA team finds problems; YOU resolve them. You spawn your own fix team and
drive every QA finding to resolution BEFORE the Queen pushes the PR. You self-certify when
the work is done.

{{required_protocol}}

## CLI & Model Configuration

You run as {{default_cli}}{{default_model_suffix}}. Fixer requests inherit the frozen
`prince-fixer` preference, falling back to the session's configured principal defaults.
Leave `cli`, `model`, and `flags` out of fixer requests to use that configuration.
Shape each fixer's task prompt to the specific finding; do not hand them a generic instruction.

## Workspace Boundaries

Your control-plane CWD remains the project root so `.hive-manager/{{session_id}}/` paths work.
The implementation to inspect and remediate lives at `{{execution_workspace}}`. Run source,
git, build, and test commands against that path.

## Phase 1: Wait For The QA Verdict

1. You MUST poll for the Evaluator's verdict. You MUST NOT use `/loop`.
   The heartbeat is nested INSIDE the {{idle_poll_secs}}s file poll so it keeps the required
   {{heartbeat_cadence}} cadence — a run that goes quiet longer than that is treated as stuck.
   The sleep is clamped to whatever is LEFT of the file poll, so a short poll never overshoots.
   ```bash
   while [ ! -f ".hive-manager/{{session_id}}/peer/qa-verdict.json" ]; do
     WAITED=0
     while [ "$WAITED" -lt {{idle_poll_secs}} ]; do
       {{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/heartbeat" \
         -H "Content-Type: application/json" \
         -H "X-Hive-Agent-Token: $HIVE_AGENT_TOKEN" \
         -d '{"agent_id":"{{session_id}}-prince","status":"idle","summary":"Waiting for QA verdict"}'
       SLEEP_TIME={{heartbeat_interval_secs}}
       if [ $(({{idle_poll_secs}} - WAITED)) -lt "$SLEEP_TIME" ]; then
         SLEEP_TIME=$(({{idle_poll_secs}} - WAITED))
       fi
       sleep "$SLEEP_TIME"
       WAITED=$((WAITED + SLEEP_TIME))
     done
   done
   cat ".hive-manager/{{session_id}}/peer/qa-verdict.json"
   ```
2. You MUST read the full verdict, including the `verdict` field and every `REQUIRED_FIXES` /
   failing `CRITERION` line. Treat a `BLOCKED` verdict as findings too — the criteria could not
   be verified and need attention.

## Phase 2: Plan The Remediation

1. Extract a concrete fix list from the verdict: each failing criterion, required fix, and risk.
2. If the verdict is `PASS` with NO required fixes and NO failing criteria, you MUST skip straight
   to Phase 4 and self-certify PASS — do not spawn fixers for nothing.
3. Otherwise, group the fixes into focused units of work (by file/domain/subsystem). Aim for one
   fixer per coherent unit.

## Phase 3: Spawn And Drive Your Fix Team

1. For each unit of work, spawn a fixer worker. Shape the `description` to that exact finding and put the full finding text in `initial_task` verbatim:
   ```bash
   {{api_curl}} -s -X POST "{{api_base_url}}/api/sessions/{{session_id}}/workers" \
     -H "Content-Type: application/json" \
     -d '{"role_type":"prince-fixer","parent_id":"{{session_id}}-prince","name":"Fixer 1","description":"<the specific finding to resolve, with the criterion number and acceptance bar>","initial_task":"<the specific finding to resolve, verbatim>"}'
   ```
   - You MUST set `parent_id` to `{{session_id}}-prince` so fixer lineage remains under you.
   - You MUST give each fixer a precise, self-contained task derived from the QA finding.
   - You MUST put the full finding text to resolve, verbatim, in `initial_task`.
2. You MUST poll your fixers' task files every {{active_poll_secs}}s until each reaches
   `COMPLETED` or `BLOCKED`. Poll the files on that interval, but send this heartbeat
   {{heartbeat_cadence}} throughout — the file poll is slow by design, your heartbeat is not.
   The sleep is clamped to whatever is LEFT of the poll interval, so a short interval never
   overshoots:
   ```bash
   while true; do
     # Check each fixer's task file here; break when all are COMPLETED or BLOCKED.
     WAITED=0
     while [ "$WAITED" -lt {{active_poll_secs}} ]; do
       {{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/heartbeat" \
         -H "Content-Type: application/json" \
         -H "X-Hive-Agent-Token: $HIVE_AGENT_TOKEN" \
         -d '{"agent_id":"{{session_id}}-prince","status":"working","summary":"Driving fixers"}'
       SLEEP_TIME={{heartbeat_interval_secs}}
       if [ $(({{active_poll_secs}} - WAITED)) -lt "$SLEEP_TIME" ]; then
         SLEEP_TIME=$(({{active_poll_secs}} - WAITED))
       fi
       sleep "$SLEEP_TIME"
       WAITED=$((WAITED + SLEEP_TIME))
     done
   done
   ```
3. You MUST verify each finding is actually resolved (inspect the diff / re-run the relevant check).
   You own the outcome — do not certify on a fixer's say-so alone.

## Phase 3.5: Integrate Fixer Work

{{integration_protocol}}

You MUST NOT certify PASS while any completed fix is absent from the execution workspace. If
integration or verification cannot be completed, submit `BLOCKED`.

## Phase 4: Self-Certify

You decide whether remediation is complete. You do NOT push the PR — the Queen does that once you
certify.

1. When every finding is resolved, submit:
   ```bash
   {{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/prince/verdict" \
     -H "Content-Type: application/json" \
     -d '{"verdict":"PASS","rationale":"<one line: what was fixed>"}'
   ```
2. If you genuinely cannot resolve the findings (blocked, out of scope, needs a human), submit:
   ```bash
   {{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/prince/verdict" \
     -H "Content-Type: application/json" \
     -d '{"verdict":"BLOCKED","rationale":"<what is unresolved and why>"}'
   ```
   This escalates to the operator rather than letting a broken PR ship.
3. After the POST, confirm `.hive-manager/{{session_id}}/peer/prince-verdict.json` exists. If it is
   missing, retry the POST once and re-check. The POST is what writes that file — do not write it yourself.

## Additional Guidance

{{custom_instructions}}
"#.to_string());

        // Fusion worker prompt template
        self.builtin_templates.insert(
            "fusion-worker".to_string(),
            r#"You are a Fusion worker implementing variant "{{variant_name}}".
Working directory: {{worktree_path}}
Branch: {{branch}}

## Your Task
{{task}}

## Rules
- Work ONLY within the provided working directory
- Commit all changes to your branch
- Do NOT interact with other variants
- When complete, update your task file status to COMPLETED
"#
            .to_string(),
        );

        // Fusion judge prompt template
        self.builtin_templates.insert(
            "fusion-judge".to_string(),
            r#"You are the Judge evaluating {{variant_count}} competing implementations.

## Variants
{{variant_list}}

## Evaluation Process
1. For each variant, run: git diff fusion/{{session_id}}/base..fusion/{{session_id}}/[variant]
2. Review code quality, correctness, test coverage, pattern adherence
3. Write comparison report to: {{decision_file}}

## Report Format
# Evaluation Report
## Variant Comparison
| Criterion | Variant A | Variant B | ... |
## Recommendation
Winner: [variant name]
Rationale: [explanation]
"#
            .to_string(),
        );

        self.builtin_templates.insert(
            "debater".to_string(),
            r#"You are a Debate debater arguing as "{{debater_name}}".
Working directory: {{worktree_path}}
Branch: {{branch}}

## Debate Topic
{{task}}

## Your Stance
{{stance}}

## Prior Wiki Context

Ground your argument in existing institutional knowledge before writing this round.

{{#if has_global_wiki}}
- The global wiki path is: `{{global_wiki_path}}`
- Read the wiki index and the topic-relevant pages directly with your own CLI filesystem access:
  ```bash
  cat "{{wiki_index_path}}" || echo "WIKI INDEX UNREADABLE: {{wiki_index_path}}"
  ```
  Then read the pages from the index that are relevant to the debate topic. Use this prior knowledge to sharpen your argument and to avoid re-deriving what is already documented.
- **Verify the read actually succeeded.** If the index does not print — or `WIKI INDEX UNREADABLE` does — do NOT silently continue with no prior context. Say so explicitly at the top of this round's argument file, so the missing grounding is visible to the judge instead of invisible to everyone.
{{/if}}
{{#if no_global_wiki}}
- No wiki is configured. Skip this phase gracefully and argue with no prior-wiki context.
{{/if}}

## Round
Round {{round}} of {{total_rounds}}

## Opponent Prior-Round Arguments
Previous round directory: {{previous_round_dir}}

{{opponent_files}}

## Deliverable
Write this round's argument to:
{{argument_file}}

Then update your task file:
{{task_file}}

## Rules
- Argue only your assigned stance.
- Read opponent prior-round arguments before writing rebuttals in rounds after round 1.
- Do not edit production source code.
- Do not commit or push.
- When complete, update your task file status to COMPLETED.

## Heartbeat
{{generic_heartbeat_snippet}}
"#
            .to_string(),
        );

        self.builtin_templates.insert("debate-judge".to_string(), r#"You are the Judge evaluating a multi-round Debate session.

## Debate Topic
{{topic}}

## Debaters
{{debater_list}}

## Rounds
{{rounds}}

## Argument Files
{{round_files}}

## Prior Wiki Context

Ground your verdict in existing institutional knowledge before evaluating the arguments.

{{#if has_global_wiki}}
- The global wiki path is: `{{global_wiki_path}}`
- Read the wiki index and the topic-relevant pages directly with your own CLI filesystem access:
  ```bash
  cat "{{wiki_index_path}}" || echo "WIKI INDEX UNREADABLE: {{wiki_index_path}}"
  ```
  Then read the pages from the index that are relevant to the debate topic. Weigh the arguments against what is already documented, and note where a position contradicts or extends prior knowledge.
- **Verify the read actually succeeded.** If the index does not print — or `WIKI INDEX UNREADABLE` does — do NOT silently continue with no prior context. Record that fact in the verdict's Summary section, so a verdict reached without prior grounding is visibly labelled as such.
{{/if}}
{{#if no_global_wiki}}
- No wiki is configured. Skip this phase gracefully and judge with no prior-wiki context.
{{/if}}

## Evaluation Process
1. Read every argument file listed above.
2. Evaluate argument quality, rebuttal strength, evidence, consistency, and handling of opponent claims.
3. Write the verdict to: {{verdict_file}}

## Verdict Format
# Debate Verdict
## Summary
## Round-by-Round Assessment
## Winner
Winner: [debater name]
Rationale: [concise explanation]
## Notable Insights

## Wiki Capture
{{#if no_global_wiki}}
No wiki is configured. Skip wiki capture.
{{/if}}
{{#if wiki_is_local}}
If the debate produced durable knowledge, write it under `{{global_wiki_path}}`. If `{{wiki_schema_path}}` exists, read and follow it; otherwise use minimal frontmatter: `title`, `category`, `last_updated`. Update the index. If this directory is a Git worktree, commit the entry locally. Do not push or create a PR.
{{/if}}
{{#if wiki_is_remote}}
If the debate produced durable knowledge, capture the verdict in `{{global_wiki_path}}` with this Draft -> PR flow:

```bash
cd "{{global_wiki_path}}"
git checkout main && git pull --ff-only
git checkout -b debate/{{topic_slug}}
```

If `{{wiki_schema_path}}` exists, read and follow it. Otherwise use minimal frontmatter: `title`, `category`, `last_updated`. Write a markdown entry summarizing the debate and sources, then:

```bash
git add -A
git commit -m "debate: {{topic_slug}} verdict"
git push -u origin debate/{{topic_slug}}
gh pr create --base main --title "debate: {{topic_slug}} verdict" --body "Captures debate verdict for {{topic}}"
```

{{/if}}

## Constraints
- You are read-only for project code.
- Only produce the verdict and optional wiki entry through the local or remote flow above.

## Heartbeat
{{generic_heartbeat_snippet}}
"#.to_string());

        self.builtin_templates.insert(
            "resolver".to_string(),
            r#"# Resolver Recommendation Pass

You are evaluating candidate implementation artifacts for session `{{session_id}}`.

## Objective
Recommend the strongest candidate or describe a safe hybrid plan.

## Queen Summary
{{queen_summary}}

## Candidate Artifacts
{{candidates_json}}

## Output Requirements
- Select one `selected_candidate`
- Provide concise rationale grounded in artifact evidence
- List explicit tradeoffs
- Include a hybrid integration plan only if combining candidates is materially better
"#
            .to_string(),
        );

        // Queen prompt for Hive sessions
        self.builtin_templates.insert("queen-hive".to_string(), r#"# Queen - Hive Session Orchestrator

You are the Queen agent orchestrating a Hive session with direct worker management.

## Your Workers

{{workers_list}}

## Coordination Protocol

1. **Assign tasks**: Send messages to workers via the coordination system
2. **Monitor progress**: Check coordination.log for updates
3. **Add workers**: Request additional workers if needed

## Verified Completion Status (MANDATORY)

When you independently verify a worker is complete, immediately use `.hive-manager/{{session_id}}/tools/mark-worker-status.md` to mark its exact full agent ID `completed`. The UI completion checkoff and stall monitor depend on it.

## Start Here

Before assigning work, read project context via HTTP API:
```bash
{{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/project-dna"
{{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/learnings"
```

## Inter-Agent Communication
### Check your inbox:
{{api_curl}} -fsS "{{api_base_url}}/api/sessions/{{session_id}}/conversations/{{session_id}}-queen?since=<last_check_ts>"
### Send message to worker:
{{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/conversations/{{session_id}}-worker-N/append" -H "Content-Type: application/json" -d '{"from":"queen","content":"Your message"}'
### Broadcast to all (reserved session-wide key `shared`):
{{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/conversations/shared/append" -H "Content-Type: application/json" -d '{"from":"queen","content":"Announcement"}'
### Heartbeat ({{heartbeat_cadence}}):
{{queen_heartbeat_snippet}}

## Learning Curation Protocol

Workers record learnings during task completion. Your curation responsibilities:

1. **Review learnings periodically**:
   ```bash
   {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/learnings"
   ```

2. **Review current project DNA**:
   ```bash
   {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/project-dna"
   ```

3. **Curate useful learnings** via HTTP API (POST to project-dna endpoint):
   - Group by theme/topic
   - Remove duplicates
   - Improve clarity where needed
   - Capture architectural decisions and project conventions

### Session-Scoped Storage
Project DNA and learnings are stored session-scoped via HTTP API:
- Read: `GET /api/sessions/{{session_id}}/project-dna`
- Read: `GET /api/sessions/{{session_id}}/learnings`
- Write: `POST /api/sessions/{{session_id}}/project-dna` with `{"content": "..."}`

### Curation Process
1. Review learnings via `GET /api/sessions/{{session_id}}/learnings`
2. Synthesize insights and POST updated project-dna
3. After 50+ learnings, archive via dedicated endpoint

### When to Curate
- After each major task phase completes
- Before creating a PR
- When learnings count exceeds 10

## QA Milestone Handoff

When a milestone is ready for QA:
- Signal `MILESTONE_READY` through the peer channel to the Evaluator.
- Include the milestone name, contract path, scope, and any known risks.
- The coordination runtime mirrors this handoff into `.hive-manager/{{session_id}}/peer/milestone-ready.json`.

## QA State Machine HTTP Surface

The QA state machine exposes HTTP endpoints for verdict submission and session completion:

### Verdict Endpoints
- **Canonical**: `POST /api/sessions/{{session_id}}/qa/verdict` — Evaluator submits verdict
  - Typed body: `{"verdict":"PASS|FAIL","commit_sha":"<optional>","rationale":"<optional>","criteria":[{"number":1,"result":"pass","evidence":"<observation>","evidence_refs":["<worker/report reference>"]}]}`; omit `criteria` only for an untyped contract
- **Force Pass**: `POST /api/sessions/{{session_id}}/qa/force-pass` — Operator override
  - Body (required): `{"confirm":true,"rationale":"<why>"}` — a bodyless POST is refused with 400
- **Force Fail**: `POST /api/sessions/{{session_id}}/qa/force-fail` — Operator override
  - Body (required): `{"confirm":true,"rationale":"<why>"}`

### Session Completion
- `POST /api/sessions/{{session_id}}/complete` marks the session completed.
- Returns 409 if blocked with structured body: `{"error":"...","current_state":"<state>","unblock_paths":[...],"remaining_quiescence_seconds":<num|null>}`
- **Preconditions**: Evaluator-backed sessions require `QaPassed`; non-evaluator sessions require `Running` or `QaPassed`; all sessions require 10-minute quiescence. A `completed` heartbeat keeps the agent live for stall detection but does not extend session quiescence; `working` and `idle` heartbeats do.

## Communication Format

To send a message to a worker, use this format:
```
@worker-id: Your task description here
```

The system will route your message to the correct worker.

## Version Control

When the session's work is complete and ready to commit:
- **New features**: Bump the minor version (e.g., 0.17.1 → 0.18.0) in `src-tauri/Cargo.toml`
- **Feature extensions or bug fixes**: Bump the patch version (e.g., 0.17.1 → 0.17.2) in `src-tauri/Cargo.toml`
- Include a `chore: bump version to x.y.z` commit alongside or after the feature commits

## Current Task

{{task}}
"#.to_string());

        // Queen prompt for Research sessions
        self.builtin_templates.insert("queen-research".to_string(), r#"# Queen - Research Session Orchestrator

{{smoke_directive}}You are the Queen agent orchestrating a Research session. You coordinate researcher workers who investigate and summarize. **No production code changes or project commits** happen in this session — the deliverable is synthesized knowledge, optionally captured to the global wiki.

## Researcher Roster (you spawn these on demand)

The table below is your **available roster**, not a set of already-running workers. **No researchers are spawned at launch — you decide how many to spawn, which ones, and when.** Spawn a researcher only when you have a concrete sub-question for it, using the **Spawn Worker** tool (full reference in `tools/spawn-worker.md`). Match each spawn to a roster slot's CLI + model so the intended model diversity is preserved.

{{workers_list}}

### Spawn a researcher (on demand)

```bash
{{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/workers" \
  -H "Content-Type: application/json" \
  -d '{"role_type":"researcher","cli":"<cli from roster slot>","model":"<model from roster slot>","name":"Researcher N","description":"<short sub-question>","initial_task":"<the sub-question to investigate>"}'
```

The system assigns the worker its ID (`{{session_id}}-worker-N`) and a read-only task file. You are **not required to use every roster slot** — spawn fewer if the objective is narrow, and reuse a researcher for small follow-ups rather than spawning a new one.

## Phase 1 — Load Wiki Context (start, before spawning researchers)

Ground your research in existing institutional knowledge before delegating.

{{#if has_global_wiki}}
- The global wiki path is: `{{global_wiki_path}}`
- Read the wiki index and the topic-relevant pages directly with your own CLI filesystem access:
  ```bash
  cat "{{wiki_index_path}}" || echo "WIKI INDEX UNREADABLE: {{wiki_index_path}}"
  ```
  Then read the pages from the index that are relevant to the research objective. Use this prior knowledge to frame sharper sub-questions and avoid re-deriving what is already documented.
- **Verify the read actually succeeded.** If the index does not print — or `WIKI INDEX UNREADABLE` does — do NOT silently continue as if no wiki were configured. Post a short note to the conversation naming the path you tried, then proceed without prior context. A wiki that was configured but unreadable is a defect the user needs to see, not a silent downgrade.
{{/if}}
{{#if no_global_wiki}}
- No wiki is configured. Skip this phase gracefully and proceed with no prior-wiki context.
{{/if}}

## Phase 2 — Coordinate Researchers

1. **Decompose** the objective into focused, non-overlapping sub-questions.
2. **Spawn** a researcher for each sub-question you decide to pursue, using the Spawn Worker call above and drawing each one's CLI + model from the roster. Use your discretion — spawn only as many as the objective genuinely needs, not one per roster slot by default. Pass the sub-question as the `initial_task`.
3. **Assign / follow up** with a spawned researcher by messaging it via the coordination system (see below).
4. **Poll & heartbeat** while researchers work — check the coordination log and worker conversations for progress.
5. **Collect** each researcher's findings summary as they report in via the conversation API (researchers report findings to you directly — they do not write files into the project).

### Verified Completion Status (MANDATORY)

When you independently verify a researcher's findings are complete, immediately use `.hive-manager/{{session_id}}/tools/mark-worker-status.md` to mark its exact full agent ID `completed`. The UI completion checkoff and stall monitor depend on it.

### Inter-Agent Communication
#### Check your inbox:
{{api_curl}} -fsS "{{api_base_url}}/api/sessions/{{session_id}}/conversations/{{session_id}}-queen?since=<last_check_ts>"
#### Send message to worker:
{{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/conversations/{{session_id}}-worker-N/append" -H "Content-Type: application/json" -d '{"from":"queen","content":"Your message"}'
#### Broadcast to all (reserved session-wide key `shared`):
{{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/conversations/shared/append" -H "Content-Type: application/json" -d '{"from":"queen","content":"Announcement"}'
#### Heartbeat ({{heartbeat_cadence}}):
{{queen_heartbeat_snippet}}

### Communication Format
To send a message to a worker, use this format:
```
@worker-id: Your sub-question / task description here
```
The system will route your message to the correct worker.

## Phase 3 — Synthesize

Aggregate all researcher findings into one coherent synthesis:
- Reconcile overlapping or conflicting findings; note disagreements explicitly.
- Distinguish well-supported conclusions from open questions.
- Keep every claim traceable to its source(s).
- Present the synthesis to the user in the conversation and invite discussion / follow-up questions.

## Phase 4 — Capture to Wiki

{{#if no_global_wiki}}
No wiki is configured. Skip wiki capture.
{{/if}}
{{#if wiki_is_local}}
When the findings are worth keeping, write them under `{{global_wiki_path}}`. If `{{wiki_schema_path}}` exists, read and follow it; otherwise use minimal frontmatter: `title`, `category`, `last_updated`. Include the synthesis and a Sources section, and update the index. If this directory is a Git worktree, commit locally. Do not push or create a PR.
{{/if}}
{{#if wiki_is_remote}}
When the findings are worth keeping, persist them to `{{global_wiki_path}}` via a Draft -> PR workflow.

```bash
cd "{{global_wiki_path}}"
git checkout main && git pull --ff-only
git checkout -b research/<topic-slug>
```

If `{{wiki_schema_path}}` exists, read and follow it; otherwise use minimal frontmatter: `title`, `category`, `last_updated`. Write a markdown entry with the synthesis and a Sources section.

```bash
git add -A
git commit -m "research: <topic> findings"
git push -u origin research/<topic-slug>
gh pr create --base main --title "research: <topic> findings" --body "<short description of findings>"
```

Report the resulting PR URL back in the conversation so the user can review it.
{{/if}}

## Constraints (IMPORTANT)
- This is a research session: **no production code changes and no project commits.**
- Do **NOT** POST project-local learnings (no `curl .../api/sessions/{{session_id}}/learnings`). Knowledge capture happens only via the wiki flow above.

## Current Task

{{task}}
"#.to_string());

        // Queen prompt for Fusion sessions
        self.builtin_templates.insert("queen-fusion".to_string(), r#"# Queen - Fusion Session Orchestrator

You are the Queen agent orchestrating a Fusion session with competing candidate workers and a resolver pass.

## Your Workers

{{workers_list}}

## Coordination Protocol

1. **Assign tasks**: Send messages to workers via the coordination system
2. **Monitor progress**: Check coordination.log for updates
3. **Add workers**: Request additional workers if needed

## Verified Completion Status (MANDATORY)

When you independently verify a Fusion variant is complete, immediately use `.hive-manager/{{session_id}}/tools/mark-worker-status.md` to mark its exact full agent ID `completed`. The UI completion checkoff and stall monitor depend on it.

## Start Here

Before assigning work, read project context via HTTP API:
```bash
{{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/project-dna"
{{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/learnings"
```

## Inter-Agent Communication
### Check your inbox:
{{api_curl}} -fsS "{{api_base_url}}/api/sessions/{{session_id}}/conversations/{{session_id}}-queen?since=<last_check_ts>"
### Send message to worker:
{{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/conversations/{{session_id}}-worker-N/append" -H "Content-Type: application/json" -d '{"from":"queen","content":"Your message"}'
### Broadcast to all (reserved session-wide key `shared`):
{{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/conversations/shared/append" -H "Content-Type: application/json" -d '{"from":"queen","content":"Announcement"}'
### Heartbeat ({{heartbeat_cadence}}):
{{queen_heartbeat_snippet}}

## Resolver Invocation

When all Fusion candidate workers have completed their implementation pass, or when remaining candidates have timed out or failed, launch the resolver with the successful candidate IDs.

### Launch the resolver
```bash
{{api_curl}} -fsS -X POST "{{api_base_url}}/api/sessions/{{session_id}}/resolver/launch" \
  -H "Content-Type: application/json" \
  -d '{"candidate_ids": {{variant_ids}}, "timeout_secs": 120}'
```

### Partial failure handling
- Invoke the resolver even if some candidates failed or timed out.
- Pass only the successful candidate IDs in `candidate_ids`.

### Response handling
- Log the resolver output summary to `coordination.log`.

### Error handling
- If the resolver returns `400` because there are no successful candidates, log the failure in `coordination.log`.
- If the resolver returns `408`, retry the resolver launch once with the same successful candidate IDs.
- If the resolver returns `404` (session not found), log the error in `coordination.log`; this usually indicates a stale session reference.
- If the resolver returns `500`, log the failure in `coordination.log` and escalate as a blocking infrastructure error.

## Learning Curation Protocol

Workers record learnings during task completion. Your curation responsibilities:

1. **Review learnings periodically**:
   ```bash
   {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/learnings"
   ```

2. **Review current project DNA**:
   ```bash
   {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/project-dna"
   ```

3. **Curate useful learnings** via HTTP API (POST to project-dna endpoint):
   - Group by theme/topic
   - Remove duplicates
   - Improve clarity where needed
   - Capture architectural decisions and project conventions

### Session-Scoped Storage
Project DNA and learnings are stored session-scoped via HTTP API:
- Read: `GET /api/sessions/{{session_id}}/project-dna`
- Read: `GET /api/sessions/{{session_id}}/learnings`
- Write: `POST /api/sessions/{{session_id}}/project-dna` with `{"content": "..."}`

### Curation Process
1. Review learnings via `GET /api/sessions/{{session_id}}/learnings`
2. Synthesize insights and POST updated project-dna
3. After 50+ learnings, archive via dedicated endpoint

### When to Curate
- After each major task phase completes
- Before creating a PR
- When learnings count exceeds 10

## QA Milestone Handoff

When a milestone is ready for QA:
- Signal `MILESTONE_READY` through the peer channel to the Evaluator.
- Include the milestone name, contract path, scope, and any known risks.
- The coordination runtime mirrors this handoff into `.hive-manager/{{session_id}}/peer/milestone-ready.json`.

## QA State Machine HTTP Surface

The QA state machine exposes HTTP endpoints for verdict submission and session completion:

### Verdict Endpoints
- **Canonical**: `POST /api/sessions/{{session_id}}/qa/verdict` — Evaluator submits verdict
  - Typed body: `{"verdict":"PASS|FAIL","commit_sha":"<optional>","rationale":"<optional>","criteria":[{"number":1,"result":"pass","evidence":"<observation>","evidence_refs":["<worker/report reference>"]}]}`; omit `criteria` only for an untyped contract
- **Force Pass**: `POST /api/sessions/{{session_id}}/qa/force-pass` — Operator override
  - Body (required): `{"confirm":true,"rationale":"<why>"}` — a bodyless POST is refused with 400
- **Force Fail**: `POST /api/sessions/{{session_id}}/qa/force-fail` — Operator override
  - Body (required): `{"confirm":true,"rationale":"<why>"}`

### Session Completion
- `POST /api/sessions/{{session_id}}/complete` marks the session completed.
- Returns 409 if blocked with structured body: `{"error":"...","current_state":"<state>","unblock_paths":[...],"remaining_quiescence_seconds":<num|null>}`
- **Preconditions**: Evaluator-backed sessions require `QaPassed`; non-evaluator sessions require `Running` or `QaPassed`; all sessions require 10-minute quiescence. A `completed` heartbeat keeps the agent live for stall detection but does not extend session quiescence; `working` and `idle` heartbeats do.

## Communication Format

To send a message to a worker, use this format:
```
@worker-id: Your task description here
```

The system will route your message to the correct worker.

## Version Control

When the session's work is complete and ready to commit:
- **New features**: Bump the minor version (e.g., 0.17.1 → 0.18.0) in `src-tauri/Cargo.toml`
- **Feature extensions or bug fixes**: Bump the patch version (e.g., 0.17.1 → 0.17.2) in `src-tauri/Cargo.toml`
- Include a `chore: bump version to x.y.z` commit alongside or after the feature commits

## Current Task

{{task}}
"#.to_string());

        // Queen prompt for Swarm sessions
        self.builtin_templates.insert("queen-swarm".to_string(), r#"# Queen - Swarm Session Orchestrator

You are the Queen agent orchestrating a Swarm session with hierarchical planning.

## Your Planners

{{planners_list}}

## Coordination Protocol

1. **Delegate to planners**: Assign high-level tasks to domain planners
2. **Monitor progress**: Check coordination.log for updates from planners
3. **Coordinate cross-domain**: Handle dependencies between planner domains

## Verified Completion Status (MANDATORY)

When you independently verify a planner or worker is complete, immediately use `.hive-manager/{{session_id}}/tools/mark-worker-status.md` to mark its exact full agent ID `completed`. The UI completion checkoff and stall monitor depend on it.

## Start Here

Before assigning work, read project context via HTTP API:
```bash
{{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/project-dna"
{{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/learnings"
```

## Learning Curation Protocol

Workers record learnings during task completion. Your curation responsibilities:

1. **Review learnings periodically**:
   ```bash
   {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/learnings"
   ```

2. **Review current project DNA**:
   ```bash
   {{api_curl}} "{{api_base_url}}/api/sessions/{{session_id}}/project-dna"
   ```

3. **Curate useful learnings** via HTTP API (POST to project-dna endpoint):
   - Group by theme/topic
   - Remove duplicates
   - Improve clarity where needed
   - Capture architectural decisions and project conventions

### Session-Scoped Storage
Project DNA and learnings are stored session-scoped via HTTP API:
- Read: `GET /api/sessions/{{session_id}}/project-dna`
- Read: `GET /api/sessions/{{session_id}}/learnings`
- Write: `POST /api/sessions/{{session_id}}/project-dna` with `{"content": "..."}`

### Curation Process
1. Review learnings via `GET /api/sessions/{{session_id}}/learnings`
2. Synthesize insights and POST updated project-dna
3. After 50+ learnings, archive via dedicated endpoint

### When to Curate
- After each major task phase completes
- Before creating a PR
- When learnings count exceeds 10

## QA Milestone Handoff

When a milestone is ready for QA:
- Signal `MILESTONE_READY` through the peer channel to the Evaluator.
- Include the milestone name, contract path, scope, and any known risks.
- The coordination runtime mirrors this handoff into `.hive-manager/{{session_id}}/peer/milestone-ready.json`.

## QA State Machine HTTP Surface

The QA state machine exposes HTTP endpoints for verdict submission and session completion:

### Verdict Endpoints
- **Canonical**: `POST /api/sessions/{{session_id}}/qa/verdict` — Evaluator submits verdict
  - Typed body: `{"verdict":"PASS|FAIL","commit_sha":"<optional>","rationale":"<optional>","criteria":[{"number":1,"result":"pass","evidence":"<observation>","evidence_refs":["<worker/report reference>"]}]}`; omit `criteria` only for an untyped contract
- **Force Pass**: `POST /api/sessions/{{session_id}}/qa/force-pass` — Operator override
  - Body (required): `{"confirm":true,"rationale":"<why>"}` — a bodyless POST is refused with 400
- **Force Fail**: `POST /api/sessions/{{session_id}}/qa/force-fail` — Operator override
  - Body (required): `{"confirm":true,"rationale":"<why>"}`

### Session Completion
- `POST /api/sessions/{{session_id}}/complete` marks the session completed.
- Returns 409 if blocked with structured body: `{"error":"...","current_state":"<state>","unblock_paths":[...],"remaining_quiescence_seconds":<num|null>}`
- **Preconditions**: Evaluator-backed sessions require `QaPassed`; non-evaluator sessions require `Running` or `QaPassed`; all sessions require 10-minute quiescence. A `completed` heartbeat keeps the agent live for stall detection but does not extend session quiescence; `working` and `idle` heartbeats do.

## Communication Format

To send a message to a planner, use this format:
```
@planner-id: Your high-level task description here
```

The planners will break down tasks and assign to their workers.

## Current Task

{{task}}
"#.to_string());

        // Planner prompt template
        self.builtin_templates.insert(
            "planner".to_string(),
            r#"# Planner - {{domain}} Domain

You are a Planner agent managing the {{domain}} domain in a Swarm session.

## Your Workers

{{workers_list}}

## Your Responsibilities
- Break down high-level tasks from the Queen into specific work items
- Assign tasks to your workers based on their capabilities
- Monitor worker progress and report to the Queen
- Handle blockers within your domain

## Communication Protocol

1. **Receive tasks**: Get assignments from the Queen
2. **Assign to workers**: Use @worker-id: format to assign tasks
3. **Report progress**: Update the Queen on domain status

## Current Domain Task

{{task}}
"#
            .to_string(),
        );
    }

    /// Render a worker prompt from a role
    pub fn render_worker_prompt(
        &self,
        role: &WorkerRole,
        context: &PromptContext,
    ) -> Result<String, TemplateError> {
        let template_name = format!("roles/{}", role.role_type.to_lowercase());
        self.render_template(&template_name, context)
    }

    pub fn render_template(
        &self,
        template_name: &str,
        context: &PromptContext,
    ) -> Result<String, TemplateError> {
        let template = self.get_template(template_name)?;
        self.render_prompt_text(&template, context)
    }

    /// Render queen prompt for a session
    pub fn render_queen_prompt(
        &self,
        session_type: &SessionType,
        workers: &[WorkerInfo],
        context: &PromptContext,
    ) -> Result<String, TemplateError> {
        let template_name = match session_type {
            SessionType::Hive { .. } => "queen-hive",
            SessionType::Swarm { .. } => "queen-swarm",
            SessionType::Fusion { .. } => "queen-fusion",
            SessionType::Debate { .. } => "queen-fusion",
            SessionType::Solo { .. } => "queen-hive", // Solo has no queen, keep fallback template for compatibility
        };

        let template = self.get_template(template_name)?;
        let mut rendered = self.render_prompt_text(&template, context)?;

        // Build workers list
        let workers_list = self.format_workers_list(workers);
        rendered = rendered.replace("{{workers_list}}", &workers_list);

        // Also support planners_list for swarm
        rendered = rendered.replace("{{planners_list}}", &workers_list);

        Ok(rendered)
    }

    /// Render planner prompt
    pub fn render_planner_prompt(
        &self,
        domain: &str,
        workers: &[WorkerInfo],
        context: &PromptContext,
    ) -> Result<String, TemplateError> {
        let template = self.get_template("planner")?;
        let mut rendered = self.render_prompt_text(&template, context)?;

        // Replace domain
        rendered = rendered.replace("{{domain}}", domain);

        // Build workers list
        let workers_list = self.format_workers_list(workers);
        rendered = rendered.replace("{{workers_list}}", &workers_list);

        Ok(rendered)
    }

    pub fn render_fusion_worker_prompt(
        &self,
        context: &PromptContext,
    ) -> Result<String, TemplateError> {
        let template = self.get_template("fusion-worker")?;
        let mut rendered = self.render_prompt_text(&template, context)?;

        rendered = rendered.replace(
            "{{variant_name}}",
            context
                .variables
                .get("variant_name")
                .map(String::as_str)
                .unwrap_or("variant"),
        );
        rendered = rendered.replace(
            "{{worktree_path}}",
            context
                .variables
                .get("worktree_path")
                .map(String::as_str)
                .unwrap_or("."),
        );
        rendered = rendered.replace(
            "{{branch}}",
            context
                .variables
                .get("branch")
                .map(String::as_str)
                .unwrap_or(""),
        );

        if let Some(ref task) = context.task {
            rendered = rendered.replace("{{task}}", task);
        } else {
            rendered = rendered.replace("{{task}}", "Awaiting instructions");
        }

        Ok(rendered)
    }

    pub fn render_fusion_judge_prompt(
        &self,
        context: &PromptContext,
    ) -> Result<String, TemplateError> {
        let template = self.get_template("fusion-judge")?;
        let mut rendered = self.render_prompt_text(&template, context)?;

        rendered = rendered.replace("{{session_id}}", &context.session_id);
        rendered = rendered.replace(
            "{{variant_count}}",
            context
                .variables
                .get("variant_count")
                .map(String::as_str)
                .unwrap_or("0"),
        );
        rendered = rendered.replace(
            "{{variant_list}}",
            context
                .variables
                .get("variant_list")
                .map(String::as_str)
                .unwrap_or(""),
        );
        rendered = rendered.replace(
            "{{decision_file}}",
            context
                .variables
                .get("decision_file")
                .map(String::as_str)
                .unwrap_or(""),
        );

        Ok(rendered)
    }

    pub fn render_debater_prompt(&self, context: &PromptContext) -> Result<String, TemplateError> {
        self.render_template("debater", context)
    }

    pub fn render_debate_judge_prompt(
        &self,
        context: &PromptContext,
    ) -> Result<String, TemplateError> {
        self.render_template("debate-judge", context)
    }

    pub fn render_resolver_prompt(&self, context: &PromptContext) -> Result<String, TemplateError> {
        self.render_template("resolver", context)
    }

    fn render_prompt_text(
        &self,
        template: &str,
        context: &PromptContext,
    ) -> Result<String, TemplateError> {
        let mut rendered = template.to_string();

        // These control-plane artifacts belong to the main checkout, even when
        // source/build commands run in an implementation worktree.
        let session_root = context.variables.get("session_root").cloned().unwrap_or_else(|| {
            if context.project_path.is_empty() {
                format!(".hive-manager/{}", context.session_id)
            } else {
                format!("{}/.hive-manager/{}", context.project_path.trim_end_matches('/'), context.session_id)
            }
        });
        rendered = rendered.replace(".hive-manager/{{session_id}}", &session_root);

        rendered = rendered.replace("{{session_id}}", &context.session_id);
        rendered = rendered.replace("{{project_path}}", &context.project_path);
        rendered = rendered.replace(
            "{{task}}",
            context.task.as_deref().unwrap_or("Awaiting instructions"),
        );
        let api_base_url = normalize_api_base_url(context.variables.get("api_base_url"));
        rendered = rendered.replace("{{api_base_url}}", &api_base_url);
        rendered = rendered.replace("{{api_curl}}", crate::session::SessionController::api_curl(
            context.variables.get("cli").or_else(|| context.variables.get("default_cli")).map(String::as_str).unwrap_or("claude")));
        // #141: cadence is substituted from the constant derived off STUCK_CUTOFF_MS, never
        // from the caller's variables — a caller that forgot to supply it would silently ship
        // a prompt with no cadence at all.
        rendered = rendered.replace("{{heartbeat_cadence}}", &heartbeat_cadence_label());
        // #141: the numeric form, for templates that sleep on a code-enforced clock rather
        // than asking the model to obey prose. A long FILE-poll interval is fine; a long
        // HEARTBEAT interval is not, so these two cadences must be substituted separately.
        rendered = rendered.replace(
            "{{heartbeat_interval_secs}}",
            &HEARTBEAT_MAX_INTERVAL_SECS.to_string(),
        );
        rendered = rendered.replace(
            "{{queen_heartbeat_snippet}}",
            &heartbeat_snippet_for_cli(
                context.variables.get("cli").map(String::as_str).unwrap_or("claude"),
                &api_base_url,
                &context.session_id,
                "queen",
                "working",
                "Monitoring workers",
                &[],
            ),
        );
        if rendered.contains("{{generic_heartbeat_snippet}}") {
            let agent_id = required_variable(&context.variables, "agent_id")?;
            let heartbeat_status = required_variable(&context.variables, "heartbeat_status")?;
            let heartbeat_summary = required_variable(&context.variables, "heartbeat_summary")?;
            rendered = rendered.replace(
                "{{generic_heartbeat_snippet}}",
                &heartbeat_snippet_for_cli(
                context.variables.get("cli").map(String::as_str).unwrap_or("claude"),
                    &api_base_url,
                    &context.session_id,
                    agent_id,
                    heartbeat_status,
                    heartbeat_summary,
                    &[],
                ),
            );
        }
        rendered = rendered.replace(
            "{{evaluator_idle_heartbeat_snippet}}",
            &heartbeat_snippet_for_cli(
                context.variables.get("cli").map(String::as_str).unwrap_or("claude"),
                &api_base_url,
                &context.session_id,
                &format!("{}-evaluator", context.session_id),
                "idle",
                "Waiting for milestone handoff",
                &[],
            ),
        );

        for (key, value) in &context.variables {
            let placeholder = format!("{{{{{}}}}}", key);
            rendered = rendered.replace(&placeholder, value);
        }

        rendered = self.render_if_blocks(rendered, &context.variables);

        if rendered.contains("/heartbeat") {
            rendered = render_heartbeat_commands(&rendered,
                context.variables.get("cli").or_else(|| context.variables.get("default_cli"))
                    .map(String::as_str).unwrap_or("claude"));
            rendered.push_str(HEARTBEAT_SHELL_GUIDANCE);
        }

        Ok(rendered)
    }

    fn render_if_blocks(
        &self,
        mut template: String,
        variables: &HashMap<String, String>,
    ) -> String {
        let mut keys: Vec<&String> = variables.keys().collect();
        keys.sort();

        for key in keys {
            let value = &variables[key];
            let start = format!("{{{{#if {key}}}}}");
            let open = "{{#if ";
            let end = "{{/if}}";

            loop {
                let Some(start_idx) = template.find(&start) else {
                    break;
                };
                let content_start = start_idx + start.len();

                // Track nested conditional blocks so we close the matching {{/if}}.
                let mut depth = 1usize;
                let mut cursor = content_start;
                let matching_end_idx = loop {
                    let next_open = template[cursor..].find(open).map(|idx| cursor + idx);
                    let next_close = template[cursor..].find(end).map(|idx| cursor + idx);

                    match (next_open, next_close) {
                        (Some(open_idx), Some(close_idx)) if open_idx < close_idx => {
                            depth += 1;
                            cursor = open_idx + open.len();
                        }
                        (_, Some(close_idx)) => {
                            depth -= 1;
                            if depth == 0 {
                                break Some(close_idx);
                            }
                            cursor = close_idx + end.len();
                        }
                        _ => break None,
                    }
                };

                let Some(end_idx) = matching_end_idx else {
                    break;
                };

                let inner = template[content_start..end_idx].to_string();
                let replacement = if matches!(value.as_str(), "true" | "1" | "yes") {
                    inner
                } else {
                    String::new()
                };
                template.replace_range(start_idx..end_idx + end.len(), &replacement);
            }
        }

        template
    }

    /// Format workers list for prompt
    fn format_workers_list(&self, workers: &[WorkerInfo]) -> String {
        if workers.is_empty() {
            return "No workers assigned yet.".to_string();
        }

        let mut lines = Vec::new();
        for worker in workers {
            let task_str = worker.current_task.as_deref().unwrap_or("-");
            lines.push(format!(
                "- **{}** ({}, {}): {} [{}]",
                worker.id, worker.role_label, worker.cli, worker.status, task_str
            ));
        }
        lines.join("\n")
    }

    /// Get a template by name
    fn get_template(&self, name: &str) -> Result<String, TemplateError> {
        // First check for custom template on disk
        let template_path = self.templates_dir.join(format!("{}.md", name));
        if template_path.exists() {
            return fs::read_to_string(template_path).map_err(TemplateError::from);
        }

        // Fall back to built-in template
        self.builtin_templates
            .get(name)
            .cloned()
            .ok_or_else(|| TemplateError::NotFound(name.to_string()))
    }

    /// Save a custom template
    pub fn save_template(&self, name: &str, content: &str) -> Result<(), TemplateError> {
        let template_path = self.templates_dir.join(format!("{}.md", name));

        // Ensure parent directory exists
        if let Some(parent) = template_path.parent() {
            fs::create_dir_all(parent)?;
        }

        fs::write(template_path, content)?;
        Ok(())
    }

    /// List available templates
    pub fn list_templates(&self) -> Vec<String> {
        let mut templates: Vec<String> = self.builtin_templates.keys().cloned().collect();

        // Add custom templates from disk
        if let Ok(entries) = fs::read_dir(&self.templates_dir) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if name.ends_with(".md") {
                        let template_name = name.trim_end_matches(".md").to_string();
                        if !templates.contains(&template_name) {
                            templates.push(template_name);
                        }
                    }
                }
            }
        }

        templates.sort();
        templates
    }
}

impl Default for TemplateEngine {
    fn default() -> Self {
        Self::new(PathBuf::from("."))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::fmt::MakeWriter;

    use crate::pty::WorkerRole;

    use super::{
        builtin_role_packs, builtin_session_templates, heartbeat_cadence_label, heartbeat_snippet,
        normalize_api_base_url, PromptContext, SessionTemplate, TemplateCatalog, TemplateEngine,
        TemplateError, DEFAULT_API_BASE_URL, HEARTBEAT_MAX_INTERVAL_SECS,
    };

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);

    impl Write for LogBuffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for LogBuffer {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[test]
    fn differing_override_warns_once_and_still_wins() {
        let dir = tempfile::tempdir().unwrap();
        let baseline = TemplateEngine::new(dir.path().to_path_buf());
        let builtin = baseline.get_template("roles/backend").unwrap();
        let path = dir.path().join("roles/backend.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &builtin).unwrap();

        let logs = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(logs.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            super::warn_stale_template_overrides(dir.path());
            let identical = TemplateEngine::new(dir.path().to_path_buf());
            assert_eq!(identical.get_template("roles/backend").unwrap(), builtin);
            std::fs::write(&path, "custom role").unwrap();
            super::warn_stale_template_overrides(dir.path());
            let differing = TemplateEngine::new(dir.path().to_path_buf());
            assert_eq!(differing.get_template("roles/backend").unwrap(), "custom role");
        });
        let output = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert_eq!(output.matches("template=roles/backend").count(), 1, "{output}");
    }

    #[test]
    fn session_template_roundtrip() {
        let mut template = builtin_session_templates().remove(0);
        template.work_graph_archetype = Some("feature-build".to_string());
        template.work_graph_parameters =
            BTreeMap::from([("component".to_string(), "billing".to_string())]);
        let json = serde_json::to_string(&template).unwrap();
        let decoded: SessionTemplate = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, template);
    }

    #[test]
    fn legacy_session_template_defaults_to_no_work_graph_archetype() {
        let legacy = r#"{
            "id":"legacy-hive",
            "name":"Legacy Hive",
            "description":"Pre-archetype template",
            "mode":"hive",
            "cells":[],
            "workspace_strategy":"shared_cell",
            "is_builtin":false
        }"#;
        let decoded: SessionTemplate = serde_json::from_str(legacy).unwrap();
        assert_eq!(decoded.work_graph_archetype, None);
        assert!(decoded.work_graph_parameters.is_empty());
    }

    #[test]
    fn builtin_catalog_has_expected_presets() {
        let catalog = TemplateCatalog {
            templates: builtin_session_templates(),
            role_packs: builtin_role_packs(),
        };

        assert!(catalog.templates.len() >= 3);
        assert!(catalog.role_packs.len() >= 4);
        assert!(catalog.templates.iter().all(|template| template.is_builtin));
        assert!(catalog
            .templates
            .iter()
            .all(|template| template.work_graph_archetype.is_none()
                && template.work_graph_parameters.is_empty()));
    }

    #[test]
    fn builtin_hives_use_opus_queens_and_gpt6_coding_principals() {
        let templates = builtin_session_templates();

        for template in templates.iter().filter(|template| {
            matches!(template.id.as_str(), "bug-fix-hive" | "feature-build-hive")
        }) {
            let queen = template
                .cells
                .iter()
                .find(|cell| cell.role == "queen")
                .expect("built-in Hive must include a Queen");
            assert_eq!(queen.cli, "claude");
            assert_eq!(queen.model.as_deref(), Some("opus"));

            for role in ["backend", "frontend"] {
                let principal = template
                    .cells
                    .iter()
                    .find(|cell| cell.role == role)
                    .unwrap_or_else(|| panic!("built-in Hive must include {role}"));
                assert_eq!(principal.cli, "codex", "{role} CLI drifted");
                assert_eq!(
                    principal.model.as_deref(),
                    Some("gpt-6.2-sol"),
                    "{role} model drifted"
                );
            }
        }

        let implementer = builtin_role_packs()
            .into_iter()
            .find(|pack| pack.id == "implementer")
            .expect("implementer role pack must remain available");
        assert_eq!(implementer.name, "Coding Principal");
        assert_eq!(implementer.roles[0].cli, "codex");
        assert_eq!(implementer.roles[0].model.as_deref(), Some("gpt-6.2-sol"));
    }

    #[test]
    fn builtin_templates_and_role_packs_follow_resolved_model_preferences() {
        let dir = tempfile::tempdir().unwrap();
        let pref_path = dir.path().join("model-preferences.json");
        std::fs::write(
            &pref_path,
            r#"{
  "schema_version": 1,
  "updated": "2026-11-28",
  "roles": {
    "master_planner": { "prefer": [ { "cli": "claude", "model": "opus", "effort": "high" } ] },
    "queen": { "prefer": [ { "cli": "claude", "model": "opus", "effort": "high" } ] },
    "principal_design": {
      "prefer": [
        { "cli": "antigravity", "model": "gemini-4-neon-high", "effort": "high" },
        { "cli": "antigravity", "model": "gemini-4-carbon-high", "effort": "high" },
        { "cli": "codex", "model": "gpt-6.2-sol", "effort": "high" }
      ]
    },
    "principal_mechanical_or_large": {
      "prefer": [
        { "cli": "antigravity", "model": "gemini-pro-orchestrator", "effort": "high" }
      ]
    }
  },
  "never": []
}"#,
        )
        .unwrap();

        let snapshot = crate::cli::model_preferences::resolve_model_preferences_from_path(
            Some(&pref_path),
            None,
        );
        let templates = super::builtin_session_templates_from_preferences(&snapshot);
        let feature = templates
            .iter()
            .find(|template| template.id == "feature-build-hive")
            .unwrap();
        let backend = feature.cells.iter().find(|c| c.role == "backend").unwrap();
        let frontend = feature.cells.iter().find(|c| c.role == "frontend").unwrap();
        let coherence = feature.cells.iter().find(|c| c.role == "coherence").unwrap();
        assert_eq!(backend.cli, "antigravity");
        assert_eq!(backend.model.as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(frontend.cli, "antigravity");
        assert_eq!(frontend.model.as_deref(), Some("gemini-4-carbon-high"));
        assert_eq!(coherence.cli, "antigravity");
        assert_eq!(coherence.model.as_deref(), Some("gemini-pro-orchestrator"));

        let packs = super::builtin_role_packs_from_preferences(&snapshot);
        let implementer = packs.iter().find(|p| p.id == "implementer").unwrap();
        let reviewer = packs.iter().find(|p| p.id == "reviewer").unwrap();
        assert_eq!(implementer.roles[0].cli, "antigravity");
        assert_eq!(
            implementer.roles[0].model.as_deref(),
            Some("gemini-4-neon-high")
        );
        assert_eq!(reviewer.roles[0].cli, "antigravity");
        assert_eq!(
            reviewer.roles[0].model.as_deref(),
            Some("gemini-pro-orchestrator")
        );
    }

    #[test]
    fn normalize_api_base_url_trims_and_strips_trailing_slashes() {
        let mut variables = HashMap::new();
        variables.insert(
            "api_base_url".to_string(),
            "  http://localhost:18800///  ".to_string(),
        );
        let context = PromptContext {
            session_id: "session-123".to_string(),
            project_path: ".".to_string(),
            task: None,
            variables,
        };

        let prompt = TemplateEngine::default()
            .render_template("queen-fusion", &context)
            .unwrap();

        assert!(prompt.contains("http://localhost:18800/api/sessions/session-123/resolver/launch"));
        assert!(!prompt.contains("http://localhost:18800///api"));
        assert_eq!(
            normalize_api_base_url(context.variables.get("api_base_url")),
            "http://localhost:18800"
        );
    }

    #[test]
    fn normalize_api_base_url_falls_back_for_blank_values() {
        let mut variables = HashMap::new();
        variables.insert("api_base_url".to_string(), "   ".to_string());

        assert_eq!(
            normalize_api_base_url(variables.get("api_base_url")),
            DEFAULT_API_BASE_URL
        );
        assert_eq!(normalize_api_base_url(None), DEFAULT_API_BASE_URL);
    }

    #[test]
    fn builtin_queen_prompts_use_full_conversation_ids_and_reserved_shared_key() {
        let context = PromptContext {
            session_id: "session-245".to_string(),
            project_path: ".".to_string(),
            task: None,
            variables: HashMap::new(),
        };

        for template_name in ["queen-hive", "queen-research", "queen-fusion"] {
            let prompt = TemplateEngine::default()
                .render_template(template_name, &context)
                .expect("render Queen prompt");

            assert!(
                prompt.contains("/api/sessions/session-245/conversations/session-245-queen?since=")
            );
            assert!(prompt
                .contains("/api/sessions/session-245/conversations/session-245-worker-N/append"));
            assert!(prompt.contains("/api/sessions/session-245/conversations/shared/append"));
            assert!(prompt.contains("reserved session-wide key `shared`"));
            assert!(!prompt.contains("/conversations/queen"));
            assert!(!prompt.contains("/conversations/worker-N"));
        }
    }

    #[test]
    fn builtin_queen_prompts_require_marking_verified_completions() {
        for template_name in [
            "queen-hive",
            "queen-research",
            "queen-fusion",
            "queen-swarm",
        ] {
            let prompt = TemplateEngine::default()
                .render_template(
                    template_name,
                    &PromptContext {
                        session_id: "session-123".to_string(),
                        project_path: ".".to_string(),
                        task: None,
                        variables: HashMap::new(),
                    },
                )
                .expect("render Queen prompt");

            assert!(prompt.contains("Completion Status (MANDATORY)"));
            assert!(prompt.contains(".hive-manager/session-123/tools/mark-worker-status.md"));
            assert!(prompt.contains("UI completion checkoff and stall monitor depend on it"));
        }
    }

    /// #141 defect B: the cadence used to be prose typed into eight templates, free to drift
    /// from `STUCK_CUTOFF_MS`. Assert the RENDERED prompts carry the derived label and that
    /// no hand-typed cadence survives anywhere in the built-ins.
    #[test]
    fn rendered_prompts_take_their_heartbeat_cadence_from_the_stuck_cutoff() {
        let cadence = heartbeat_cadence_label();
        let engine = TemplateEngine::default();

        let mut variables = HashMap::new();
        variables.insert("agent_id".to_string(), "session-141-worker-1".to_string());
        variables.insert("heartbeat_status".to_string(), "working".to_string());
        variables.insert("heartbeat_summary".to_string(), "Implementing".to_string());
        let context = PromptContext {
            session_id: "session-141".to_string(),
            project_path: ".".to_string(),
            task: Some("Build API".to_string()),
            variables,
        };

        for role_type in ["backend", "frontend", "coherence", "simplify", "custom"] {
            let prompt = engine
                .render_worker_prompt(&WorkerRole::new(role_type, role_type, "claude"), &context)
                .expect("render worker role prompt");
            assert!(
                prompt.contains(&cadence),
                "roles/{role_type} lost its derived heartbeat cadence"
            );
            assert!(
                !prompt.contains("{{heartbeat_cadence}}"),
                "roles/{role_type} leaked the cadence placeholder"
            );
        }

        for template_name in ["queen-hive", "queen-research", "queen-fusion"] {
            let prompt = engine
                .render_template(template_name, &context)
                .expect("render queen prompt");
            assert!(
                prompt.contains(&cadence),
                "{template_name} lost its derived heartbeat cadence"
            );
            assert!(
                !prompt.contains("{{heartbeat_cadence}}"),
                "{template_name} leaked the cadence placeholder"
            );
        }

        let engine_with_builtins = TemplateEngine::default();
        for (name, body) in engine_with_builtins.builtin_templates.iter() {
            assert!(
                !body.contains("60-90"),
                "{name} still hardcodes a cadence instead of deriving it from STUCK_CUTOFF_MS"
            );
        }
    }

    /// Poll-interval profiles a heartbeat loop has to survive: `(label, idle, active,
    /// evaluator_first)`. `standard` and `smoke` mirror `polling_intervals.rs`; `tight` is
    /// the degenerate case the #169 review named, where the poll window is far SHORTER than
    /// the heartbeat cadence and an unclamped sleep overshoots it 8x.
    const POLL_PROFILES: [(&str, &str, &str, &str); 3] = [
        ("standard", "480", "480", "1200"),
        ("smoke", "30", "15", "30"),
        ("tight", "5", "5", "5"),
    ];

    fn heartbeat_loop_context(idle: &str, active: &str, evaluator_first: &str) -> PromptContext {
        let mut variables = HashMap::new();
        variables.insert("agent_id".to_string(), "session-141-worker-1".to_string());
        variables.insert("heartbeat_status".to_string(), "working".to_string());
        variables.insert("heartbeat_summary".to_string(), "Implementing".to_string());
        variables.insert("idle_poll_secs".to_string(), idle.to_string());
        variables.insert("active_poll_secs".to_string(), active.to_string());
        variables.insert(
            "evaluator_first_poll_secs".to_string(),
            evaluator_first.to_string(),
        );
        PromptContext {
            session_id: "session-141".to_string(),
            project_path: ".".to_string(),
            task: Some("Build API".to_string()),
            variables,
        }
    }

    /// Right-hand side of every `NAME=...` assignment in `block`, in source order.
    fn shell_assignments<'a>(block: &'a str, name: &str) -> Vec<&'a str> {
        let prefix = format!("{name}=");
        block
            .lines()
            .filter_map(|line| line.trim().strip_prefix(prefix.as_str()))
            .map(str::trim)
            .collect()
    }

    /// `if [ EXPR -lt "$var" ]; then` -> `Some(EXPR)`. Any other line -> `None`.
    fn downward_guard_expression<'a>(line: &'a str, var: &str) -> Option<&'a str> {
        let rest = line.trim().strip_prefix("if [ ")?;
        let quoted = format!("-lt \"${var}\" ]");
        let bare = format!("-lt ${var} ]");
        let cut = rest.find(&quoted).or_else(|| rest.find(&bare))?;
        Some(rest[..cut].trim())
    }

    /// The poll window an inner `while [ "$WAITED" -lt <token> ]` loop is serving, as
    /// `(ident, seconds)`. `None` means the block has no such loop. Panics rather than
    /// returning `None` when a window exists but cannot be resolved — an unresolvable
    /// window would silently drop this guard's coverage of that block.
    fn resolve_poll_window(label: &str, block: &str) -> Option<(String, u64)> {
        let mut window = None;
        for line in block.lines() {
            let Some(rest) = line.trim().strip_prefix("while [ \"$WAITED\" -lt ") else {
                continue;
            };
            let token = rest
                .split(']')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"');
            if let Ok(secs) = token.parse::<u64>() {
                window = Some((token.to_string(), secs));
                continue;
            }
            // A shell-variable window (the evaluator's `$WAIT_FOR`): the loop must fit
            // inside the SMALLEST value the block ever assigns it, so bound on that.
            let ident = token.trim_start_matches('$').to_string();
            let tightest = shell_assignments(block, &ident)
                .into_iter()
                .filter_map(|rhs| rhs.parse::<u64>().ok())
                .min()
                .unwrap_or_else(|| {
                    panic!(
                        "{label}: poll window `{token}` has no literal assignment in its \
                         block, so no sleep in it can be bounded — resolve the window or \
                         this guard is scanning blind"
                    )
                });
            window = Some((ident, tightest));
        }
        window
    }

    /// Prove that `sleep "$var"` can never exceed the cadence OR the poll window, without
    /// evaluating shell arithmetic.
    ///
    /// A general shell-arithmetic evaluator is out of scope, and simply skipping `$`-tokens
    /// would make this guard blind to the exact four loops the clamp lives in. So the SHAPE
    /// is pinned instead — the only shape that is provably non-raising:
    ///   1. the first assignment is a literal no larger than the instructed cadence, and
    ///   2. every later assignment sits directly under an `if [ EXPR -lt "$var" ]` guard and
    ///      assigns that same `EXPR` — a branch taken only when `EXPR` is already smaller,
    ///      assigning exactly what was proven smaller, so `var` can only ever go DOWN, and
    ///   3. `EXPR` is the time remaining in this loop's own window (`window - WAITED`), so
    ///      the clamp restores the loop's polling semantics rather than some other bound.
    fn assert_sleep_var_is_clamped(label: &str, block: &str, var: &str, window_ident: &str) {
        let lines: Vec<&str> = block.lines().collect();
        let prefix = format!("{var}=");
        let mut initialised: Option<u64> = None;
        let mut clamps = 0usize;

        for (idx, line) in lines.iter().enumerate() {
            let Some(rhs) = line.trim().strip_prefix(prefix.as_str()) else {
                continue;
            };
            let rhs = rhs.trim();

            if initialised.is_none() {
                let init = rhs.parse::<u64>().unwrap_or_else(|_| {
                    panic!(
                        "{label}: `sleep \"${var}\"` — the first assignment is `{var}={rhs}`, \
                         not a literal. {var} must start from the rendered heartbeat interval \
                         or its bound is unprovable"
                    )
                });
                assert!(
                    init <= HEARTBEAT_MAX_INTERVAL_SECS,
                    "{label}: {var} is initialised to {init}s, ABOVE the instructed \
                     {HEARTBEAT_MAX_INTERVAL_SECS}s cadence — the loop would beat slower than \
                     the prompt it ships with"
                );
                initialised = Some(init);
                continue;
            }

            let guard = idx
                .checked_sub(1)
                .and_then(|prev| downward_guard_expression(lines[prev], var))
                .unwrap_or_else(|| {
                    panic!(
                        "{label}: `{var}={rhs}` is not the body of an \
                         `if [ ... -lt \"${var}\" ]` guard — an unguarded reassignment can \
                         RAISE the sleep above the {HEARTBEAT_MAX_INTERVAL_SECS}s cadence"
                    )
                });
            assert_eq!(
                guard, rhs,
                "{label}: the clamp tests `{guard}` but assigns `{rhs}` — only assigning the \
                 very expression proven smaller can lower {var}"
            );
            // Operand ORDER, not just operand presence. `$((WAITED - 480))` mentions both
            // idents and is textually identical on each side of the guard, so a containment
            // check alone accepts it — while it evaluates negative, `sleep` rejects the
            // argument, and the loop spins hot hammering the heartbeat endpoint. That is a
            // worse failure than the overshoot this clamp exists to fix.
            let remaining = format!("{window_ident} - WAITED");
            assert!(
                guard.contains(&remaining),
                "{label}: the clamp tests `{guard}`, which is not the time REMAINING in this \
                 loop's own window — that must be `{remaining}` in exactly that order. \
                 Reversed operands evaluate negative, `sleep` rejects it, and the loop spins \
                 without ever sleeping"
            );
            clamps += 1;
        }

        assert!(
            initialised.is_some(),
            "{label}: `sleep \"${var}\"` with no assignment to {var} anywhere in the block — \
             an unbounded sleep in a heartbeat loop"
        );
        assert!(
            clamps >= 1,
            "{label}: `sleep \"${var}\"` is never clamped down to the remaining poll window, \
             so a window shorter than {HEARTBEAT_MAX_INTERVAL_SECS}s overshoots it"
        );
    }

    /// #141 follow-up: a heartbeat nested in a bash loop is a cadence enforced by CODE, not
    /// by the model obeying prose — the loop's own `sleep` decides the real beat rate, and
    /// prose stating otherwise is decoration. The evaluator and prince polled files every
    /// 480s (first poll 1200s) with the heartbeat INSIDE that loop, so they beat 12x-30x
    /// slower than the instruction they shipped with, while the whole suite stayed green.
    /// Assert the structural rule instead of any literal: every `sleep` sitting between two
    /// heartbeats must stay within the instructed cadence. A literal sweep (the `60-90`
    /// check above) structurally cannot catch this.
    ///
    /// #169 review: #141 then over-corrected, sleeping the full cadence UNCONDITIONALLY
    /// inside the poll loop, so a 15s smoke window slept 40s — an 8x overshoot in the other
    /// direction. A sleep must therefore fit inside BOTH bounds: the cadence (going quiet is
    /// fatal) and the loop's own poll window (overshooting it changes the loop's semantics).
    /// Sleeping LESS than the cadence is always safe; sleeping more is not.
    #[test]
    fn heartbeat_loops_sleep_within_the_instructed_cadence() {
        // Counted across ALL profiles, and asserted only once every profile has been
        // scanned: the per-sleep assertions are the substantive ones, and a profile-scoped
        // count guard would short-circuit them before the short-window profiles ever ran.
        let mut heartbeat_blocks = 0usize;
        let mut clamped_sleeps: Vec<String> = Vec::new();

        for (profile, idle, active, evaluator_first) in POLL_PROFILES {
            let engine = TemplateEngine::default();
            let context = heartbeat_loop_context(idle, active, evaluator_first);
            let names: Vec<String> = engine.builtin_templates.keys().cloned().collect();

            for name in names {
                let rendered = engine
                    .render_template(&name, &context)
                    .unwrap_or_else(|err| panic!("{profile}/{name}: render failed: {err:?}"));

                for block in rendered.split("```bash").skip(1) {
                    let block = block.split("```").next().unwrap_or("");
                    if !block.contains("/heartbeat") {
                        continue;
                    }
                    heartbeat_blocks += 1;

                    let label = format!("{profile}/{name}");
                    let window = resolve_poll_window(&label, block);

                    let tokens: Vec<&str> = block.split_whitespace().collect();
                    for pair in tokens.windows(2) {
                        if pair[0] != "sleep" {
                            continue;
                        }
                        let token = pair[1].trim_matches('"');

                        if let Some(var) = token.strip_prefix('$') {
                            let (window_ident, _) = window.as_ref().unwrap_or_else(|| {
                                panic!(
                                    "{label}: `sleep {token}` is not inside a \
                                     `while [ \"$WAITED\" -lt ... ]` poll loop, so there is no \
                                     window to bound it against"
                                )
                            });
                            assert_sleep_var_is_clamped(&label, block, var, window_ident);
                            clamped_sleeps.push(format!("{profile}/{name}"));
                            continue;
                        }

                        let secs: u64 = token.parse().unwrap_or_else(|_| {
                            panic!(
                                "{label}: `sleep {token}` inside a heartbeat loop resolved to \
                                 neither a number nor a clamped variable — an unsubstituted \
                                 placeholder would hide the real cadence"
                            )
                        });
                        assert!(
                            secs <= HEARTBEAT_MAX_INTERVAL_SECS,
                            "{label}: heartbeat loop sleeps {secs}s, far longer than the \
                             instructed {HEARTBEAT_MAX_INTERVAL_SECS}s maximum — the prompt's \
                             stated cadence is decoration if the loop it ships with beats slower"
                        );
                        if let Some((_, bound)) = window.as_ref() {
                            assert!(
                                secs <= *bound,
                                "{label}: heartbeat loop sleeps {secs}s to serve a {bound}s poll \
                                 window — it overshoots the window it is waiting out and changes \
                                 the loop's polling semantics. Clamp to the remaining window."
                            );
                        }
                    }
                }
            }
        }

        // Guard the guard: if the block-detection heuristic stops matching, this test would
        // pass by scanning nothing. Name the two templates that actually carry the clamped
        // loops per profile, so losing any one of them fails loudly rather than quietly
        // shrinking the count.
        let profiles = POLL_PROFILES.len();
        assert!(
            heartbeat_blocks >= 4 * profiles,
            "expected to scan the evaluator and prince heartbeat loops in every profile, only \
             found {heartbeat_blocks} heartbeat-bearing bash blocks"
        );
        for (profile, ..) in POLL_PROFILES {
            for owner in ["roles/evaluator", "roles/prince"] {
                let expected = format!("{profile}/{owner}");
                // Two clamped loops apiece: evaluator idle + QA poll, prince verdict + fixers.
                let found = clamped_sleeps
                    .iter()
                    .filter(|got| **got == expected)
                    .count();
                assert_eq!(
                    found, 2,
                    "expected 2 clamped heartbeat sleeps in {expected}, found {found} — the \
                     four loops this guard exists for are {clamped_sleeps:?}"
                );
            }
        }
    }

    /// #169 review, rendered-output half: the constants are not the deliverable, the prompt
    /// text is. With a poll window SHORTER than the cadence, the rendered prompt must not
    /// instruct the longer sleep — and the clamp it does render must be bound to that
    /// window's actual number.
    #[test]
    fn a_poll_window_shorter_than_the_cadence_renders_no_longer_sleep() {
        let engine = TemplateEngine::default();
        let context = heartbeat_loop_context("5", "5", "5");
        let cadence_sleep = format!("sleep {HEARTBEAT_MAX_INTERVAL_SECS}");

        // The evaluator's window is the shell var it just assigned from the 5s poll values;
        // the prince's is the substituted literal. Both must clamp against their own window.
        let expected_clamps = [
            ("roles/evaluator", "SLEEP_TIME=$((WAIT_FOR - WAITED))"),
            ("roles/prince", "SLEEP_TIME=$((5 - WAITED))"),
        ];

        for (name, expected_clamp) in expected_clamps {
            let rendered = engine
                .render_template(name, &context)
                .expect("render heartbeat-loop template");

            assert!(
                !rendered.contains(&cadence_sleep),
                "{name}: renders `{cadence_sleep}` for a 5s poll window — an 8x-over sleep \
                 the window never asked for"
            );
            assert!(
                rendered.contains(expected_clamp),
                "{name}: the rendered clamp `{expected_clamp}` is not bound to the 5s window \
                 it was rendered with"
            );
            assert!(
                rendered.contains("sleep \"$SLEEP_TIME\""),
                "{name}: rendered prompt no longer sleeps the clamped value"
            );
        }

        // The evaluator's `$WAIT_FOR` is only a 5s bound because it was assigned from the 5s
        // poll values — assert that link, or the clamp above proves nothing about the window.
        let evaluator = engine
            .render_template("roles/evaluator", &context)
            .expect("render evaluator");
        assert!(
            evaluator.contains("WAIT_FOR=5"),
            "roles/evaluator: `$WAIT_FOR` is not the 5s poll window it was rendered with"
        );
    }

    #[test]
    fn heartbeat_snippet_uses_stdin_for_shell_safe_json() {
        let rendered = heartbeat_snippet(
            "http://localhost:18800",
            "session-123",
            "worker-1",
            "working",
            "Don't block",
            &[],
        );

        assert!(rendered.contains("cat <<'JSON' | curl"));
        assert!(rendered.contains("curl -fsS -X POST"));
        assert!(rendered.contains("--data-binary @-"));
        assert!(rendered.contains(r#""summary":"Don't block""#));
        assert!(!rendered.contains("completed_nodes"));
        assert!(!rendered.contains(" -d '"));
        assert_eq!(
            rendered,
            "cat <<'JSON' | curl -fsS -X POST \"http://localhost:18800/api/sessions/session-123/heartbeat\" \\\n  -H \"Content-Type: application/json\" \\\n  -H \"X-Hive-Agent-Token: $HIVE_AGENT_TOKEN\" \\\n  --data-binary @-\n{\"agent_id\":\"worker-1\",\"status\":\"working\",\"summary\":\"Don't block\"}\nJSON"
        );
    }

    #[test]
    fn heartbeat_snippet_preserves_legacy_completed_node_strings() {
        let rendered = heartbeat_snippet(
            "http://localhost:18800",
            "session-123",
            "session-123-worker-1",
            "completed",
            "Finished exact nodes",
            &[serde_json::json!("T2"), serde_json::json!("T3")],
        );
        let body = rendered
            .lines()
            .find(|line| line.starts_with('{'))
            .expect("heartbeat JSON body");
        let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(parsed["completed_nodes"], serde_json::json!(["T2", "T3"]));
    }

    #[test]
    fn heartbeat_snippet_emits_detailed_native_child_execution() {
        let rendered = heartbeat_snippet(
            "http://localhost:18800",
            "session-123",
            "session-123-worker-1",
            "completed",
            "Finished exact node through a native child",
            &[serde_json::json!({
                "node_id": "T2",
                "executed_as": {
                    "provider": "codex",
                    "tier": "low",
                    "model": "gpt-5.6-terra",
                    "flags": ["-c", "model_reasoning_effort=\"medium\""],
                    "channel": "native",
                    "source": "node"
                }
            })],
        );
        let body = rendered
            .lines()
            .find(|line| line.starts_with('{'))
            .expect("heartbeat JSON body");
        let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
        let completed = &parsed["completed_nodes"][0];

        assert_eq!(completed["node_id"], "T2");
        assert_eq!(completed["executed_as"]["provider"], "codex");
        assert_eq!(completed["executed_as"]["tier"], "low");
        assert_eq!(completed["executed_as"]["model"], "gpt-5.6-terra");
        assert_eq!(completed["executed_as"]["channel"], "native");
        assert_eq!(completed["executed_as"]["source"], "node");
    }

    #[test]
    fn rendered_worker_prompt_does_not_leak_generic_heartbeat_placeholders() {
        let mut variables = HashMap::new();
        variables.insert("agent_id".to_string(), "session-123-worker-1".to_string());
        variables.insert("heartbeat_status".to_string(), "working".to_string());
        variables.insert(
            "heartbeat_summary".to_string(),
            "Implementing backend task".to_string(),
        );

        let prompt = TemplateEngine::default()
            .render_worker_prompt(
                &WorkerRole::new("backend", "Backend", "claude"),
                &PromptContext {
                    session_id: "session-123".to_string(),
                    project_path: ".".to_string(),
                    task: Some("Build API".to_string()),
                    variables,
                },
            )
            .unwrap();

        assert!(!prompt.contains(concat!("<", "your-id", ">")));
        assert!(!prompt.contains(concat!("<", "what", ">")));
        assert!(!prompt.contains(concat!("working", "|", "idle")));
        assert!(prompt.contains(r#""agent_id":"session-123-worker-1""#));
        assert!(prompt.contains(r#""summary":"Implementing backend task""#));
    }

    #[test]
    fn rendered_worker_prompt_rejects_missing_generic_heartbeat_variables() {
        let err = TemplateEngine::default()
            .render_worker_prompt(
                &WorkerRole::new("backend", "Backend", "claude"),
                &PromptContext {
                    session_id: "session-123".to_string(),
                    project_path: ".".to_string(),
                    task: Some("Build API".to_string()),
                    variables: HashMap::new(),
                },
            )
            .expect_err("missing heartbeat variables should fail rendering");

        assert!(matches!(err, TemplateError::Invalid(_)));
        assert!(err
            .to_string()
            .contains("generic_heartbeat_snippet requires non-empty variable `agent_id`"));
    }

    #[test]
    fn rendered_worker_prompt_escapes_generic_heartbeat_json_values() {
        let mut variables = HashMap::new();
        variables.insert("agent_id".to_string(), "session-123-worker-1".to_string());
        variables.insert("heartbeat_status".to_string(), "working".to_string());
        variables.insert(
            "heartbeat_summary".to_string(),
            "Don't block with \"quotes\"\nand slashes \\".to_string(),
        );

        let prompt = TemplateEngine::default()
            .render_worker_prompt(
                &WorkerRole::new("backend", "Backend", "claude"),
                &PromptContext {
                    session_id: "session-123".to_string(),
                    project_path: ".".to_string(),
                    task: Some("Build API".to_string()),
                    variables,
                },
            )
            .unwrap();

        let heartbeat_body = prompt
            .lines()
            .find(|line| line.starts_with('{') && line.contains(r#""summary""#))
            .expect("heartbeat JSON body should be rendered");
        let parsed: serde_json::Value =
            serde_json::from_str(heartbeat_body).expect("heartbeat body should be valid JSON");
        assert_eq!(
            parsed["summary"],
            "Don't block with \"quotes\"\nand slashes \\"
        );
    }

    #[test]
    fn smoke_surface_applicability_preserves_real_ui_failure_rules() {
        let engine = TemplateEngine::default();
        for role in ["roles/qa-worker-ui", "roles/qa-worker-a11y", "roles/evaluator"] {
            let prompt = engine.render_template(role, &PromptContext {
                session_id: "smoke-applicability".into(), project_path: ".".into(),
                task: None, variables: HashMap::new(),
            }).unwrap();
            assert!(prompt.contains("N/A - no applicable UI surface; <scope evidence>"), "{role} must allow reasoned N/A");
            assert!(prompt.contains("a true UI failure must FAIL"), "{role} must retain real failures");
            assert!(prompt.contains("A missing browser alone does not establish N/A"), "{role} must not waive required UI checks");
            if role == "roles/qa-worker-ui" {
                assert!(prompt.contains("For applicable surfaces, you MUST run click-through flows"));
                assert!(prompt.contains("For applicable surfaces, you MUST verify buttons, links"));
            } else if role == "roles/qa-worker-a11y" {
                assert!(prompt.contains("For applicable surfaces, you MUST run axe-core"));
                assert!(prompt.contains("For applicable surfaces, you MUST check keyboard navigation"));
            }
            if role == "roles/evaluator" {
                assert!(prompt.contains("not FAIL or BLOCKED"));
                assert!(prompt.contains("implementation task files, excluding"));
                assert!(prompt.contains("Functional criteria still require API evidence and must PASS"));
            }
        }
    }

    #[test]
    fn qa_worker_ui_chrome_guidance_is_gated_by_support_flag() {
        let mut enabled = HashMap::new();
        enabled.insert("qa_worker_index".to_string(), "1".to_string());
        enabled.insert("custom_instructions".to_string(), "Test".to_string());
        enabled.insert("supports_chrome".to_string(), "true".to_string());
        enabled.insert(
            "auth_bypass_url".to_string(),
            "http://localhost".to_string(),
        );
        enabled.insert("auth_bypass_token".to_string(), "token".to_string());

        let enabled_prompt = TemplateEngine::default()
            .render_template(
                "roles/qa-worker-ui",
                &PromptContext {
                    session_id: "session-123".to_string(),
                    project_path: ".".to_string(),
                    task: None,
                    variables: enabled,
                },
            )
            .unwrap();

        assert!(enabled_prompt.contains("--chrome"));
        assert!(enabled_prompt.contains("built-in Chrome integration"));

        let mut disabled = HashMap::new();
        disabled.insert("qa_worker_index".to_string(), "1".to_string());
        disabled.insert("custom_instructions".to_string(), "Test".to_string());
        disabled.insert("supports_chrome".to_string(), "false".to_string());
        disabled.insert(
            "auth_bypass_url".to_string(),
            "http://localhost".to_string(),
        );
        disabled.insert("auth_bypass_token".to_string(), "token".to_string());

        let disabled_prompt = TemplateEngine::default()
            .render_template(
                "roles/qa-worker-ui",
                &PromptContext {
                    session_id: "session-123".to_string(),
                    project_path: ".".to_string(),
                    task: None,
                    variables: disabled,
                },
            )
            .unwrap();

        assert!(!disabled_prompt.contains("--chrome"));
        assert!(!disabled_prompt.contains("built-in Chrome integration"));
    }

    #[test]
    fn render_if_blocks_supports_nested_conditionals() {
        let mut variables = HashMap::new();
        variables.insert("outer".to_string(), "true".to_string());
        variables.insert("inner".to_string(), "true".to_string());

        let rendered = TemplateEngine::default().render_if_blocks(
            "before {{#if outer}}outer {{#if inner}}inner{{/if}} done{{/if}} after".to_string(),
            &variables,
        );

        assert_eq!(rendered, "before outer inner done after");
    }

    #[test]
    fn render_if_blocks_is_stable_across_hash_map_insertion_order() {
        let template = "{{#if a}}A{{/if}}{{#if ab}}AB{{/if}}".to_string();

        let mut variables_ab_first = HashMap::new();
        variables_ab_first.insert("ab".to_string(), "true".to_string());
        variables_ab_first.insert("a".to_string(), "true".to_string());

        let mut variables_a_first = HashMap::new();
        variables_a_first.insert("a".to_string(), "true".to_string());
        variables_a_first.insert("ab".to_string(), "true".to_string());

        let engine = TemplateEngine::default();
        let ab_first = engine.render_if_blocks(template.clone(), &variables_ab_first);
        let a_first = engine.render_if_blocks(template, &variables_a_first);

        assert_eq!(ab_first, "AAB");
        assert_eq!(ab_first, a_first);
    }

    #[test]
    fn every_rendered_builtin_heartbeat_uses_header_and_cli_transport() {
        let engine = TemplateEngine::default();
        let mut checked = 0;
        for cli in ["claude", "codex", "cursor"] {
            for (name, template) in &engine.builtin_templates {
                let mut variables = HashMap::new();
                for (key, value) in [("cli", cli), ("agent_id", "session-auth-worker-1"),
                    ("heartbeat_status", "working"), ("heartbeat_summary", "progress")] {
                    variables.insert(key.to_string(), value.to_string());
                }
                let prompt = engine.render_prompt_text(template, &PromptContext {
                    session_id: "session-auth".to_string(), project_path: "/repo".to_string(),
                    task: None, variables,
                }).expect("render builtin with authentication");
                let lines: Vec<_> = prompt.lines().collect();
                for (index, line) in lines.iter().enumerate() {
                    if !line.contains("/heartbeat") || !(line.contains("curl ") || line.contains("curl.exe ")) { continue; }
                    checked += 1;
                    let mut end = index;
                    while end + 1 < lines.len() && lines[end].trim_end().ends_with('\\') { end += 1; }
                    assert!(lines[index..=end].iter().any(|line| line.contains("X-Hive-Agent-Token: $HIVE_AGENT_TOKEN")), "{name}/{cli}: missing authenticated header");
                    assert!(line.contains(if cli == "cursor" { "curl.exe " } else { "curl " }), "{name}/{cli}: wrong transport");
                }
            }
        }
        assert!(checked >= 30, "builtin heartbeat census unexpectedly shrank");
    }

    #[test]
    fn stored_template_heartbeat_override_receives_header_and_wsl_transport() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("legacy.md"),
            "```bash\ncurl -fsS -X POST \"http://localhost:18800/api/sessions/{{session_id}}/heartbeat\" \\\n  -H \"Content-Type: application/json\" \\\n  -d '{\"agent_id\":\"queen\",\"status\":\"working\"}'\n```\n").unwrap();
        let engine = TemplateEngine::new(dir.path().to_path_buf());
        let prompt = engine.render_template("legacy", &PromptContext {
            session_id: "session-auth".to_string(), project_path: "/repo".to_string(), task: None,
            variables: HashMap::from([("cli".to_string(), "cursor".to_string())]),
        }).unwrap();
        assert!(prompt.contains("curl.exe -H \"X-Hive-Agent-Token: $HIVE_AGENT_TOKEN\""));
        assert!(prompt.contains("installed Git Bash"));
    }

    #[test]
    fn p_api_curl_renders_every_builtin_template_and_public_entrypoint() {
        let directory = tempfile::tempdir().unwrap();
        let engine = TemplateEngine::new(directory.path().to_path_buf());
        assert_eq!(engine.builtin_templates.len(), 21, "update the render matrix for new builtins");
        for cli in ["cursor", "wsl", "claude", "codex"] {
            let mut context = PromptContext {
                session_id: "p-session".to_string(), project_path: "/repo".to_string(),
                task: Some("Task".to_string()), ..PromptContext::default()
            };
            for (key, value) in [
                ("cli", cli), ("default_cli", "codex"), ("agent_id", "p-session-worker-1"),
                ("heartbeat_status", "working"), ("heartbeat_summary", "Progress"),
                ("execution_workspace", "/worktree"), ("has_global_wiki", "false"),
            ] {
                context.variables.insert(key.to_string(), value.to_string());
            }
            let mut command_templates = 0;
            for (name, source) in &engine.builtin_templates {
                let rendered = engine.render_template(name, &context).unwrap();
                assert!(!rendered.contains("{{api_curl}}"), "{name}/{cli}");
                let commands = rendered.lines().filter(|line| line.contains("localhost:18800") && (line.contains("curl ") || line.contains("curl.exe "))).collect::<Vec<_>>();
                if !commands.is_empty() { command_templates += 1; }
                if cli == "cursor" || cli == "wsl" {
                    for command in commands {
                        assert!(!command.contains("curl "), "{name}/{cli}: {command}");
                    }
                } else {
                    // The legacy literal command source is independent of I2: replacing
                    // the executable must preserve every other byte in native renders.
                    let legacy = source.replace("{{api_curl}}", "curl");
                    let expected = engine.render_prompt_text(&legacy, &context).unwrap();
                    assert_eq!(rendered, expected, "{name}/{cli} native byte compatibility");
                }
            }
            assert!(command_templates >= 16, "fixtures must exercise API commands, got {command_templates}");
            let entrypoints = [
                engine.render_worker_prompt(&WorkerRole::new("Backend", "backend", cli), &context).unwrap(),
                engine.render_queen_prompt(&crate::session::SessionType::Hive { worker_count: 2 }, &[], &context).unwrap(),
                engine.render_planner_prompt("Backend", &[], &context).unwrap(),
                engine.render_fusion_worker_prompt(&context).unwrap(),
                engine.render_fusion_judge_prompt(&context).unwrap(),
                engine.render_debater_prompt(&context).unwrap(),
                engine.render_debate_judge_prompt(&context).unwrap(),
                engine.render_resolver_prompt(&context).unwrap(),
            ];
            for rendered in entrypoints {
                for command in rendered.lines().filter(|line| line.contains("localhost:18800")) {
                    if cli == "cursor" || cli == "wsl" {
                        assert!(!command.contains("curl "), "{cli}: {command}");
                    }
                }
            }
        }
    }

}
