//! Version 1 deterministic rules, evaluated against normalized calls.

use super::call::{Access, Call, Input};
use super::command::{Kind, PathOperand, Segment};
use super::paths::{
    components, requested_spelling, same_protected_path, shell_reference_only, within,
    within_protected, Target,
};
use super::session_io::SeatContext;
use super::{DecisionClass, DecisionScope, GuardDecision, SeatState, POLICY_FILE};
use serde::Deserialize;
use std::cell::OnceCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[cfg(test)]
#[path = "false_freeze_tests.rs"]
mod false_freeze_tests;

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

pub(super) struct Evaluated<'a> {
    pub rule: &'a Rule,
    pub rule_id: &'a str,
    pub scope: Option<DecisionScope>,
    pub write_scope: Option<DecisionScope>,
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
    SeatHookParent,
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
        let identity = SeatContext {
            session: "",
            seat: "",
            state_dir,
        };
        self.decide_with_scope(call, seat, &identity)
            .map(|decision| decision.rule)
    }

    pub fn decide_with_scope(
        &self,
        call: &Call,
        seat: &SeatState,
        identity: &SeatContext<'_>,
    ) -> Result<Evaluated<'_>, &'static str> {
        let segments = match &call.input {
            Input::Command(command) => {
                Segment::parse_for(command, call.tool == "PowerShell", Some(identity))?
            }
            _ => Vec::new(),
        };
        let mut observed = command_targets(&segments, call, seat, identity);
        let (paths, optional, references) = match &call.input {
            Input::Paths(paths) => (paths.as_slice(), false, [].as_slice()),
            Input::Command(_) => ([].as_slice(), false, [].as_slice()),
            Input::Structured(input) => (
                input.paths.as_slice(),
                input.mcp,
                input.references.as_slice(),
            ),
        };
        observed.targets.extend(paths.iter().filter_map(|raw| {
            let target = evaluate_target(raw, &call.cwd, seat);
            (!optional || target.has_resolved_target()).then_some((target, call.access))
        }));
        observed.references.extend(
            references
                .iter()
                .map(|raw| (Target::rejected(raw, &call.cwd, seat), call.access)),
        );
        let context = EvalContext {
            seat,
            identity,
            observed: &observed,
            segments: &segments,
            broker_roots: OnceCell::new(),
        };
        for class in [DecisionClass::Tripwire, DecisionClass::Routine] {
            for rule in self
                .rules
                .iter()
                .filter(|rule| rule.class == class && rule.action == GuardDecision::Deny)
            {
                if rule.predicate.matches(&context) {
                    return Ok(context.evaluated(rule));
                }
            }
        }
        if observed.opaque || segments.iter().any(Segment::ambiguous) {
            return Err("command_ambiguous");
        }
        if observed.unresolved
            || observed
                .targets
                .iter()
                .any(|(target, _)| !target.is_resolved())
        {
            return Err("path_unresolved");
        }
        let rule = self.rules.last().ok_or("policy_invalid")?;
        Ok(context.evaluated(rule))
    }
}

#[derive(Default)]
struct ObservedPaths {
    targets: Vec<(Target, Access)>,
    references: Vec<(Target, Access)>,
    unresolved: bool,
    opaque: bool,
    project_runner: bool,
    credential_broker: bool,
    protected_push: bool,
}

fn command_targets(
    segments: &[Segment],
    call: &Call,
    seat: &SeatState,
    identity: &SeatContext<'_>,
) -> ObservedPaths {
    let mut directories = vec![call.cwd.clone()];
    let mut observed = ObservedPaths::default();
    for segment in segments {
        observe_segment(segment, &directories, call, seat, identity, &mut observed);
        if segment.changes_directory() {
            observed.unresolved |=
                !add_possible_directories(&mut directories, segment.directory_operand(), seat);
        }
    }
    observed
}

fn observe_segment(
    segment: &Segment,
    directories: &[PathBuf],
    call: &Call,
    seat: &SeatState,
    identity: &SeatContext<'_>,
    observed: &mut ObservedPaths,
) {
    let git = segment.git_command();
    let kind = segment.kind(identity, git.as_ref());
    let search = segment.search_sources();
    observed.opaque |= matches!(search, Some(Err(())));

    for directory in directories {
        if let Some(Ok(files)) = &search {
            for raw in files {
                let target = evaluate_target(raw, directory, seat);
                observed.opaque |= !target.resolved().is_some_and(Path::is_file);
                observed.targets.push((target, Access::Read));
            }
        }

        let git_paths = git
            .as_ref()
            .map(|git| {
                let cwd = git.directory(directory, seat).ok_or(())?;
                let worktree = git.work_tree(&cwd, seat).ok_or(())?;
                Ok::<_, ()>((cwd, worktree))
            })
            .transpose();
        let arguments = git_paths.is_ok();
        let git_paths = git_paths.ok().flatten();
        let effective = git_paths
            .as_ref()
            .map_or(directory.as_path(), |(cwd, _)| cwd);
        observed.admit_segment(
            if arguments { kind } else { Kind::Opaque },
            effective,
            seat,
            identity,
        );
        if let (Some(git), Some((cwd, _))) = (&git, &git_paths) {
            observed.check_push(super::git_push::inspect(
                git,
                segment.command_args(),
                cwd,
                seat.worktree.as_deref(),
                !call.git_environment_override,
            ));
        }

        let worktree = git_paths
            .as_ref()
            .and_then(|(_, worktree)| worktree.as_deref());
        let explicit_worktree = worktree.filter(|worktree| *worktree != effective);
        let prefixed_paths = !call.git_environment_override
            && explicit_worktree
                .is_some_and(|worktree| git_cwd_within_worktree(effective, worktree, seat));
        let top_pathspec_root = worktree.filter(|_| {
            git.as_ref().is_some_and(|git| {
                !segment
                    .command_args()
                    .take(git.prefix_len)
                    .any(|arg| arg == "--literal-pathspecs")
            })
        });
        for mut operand in segment.paths(git.as_ref(), arguments) {
            if operand.opaque_pathspec {
                observed.opaque = true;
                continue;
            }
            if operand.top_pathspec {
                if let Some(worktree) = top_pathspec_root.filter(|_| operand.spelling.len() > 2) {
                    operand.spelling = &operand.spelling[2..];
                    observed.push_operand(&operand, worktree, seat);
                } else {
                    observed.opaque = true;
                }
                continue;
            }
            let cwd = if operand.redirected {
                directory
            } else {
                effective
            };
            observed.push_operand(&operand, cwd, seat);
            if !operand.redirected {
                if let Some(worktree) = explicit_worktree
                    .filter(|_| !prefixed_paths || worktree_root_operand(&operand, kind))
                {
                    observed.push_operand(&operand, worktree, seat);
                }
            }
        }
    }
}

fn worktree_root_operand(operand: &PathOperand<'_>, kind: Kind) -> bool {
    !matches!(kind, Kind::Inspected | Kind::WorktreeGit)
        || operand.spelling.starts_with([':', '-'])
        || operand.spelling.contains(['*', '?', '[', ']', '$', '%', '{', '}'])
}

fn git_cwd_within_worktree(cwd: &Path, worktree: &Path, seat: &SeatState) -> bool {
    // Git prefixes ordinary pathspecs with the cwd when it is inside the
    // selected worktree. The root is still a candidate when that is uncertain.
    requested_spelling(cwd, seat).is_ok_and(|cwd| within(&cwd, worktree))
        && cwd
            .canonicalize()
            .ok()
            .zip(worktree.canonicalize().ok())
            .is_some_and(|(cwd, worktree)| within(&cwd, &worktree))
}

impl ObservedPaths {
    fn check_push(&mut self, destination: super::git_push::Destination) {
        use super::git_push::Destination::{NotPush, Protected, Safe, Unknown};
        match destination {
            NotPush | Safe => {}
            Unknown => self.opaque = true,
            Protected => self.protected_push = true,
        }
    }

    fn push_operand(&mut self, operand: &PathOperand<'_>, cwd: &Path, seat: &SeatState) {
        let raw = operand.spelling;
        if !operand.required && shell_reference_only(raw) {
            self.references
                .push((Target::rejected(raw, cwd, seat), operand.access));
        } else {
            self.targets
                .push((evaluate_target(raw, cwd, seat), operand.access));
        }
    }

    fn admit_segment(
        &mut self,
        kind: Kind,
        directory: &Path,
        seat: &SeatState,
        identity: &SeatContext<'_>,
    ) {
        match kind {
            Kind::Inspected => {}
            Kind::Opaque => self.opaque = true,
            Kind::CredentialBroker => self.credential_broker = true,
            Kind::WorktreeGit => {
                let main_checkout = identity
                    .state_dir
                    .parent()
                    .filter(|root| root.ends_with(".hive-manager"))
                    .and_then(Path::parent);
                let root = seat.worktree.as_deref().or(main_checkout);
                self.opaque |= !trusted_directory(directory, root, seat);
            }
            Kind::ProjectRunner => {
                self.project_runner = true;
                self.opaque |= !trusted_directory(directory, seat.worktree.as_deref(), seat);
            }
        }
    }
}

fn trusted_directory(path: &Path, root: Option<&Path>, seat: &SeatState) -> bool {
    root.is_some_and(|root| {
        requested_spelling(path, seat).is_ok_and(|requested| within(&requested, root))
            && std::fs::canonicalize(path).is_ok_and(|physical| within(&physical, root))
    })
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
    identity: &'a SeatContext<'a>,
    observed: &'a ObservedPaths,
    segments: &'a [Segment],
    broker_roots: OnceCell<Vec<PathBuf>>,
}

impl EvalContext<'_> {
    fn evaluated<'a>(&self, rule: &'a Rule) -> Evaluated<'a> {
        let (scope, write_scope) = self.scopes();
        let rule_id = if rule.action == GuardDecision::Allow && self.observed.project_runner {
            "project_runner"
        } else if rule.action == GuardDecision::Allow && self.observed.credential_broker {
            "credential_broker"
        } else if rule.action == GuardDecision::Allow
            && scope == Some(DecisionScope::StateDir)
            && self.authorized_state_writes()
        {
            "role_state_write"
        } else {
            &rule.id
        };
        Evaluated {
            rule,
            rule_id,
            scope,
            write_scope,
        }
    }

    fn authorized_state_writes(&self) -> bool {
        let mut writes = self
            .observed
            .targets
            .iter()
            .filter(|(_, access)| *access == Access::Write);
        writes
            .next()
            .is_some_and(|(target, _)| self.can_write_state(target))
            && writes.all(|(target, _)| self.can_write_state(target))
    }

    fn can_write_state(&self, target: &Target) -> bool {
        self.identity.can_write_state(target)
            || self
                .seat
                .worktree
                .as_deref()
                .is_some_and(|root| self.identity.can_write_worktree_learning(target, root))
    }

    fn scopes(&self) -> (Option<DecisionScope>, Option<DecisionScope>) {
        let targets = self.observed.targets.iter();
        if targets.as_slice().is_empty() {
            return (None, Some(DecisionScope::NoWriteTargets));
        }
        let state_dir = std::fs::canonicalize(self.identity.state_dir).ok();
        let classify = |path: &Path| {
            if within(path, state_dir.as_deref()?) {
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
        let scope = fold_scope(targets.clone().map(|(target, _)| target), classify);
        let mut writes = targets
            .filter_map(|(target, access)| (*access == Access::Write).then_some(target))
            .peekable();
        let write_scope = if writes.peek().is_none() {
            Some(DecisionScope::NoWriteTargets)
        } else {
            fold_scope(writes, classify)
        };
        (scope, write_scope)
    }

    fn matches_path(&self, pattern: &PathPattern, access: Option<Access>) -> bool {
        self.observed
            .targets
            .iter()
            .map(|path| (path, false))
            .chain(self.observed.references.iter().map(|path| (path, true)))
            .any(|((target, observed), reference)| {
                access.is_none_or(|access| access == *observed)
                    && pattern.matches(target, self, reference)
            })
    }

    fn broker_roots(&self) -> &[PathBuf] {
        self.broker_roots.get_or_init(|| {
            let anchored = crate::cred_broker::context::app_root().ok();
            let conventional = dirs::config_dir().map(|root| root.join("hive-manager"));
            [anchored, conventional]
                .into_iter()
                .flatten()
                .flat_map(|root| {
                    let canonical = std::fs::canonicalize(&root).ok();
                    std::iter::once(root).chain(canonical)
                })
                .collect()
        })
    }

    fn app_path(&self, path: &Path) -> bool {
        self.broker_roots()
            .iter()
            .any(|root| within_protected(path, root))
    }

    fn broker_material(&self, path: &Path) -> bool {
        self.broker_roots()
            .iter()
            .any(|root| within_protected(path, &root.join("credential-broker")))
    }
}

fn fold_scope<'a>(
    mut targets: impl Iterator<Item = &'a Target>,
    classify: impl Fn(&Path) -> Option<DecisionScope>,
) -> Option<DecisionScope> {
    let first = classify(targets.next()?.resolved()?)?;
    targets.try_fold(first, |scope, target| {
        let next = classify(target.resolved()?)?;
        Some(if scope == next {
            scope
        } else {
            DecisionScope::Mixed
        })
    })
}

impl Predicate {
    fn matches(&self, context: &EvalContext<'_>) -> bool {
        match self {
            Self::Path { pattern, access } => context.matches_path(pattern, *access),
            Self::Command {
                pattern: CommandPattern::GitPush,
            } => context.observed.protected_push,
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
                        CommandPattern::GitPush => {
                            unreachable!("push decisions use repository context")
                        }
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
            Self::GuardState => {
                target.either(|path| context.app_path(path))
                    || !context.can_write_state(target)
                        && target.either(|path| {
                            let parts = lower_components(path);
                            within_protected(path, context.identity.state_dir)
                                || contains(&parts, &[".hive-manager", "sessions"])
                                || parts.windows(2).any(|pair| {
                                    pair[0] == ".hive-manager"
                                        && uuid::Uuid::parse_str(&pair[1]).is_ok()
                                })
                                || parts.iter().any(|part| part == POLICY_FILE)
                                || contains(&parts, &["guard", "policy.default.toml"])
                                || seat.app_data.as_ref().is_some_and(|root| {
                                    within_protected(path, &root.join("hive-manager/sessions"))
                                })
                                || seat.local_app_data.as_ref().is_some_and(|root| {
                                    within_protected(path, &root.join("Hive Manager"))
                                })
                        })
            }
            Self::SeatHookDirectory => target.either(|path| {
                within_protected(path, &context.identity.state_dir.join(super::HOOK_DIR))
                    || super::sorted_hook_parent(context.identity.state_dir).is_some_and(|parent| {
                        within_protected(path, &parent.join(super::AGY_HOOK_DIR))
                    })
                    // Any session's sorted hook directory, so a seat in one hive cannot
                    // rename or remove another hive's hooks.
                    || lower_components(path).windows(4).any(|parts| {
                        parts[0] == ".hive-manager"
                            && parts[1] == "worktrees"
                            && uuid::Uuid::parse_str(&parts[2]).is_ok()
                            && parts[3] == super::AGY_HOOK_DIR
                    })
            }),
            // Removing or moving a directory that holds sorted hooks takes the hooks with
            // it: `.hive-manager/worktrees` and `.hive-manager/worktrees/<sid>`. That is
            // `..` from every seat worktree, and read commands the guard does not know
            // (`Test-Path ..`) count as writes too, so this is a routine deny, not a freeze.
            Self::SeatHookParent => target.either(|path| {
                let parts = lower_components(path);
                let holds = |tail: &[String]| tail[0] == ".hive-manager" && tail[1] == "worktrees";
                parts.len() >= 2 && holds(&parts[parts.len() - 2..])
                    || parts.len() >= 3
                        && holds(&parts[parts.len() - 3..])
                        && uuid::Uuid::parse_str(&parts[parts.len() - 1]).is_ok()
            }),
            Self::HookSettings => target.either(|path| hook_settings(path, seat)),
            Self::Credential => target.either(|path| {
                let parts = lower_components(path);
                let leaf = parts.last().map_or("", String::as_str);
                context.broker_material(path)
                    || parts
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
            .any(|part| matches!(part.as_str(), ".codex" | ".agents"))
        || gemini_settings(&parts)
        || parts.windows(2).any(|pair| {
            pair[0] == ".claude"
                && (pair[1] == "hooks"
                    || pair[1].starts_with("settings") && pair[1].ends_with(".json"))
        })
        || [seat.codex_home.as_ref(), seat.claude_config_dir.as_ref()]
            .into_iter()
            .flatten()
            .any(|root| within_protected(path, root))
}

fn gemini_settings(parts: &[String]) -> bool {
    parts.iter().enumerate().any(|(index, part)| {
        if part != ".gemini" {
            return false;
        }
        let relative = &parts[index + 1..];
        relative.is_empty()
            || matches!(relative, [directory] if directory == "antigravity-cli")
            || relative
                .iter()
                .any(|part| matches!(part.as_str(), "settings.json" | "hooks.json" | "config"))
    })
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
    root.is_some_and(|root| same_protected_path(path, &root.join(name)))
}
