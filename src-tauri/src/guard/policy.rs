//! Version 1 deterministic rules, evaluated against normalized calls.

use super::call::{Access, Call, Input};
use super::command::Segment;
use super::paths::{components, within, Target};
use super::{DecisionClass, DecisionScope, GuardDecision, SeatState, POLICY_FILE};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    version: u32,
    rules: Vec<Rule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rule {
    pub id: String,
    pub class: DecisionClass,
    #[serde(rename = "match")]
    predicate: Predicate,
    pub action: GuardDecision,
    pub message: String,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Predicate {
    Path {
        pattern: PathPattern,
        access: Option<Access>,
    },
    Command {
        pattern: CommandPattern,
    },
    Always,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum PathPattern {
    GuardState,
    SeatHookDirectory,
    HookSettings,
    Credential,
    OutsideWorktreeEnv,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum CommandPattern {
    KillSwitch,
    ProcessControl,
    GitPush,
    Upload,
}

impl Policy {
    pub fn parse(bytes: &[u8]) -> Result<Self, &'static str> {
        let text = std::str::from_utf8(bytes).map_err(|_| "invalid guard policy encoding")?;
        let policy: Self = toml::from_str(text).map_err(|_| "invalid guard policy TOML")?;
        if policy.version != 1 || policy.rules.is_empty() || policy.rules.len() > 128 {
            return Err("unsupported guard policy");
        }
        let mut ids = HashSet::new();
        let last = policy.rules.len() - 1;
        for (index, rule) in policy.rules.iter().enumerate() {
            let is_fallback = matches!(rule.predicate, Predicate::Always);
            if super::validate_id(&rule.id).is_err()
                || !ids.insert(&rule.id)
                || rule.message.is_empty()
                || rule.message.len() > 512
                || rule.message.chars().any(char::is_control)
                || is_fallback != (index == last)
                || (rule.action == GuardDecision::Allow) != is_fallback
                || is_fallback && rule.class != DecisionClass::Routine
            {
                return Err("invalid or duplicate guard rule");
            }
        }
        Ok(policy)
    }

    #[cfg(test)]
    pub fn decide(
        &self,
        call: &Call,
        seat: &SeatState,
        state_dir: &Path,
    ) -> Result<&Rule, &'static str> {
        self.decide_with_scope(call, seat, state_dir)
            .map(|(rule, _)| rule)
    }

    pub fn decide_with_scope(
        &self,
        call: &Call,
        seat: &SeatState,
        state_dir: &Path,
    ) -> Result<(&Rule, Option<DecisionScope>), &'static str> {
        let segments = match &call.input {
            Input::Command(command) => Segment::parse(command)?,
            _ => Vec::new(),
        };
        let (mut evaluated, unresolved) = command_targets(&segments, &call.cwd, seat);
        let (paths, optional, references) = match &call.input {
            Input::Paths(paths) => (paths.as_slice(), false, [].as_slice()),
            Input::Command(_) => ([].as_slice(), false, [].as_slice()),
            Input::Structured(input) => (
                input.paths.as_slice(),
                input.mcp,
                input.references.as_slice(),
            ),
        };
        evaluated.extend(paths.iter().filter_map(|raw| {
            let target = evaluate_target(raw, &call.cwd, seat);
            (!optional || target.is_resolved()).then_some((target, call.access))
        }));
        let references: Vec<_> = references
            .iter()
            .map(|raw| Target::rejected(raw, &call.cwd, seat))
            .collect();
        let context = EvalContext {
            seat,
            state_dir,
            targets: &evaluated,
            references: &references,
            reference_access: call.access,
            segments: &segments,
        };
        for class in [DecisionClass::Tripwire, DecisionClass::Routine] {
            for rule in self
                .rules
                .iter()
                .filter(|rule| rule.class == class && rule.action == GuardDecision::Deny)
            {
                if rule.predicate.matches(&context) {
                    return Ok((rule, context.scope()));
                }
            }
        }
        if segments.iter().any(Segment::ambiguous) {
            return Err("command_ambiguous");
        }
        if unresolved || evaluated.iter().any(|(target, _)| !target.is_resolved()) {
            return Err("path_unresolved");
        }
        let rule = self.rules.last().ok_or("policy_invalid")?;
        Ok((rule, context.scope()))
    }
}

fn command_targets(
    segments: &[Segment],
    cwd: &Path,
    seat: &SeatState,
) -> (Vec<(Target, Access)>, bool) {
    let mut directories = vec![cwd.to_path_buf()];
    let mut targets = Vec::new();
    let mut unresolved = false;
    for segment in segments {
        if segment.changes_directory() {
            unresolved |=
                !add_possible_directories(&mut directories, segment.directory_operand(), seat);
            continue;
        }
        for directory in &directories {
            targets.extend(
                segment
                    .paths()
                    .map(|(path, access)| (evaluate_target(path, directory, seat), access)),
            );
        }
    }
    (targets, unresolved)
}

fn evaluate_target(raw: &str, cwd: &Path, seat: &SeatState) -> Target {
    Target::new(raw, cwd, seat).unwrap_or_else(|_| Target::rejected(raw, cwd, seat))
}

fn add_possible_directories(
    directories: &mut Vec<std::path::PathBuf>,
    operand: Option<&str>,
    seat: &SeatState,
) -> bool {
    let Some(operand) = operand else { return false };
    let mut additions = Vec::new();
    for cwd in directories.iter() {
        let Ok(target) = Target::new(operand, cwd, seat) else {
            return false;
        };
        let Some(directory) = target.resolved().filter(|path| path.is_dir()) else {
            return false;
        };
        if !directories
            .iter()
            .chain(&additions)
            .any(|existing| existing == directory)
        {
            additions.push(directory.to_path_buf());
        }
    }
    if directories.len() + additions.len() > 16 {
        return false;
    }
    directories.extend(additions);
    true
}

struct EvalContext<'a> {
    seat: &'a SeatState,
    state_dir: &'a Path,
    targets: &'a [(Target, Access)],
    references: &'a [Target],
    reference_access: Access,
    segments: &'a [Segment],
}

impl EvalContext<'_> {
    fn scope(&self) -> Option<DecisionScope> {
        let mut targets = self.targets.iter().map(|(target, _)| target.resolved());
        let first = targets.next()??;
        let state_dir = std::fs::canonicalize(self.state_dir).ok()?;
        let classify = |path: &Path| {
            if within(path, &state_dir) {
                Some(DecisionScope::StateDir)
            } else {
                let worktree = self.seat.worktree.as_deref()?;
                Some(if within(path, worktree) {
                    DecisionScope::InWorktree
                } else {
                    DecisionScope::OutsideWorktree
                })
            }
        };
        targets.try_fold(classify(first)?, |scope, target| {
            let next = classify(target?)?;
            Some(if scope == next {
                scope
            } else {
                DecisionScope::Mixed
            })
        })
    }
}

impl Predicate {
    fn matches(&self, context: &EvalContext<'_>) -> bool {
        match self {
            Self::Path { pattern, access } => {
                context.targets.iter().any(|(target, observed)| {
                    access.is_none_or(|access| access == *observed)
                        && pattern.matches(target, context, false)
                }) || access.is_none_or(|access| access == context.reference_access)
                    && context
                        .references
                        .iter()
                        .any(|target| pattern.matches(target, context, true))
            }
            Self::Command { pattern } => {
                context
                    .segments
                    .iter()
                    .enumerate()
                    .any(|(index, segment)| match pattern {
                        CommandPattern::KillSwitch => segment.kill_switch(),
                        CommandPattern::ProcessControl => {
                            segment.process_control()
                                || index > 0
                                    && segment.piped_process_control(&context.segments[index - 1])
                        }
                        CommandPattern::GitPush => segment.git_push(),
                        CommandPattern::Upload => segment.upload(),
                    })
            }
            Self::Always => true,
        }
    }
}

impl PathPattern {
    fn matches(&self, target: &Target, context: &EvalContext<'_>, reference: bool) -> bool {
        let seat = context.seat;
        match self {
            Self::GuardState => target.either(|path| {
                let parts = lower_components(path);
                within(path, context.state_dir)
                    || contains(&parts, &[".hive-manager", "sessions"])
                    || parts.windows(2).any(|pair| {
                        pair[0] == ".hive-manager" && uuid::Uuid::parse_str(&pair[1]).is_ok()
                    })
                    || parts.iter().any(|part| part == POLICY_FILE)
                    || contains(&parts, &["guard", "policy.default.toml"])
                    || seat
                        .app_data
                        .as_ref()
                        .is_some_and(|root| within(path, &root.join("hive-manager/sessions")))
                    || seat
                        .local_app_data
                        .as_ref()
                        .is_some_and(|root| within(path, &root.join("Hive Manager")))
            }),
            Self::SeatHookDirectory => {
                target.either(|path| within(path, &context.state_dir.join(super::HOOK_DIR)))
            }
            Self::HookSettings => target.either(|path| hook_settings(path, seat)),
            Self::Credential => target.either(|path| {
                let parts = lower_components(path);
                let leaf = parts.last().map_or("", String::as_str);
                parts
                    .iter()
                    .any(|part| matches!(part.as_str(), ".secrets" | ".ssh"))
                    || leaf.ends_with(".pem")
                    || matches!(leaf, "hosts.yml" | "credential-profiles.toml")
                    || contains(&parts, &[".codex", "auth.json"])
                    || contains(&parts, &[".claude", ".credentials.json"])
                    || exact_child(path, seat.codex_home.as_deref(), "auth.json")
                    || exact_child(path, seat.claude_config_dir.as_deref(), ".credentials.json")
            }),
            Self::OutsideWorktreeEnv => {
                let worktree = seat.worktree.as_deref();
                let inside = if reference {
                    target.requested_inside(worktree)
                } else {
                    target.inside(worktree)
                };
                !inside
                    && target.either(|path| {
                        lower_components(path)
                            .iter()
                            .any(|part| part.starts_with(".env"))
                    })
            }
        }
    }
}

fn hook_settings(path: &Path, seat: &SeatState) -> bool {
    let parts = lower_components(path);
    contains(&parts, &[".git", "hooks"])
        || parts
            .iter()
            .any(|part| matches!(part.as_str(), ".codex" | ".agents" | ".gemini"))
        || parts.windows(2).any(|pair| {
            pair[0] == ".claude"
                && (pair[1] == "hooks"
                    || pair[1].starts_with("settings") && pair[1].ends_with(".json"))
        })
        || [seat.codex_home.as_ref(), seat.claude_config_dir.as_ref()]
            .into_iter()
            .flatten()
            .any(|root| within(path, root))
}

fn lower_components(path: &Path) -> Vec<String> {
    components(path)
        .into_iter()
        .map(|part| part.to_lowercase())
        .collect()
}

fn contains(parts: &[String], elements: &[&str]) -> bool {
    parts.windows(elements.len()).any(|window| {
        window
            .iter()
            .map(String::as_str)
            .eq(elements.iter().copied())
    })
}

fn exact_child(path: &Path, root: Option<&Path>, name: &str) -> bool {
    root.is_some_and(|root| components(path) == components(&root.join(name)))
}
