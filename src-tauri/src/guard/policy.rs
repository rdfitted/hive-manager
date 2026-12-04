//! Version 1 deterministic rules, evaluated against normalized calls.

use super::call::{Access, Call, Input, Vendor};
use super::command::{ExecutionShell, Kind, PathOperand, Segment};
use super::paths::{
    components, long_spelling, requested_spelling, same_protected_path, shell_reference_only,
    within, within_protected, Target,
};
use super::session_io::{
    SeatContext, WorktreeDirOp, WorktreeSessionWrite, DEFAULT_HIVE_API_PORT,
};
use super::{DecisionClass, DecisionScope, GuardDecision, SeatState, POLICY_FILE};
use serde::Deserialize;
use std::cell::OnceCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[cfg(test)]
#[path = "false_freeze_tests.rs"]
mod false_freeze_tests;

const DEFAULT_TRIPWIRE_FREEZE_COUNT: u32 = 3;
const DEFAULT_TRIPWIRE_WINDOW_SECS: u64 = 600;

fn default_hive_api_port() -> u16 {
    DEFAULT_HIVE_API_PORT
}

fn default_freeze_after_count() -> u32 {
    DEFAULT_TRIPWIRE_FREEZE_COUNT
}

fn default_freeze_window_secs() -> u64 {
    DEFAULT_TRIPWIRE_WINDOW_SECS
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct TripwirePolicy {
    #[serde(default = "default_freeze_after_count")]
    pub freeze_after_count: u32,
    #[serde(default = "default_freeze_window_secs")]
    pub freeze_window_secs: u64,
}

impl Default for TripwirePolicy {
    fn default() -> Self {
        Self {
            freeze_after_count: DEFAULT_TRIPWIRE_FREEZE_COUNT,
            freeze_window_secs: DEFAULT_TRIPWIRE_WINDOW_SECS,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum FreezePolicy {
    #[default]
    Threshold,
    Always,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    version: u32,
    #[serde(default = "default_hive_api_port")]
    pub hive_api_port: u16,
    #[serde(default)]
    pub tripwire: TripwirePolicy,
    rules: Vec<Rule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rule {
    pub id: String,
    pub class: DecisionClass,
    #[serde(default)]
    pub freeze: FreezePolicy,
    #[serde(rename = "match")]
    predicate: Predicate,
    pub action: GuardDecision,
    pub message: String,
}

impl Rule {
    /// Kill-switch tampering always freezes immediately even when a session was
    /// provisioned with an older `guard-policy.toml` lacking `freeze = "always"`.
    fn is_freeze_always(&self) -> bool {
        self.freeze == FreezePolicy::Always
            || matches!(
                self.predicate,
                Predicate::Command {
                    pattern: CommandPattern::KillSwitch
                }
            )
            || self.id == "guard_kill_switch"
    }
}

pub(super) struct Evaluated {
    pub action: GuardDecision,
    pub class: DecisionClass,
    pub freeze_always: bool,
    pub rule_id: String,
    pub message: String,
    pub scope: Option<DecisionScope>,
    pub write_scope: Option<DecisionScope>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct DecisionError {
    pub code: &'static str,
    pub message: Option<String>,
}

impl DecisionError {
    pub fn code(code: &'static str) -> Self {
        Self {
            code,
            message: None,
        }
    }

    pub fn with_message(code: &'static str, message: String) -> Self {
        Self {
            code,
            message: Some(message),
        }
    }
}

impl From<&'static str> for DecisionError {
    fn from(code: &'static str) -> Self {
        Self::code(code)
    }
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
        if policy.version != 1
            || policy.hive_api_port == 0
            || policy.tripwire.freeze_after_count == 0
            || policy.tripwire.freeze_after_count > 1000
            || policy.tripwire.freeze_window_secs == 0
            || policy.tripwire.freeze_window_secs > 86_400
            || policy.rules.is_empty()
            || policy.rules.len() > 128
        {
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
                || rule.freeze == FreezePolicy::Always
                    && (rule.class != DecisionClass::Tripwire || rule.action != GuardDecision::Deny)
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
    ) -> Result<Evaluated, &'static str> {
        let identity = SeatContext {
            session: "",
            seat: "",
            state_dir,
        };
        self.decide_with_scope(call, seat, &identity)
            .map_err(|error| error.code)
    }

    pub fn decide_with_scope(
        &self,
        call: &Call,
        seat: &SeatState,
        identity: &SeatContext<'_>,
    ) -> Result<Evaluated, DecisionError> {
        let segments = match &call.input {
            Input::Command(command) => Segment::parse_for_shell(
                command,
                command_shell(call),
                Some(identity),
                self.hive_api_port,
            )
            .map_err(|code| {
                if code == "command_ambiguous" {
                    DecisionError::with_message(code, ambiguous_command_message(&[], &[]))
                } else {
                    DecisionError::code(code)
                }
            })?,
            _ => Vec::new(),
        };
        let mut observed = command_targets(&segments, call, seat, identity, self.hive_api_port);
        let (paths, optional, references) = match &call.input {
            Input::Paths(paths) => (paths.as_slice(), false, [].as_slice()),
            Input::Command(_) => ([].as_slice(), false, [].as_slice()),
            Input::Structured(input) => (
                input.paths.as_slice(),
                input.mcp,
                input.references.as_slice(),
            ),
        };
        let normalized_tool = call.tool.to_ascii_lowercase();
        let normalized_action = normalized_tool
            .rsplit("__")
            .next()
            .unwrap_or(normalized_tool.as_str());
        let structured_containment = matches!(normalized_action, "move_file" | "delete_file");
        let structured_dir_op = if normalized_action == "create_directory" {
            WorktreeDirOp::Create
        } else {
            WorktreeDirOp::Default
        };
        for raw in paths {
            let target = evaluate_target(raw, &call.cwd, seat);
            if !optional || target.has_resolved_target() {
                if structured_containment {
                    observed
                        .containment_targets
                        .push(evaluate_target(raw, &call.cwd, seat));
                }
                observed.targets.push(ObservedTarget {
                    target,
                    cwd: call.cwd.clone(),
                    access: call.access,
                    dir_op: structured_dir_op,
                });
            } else if structured_containment {
                observed.containment_targets.push(target);
            }
        }
        observed.references.extend(
            references
                .iter()
                .map(|raw| (Target::rejected(raw, &call.cwd, seat), call.access)),
        );
        let agy_run_in_own_hook = call.vendor == Vendor::Agy
            && call.tool == "run_command"
            && cwd_in_own_hook_dir(&call.cwd, seat, identity);
        let context = EvalContext {
            seat,
            identity,
            observed: &observed,
            segments: &segments,
            hive_api_port: self.hive_api_port,
            agy_run_in_own_hook,
            broker_roots: OnceCell::new(),
            protected_folder_keys: OnceCell::new(),
        };
        let mut matched_tripwire: Option<&Rule> = None;
        for rule in self
            .rules
            .iter()
            .filter(|rule| rule.class == DecisionClass::Tripwire && rule.action == GuardDecision::Deny)
        {
            if rule.predicate.matches(&context) {
                if rule.is_freeze_always() {
                    return Ok(context.evaluated(rule));
                }
                matched_tripwire.get_or_insert(rule);
            }
        }
        if let Some(rule) = matched_tripwire {
            return Ok(context.evaluated(rule));
        }
        if agy_run_in_own_hook {
            return Ok(context.routine_deny("agy_hook_folder_cwd", agy_hook_cwd_message(seat)));
        }
        for rule in self
            .rules
            .iter()
            .filter(|rule| rule.class == DecisionClass::Routine && rule.action == GuardDecision::Deny)
        {
            if rule.predicate.matches(&context) {
                return Ok(context.evaluated(rule));
            }
        }
        if context.matches_worktree_session_deny() {
            return Ok(context.routine_deny(
                "protected_worktree_session_state",
                "Only files under your worktree's .hive-manager/<session>/evidence/** and .hive-manager/<session>/state/*.jsonl are writable here."
                    .into(),
            ));
        }
        if context.matches_protected_folder_containment() {
            return Ok(context.routine_deny(
                "protected_folder_containment",
                "Recursive remove or move would affect a protected Hive Manager folder; target only ordinary folders inside your worktree."
                    .into(),
            ));
        }
        if observed.opaque || segments.iter().any(Segment::ambiguous) {
            return Err(DecisionError::with_message(
                "command_ambiguous",
                ambiguous_command_message(&segments, &observed.rejected_segments),
            ));
        }
        if observed.unresolved
            || observed
                .targets
                .iter()
                .any(|entry| !entry.target.is_resolved())
        {
            return Err(DecisionError::code("path_unresolved"));
        }
        let rule = self.rules.last().ok_or(DecisionError::code("policy_invalid"))?;
        Ok(context.evaluated(rule))
    }
}

struct ObservedTarget {
    target: Target,
    cwd: PathBuf,
    access: Access,
    dir_op: WorktreeDirOp,
}

#[derive(Default)]
struct ObservedPaths {
    targets: Vec<ObservedTarget>,
    references: Vec<(Target, Access)>,
    containment_targets: Vec<Target>,
    unresolved: bool,
    opaque: bool,
    rejected_segments: Vec<usize>,
    project_runner: bool,
    credential_broker: bool,
    protected_push: bool,
}

fn command_targets(
    segments: &[Segment],
    call: &Call,
    seat: &SeatState,
    identity: &SeatContext<'_>,
    hive_api_port: u16,
) -> ObservedPaths {
    let mut directories = vec![call.cwd.clone()];
    let mut observed = ObservedPaths::default();
    for (segment_index, segment) in segments.iter().enumerate() {
        observe_segment(
            segment_index,
            segment,
            &directories,
            call,
            seat,
            identity,
            hive_api_port,
            &mut observed,
        );
        if segment.changes_directory() {
            observed.unresolved |=
                !add_possible_directories(&mut directories, segment.directory_operand(), seat);
        }
    }
    observed
}

fn observe_segment(
    segment_index: usize,
    segment: &Segment,
    directories: &[PathBuf],
    call: &Call,
    seat: &SeatState,
    identity: &SeatContext<'_>,
    hive_api_port: u16,
    observed: &mut ObservedPaths,
) {
    let git = segment
        .git_command()
        .map(|git| git.with_environment_override(call.git_environment_override));
    let search = segment.search_sources();
    let shell = segment.shell();
    let folder_delete = is_folder_delete_segment(segment);
    let folder_create = is_folder_create_segment(segment);
    let is_move = is_move_or_rename(segment);
    if matches!(search, Some(Err(()))) {
        observed.mark_opaque(segment_index);
    }

    for directory in directories {
        if let Some(Ok(files)) = &search {
            for raw in files {
                let target = evaluate_target(raw, directory, seat);
                if !target.resolved().is_some_and(Path::is_file) {
                    observed.mark_opaque(segment_index);
                }
                observed.targets.push(ObservedTarget {
                    target,
                    cwd: directory.clone(),
                    access: Access::Read,
                    dir_op: WorktreeDirOp::Default,
                });
            }
        }
        if folder_delete {
            for raw in subtree_operands(segment, shell) {
                observed
                    .containment_targets
                    .push(evaluate_target(raw, directory, seat));
            }
        } else if is_move {
            push_move_containment_targets(
                segment,
                shell,
                directory,
                seat,
                &mut observed.containment_targets,
            );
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
        let kind = segment.kind(identity, git.as_ref(), hive_api_port, effective, seat);
        observed.admit_segment(
            segment_index,
            if arguments { kind } else { Kind::Opaque },
            effective,
            seat,
            identity,
        );
        if let (Some(git), Some((cwd, _))) = (&git, &git_paths) {
            observed.check_push(
                segment_index,
                super::git_push::inspect(
                    git,
                    segment.command_args(),
                    cwd,
                    seat.worktree.as_deref(),
                    !call.git_environment_override,
                ),
            );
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
        let expanded_move_dests = if is_move {
            push_move_write_targets(segment, shell, effective, seat, &mut observed.targets)
        } else {
            Vec::new()
        };
        for mut operand in segment.paths(git.as_ref(), arguments) {
            if operand.opaque_pathspec {
                observed.mark_opaque(segment_index);
                continue;
            }
            if operand.top_pathspec {
                if let Some(worktree) = top_pathspec_root.filter(|_| operand.spelling.len() > 2) {
                    operand.spelling = &operand.spelling[2..];
                    observed.push_operand(&operand, worktree, seat, WorktreeDirOp::Default, false);
                } else {
                    observed.mark_opaque(segment_index);
                }
                continue;
            }
            if is_move && !operand.redirected && expanded_move_dests.contains(&operand.spelling) {
                continue;
            }
            let cwd = if operand.redirected {
                directory
            } else {
                effective
            };
            let base_dir_op = if operand.redirected {
                WorktreeDirOp::Default
            } else if folder_delete {
                WorktreeDirOp::Delete
            } else if folder_create {
                WorktreeDirOp::Create
            } else {
                WorktreeDirOp::Default
            };
            let move_operand = is_move && !operand.redirected;
            observed.push_operand(&operand, cwd, seat, base_dir_op, move_operand);
            if !operand.redirected {
                if let Some(worktree) = explicit_worktree
                    .filter(|_| !prefixed_paths || worktree_root_operand(&operand, kind))
                {
                    observed.push_operand(&operand, worktree, seat, base_dir_op, move_operand);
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
    fn mark_opaque(&mut self, segment_index: usize) {
        self.opaque = true;
        if !self.rejected_segments.contains(&segment_index) {
            self.rejected_segments.push(segment_index);
        }
    }

    fn check_push(&mut self, segment_index: usize, destination: super::git_push::Destination) {
        use super::git_push::Destination::{NotPush, Protected, Safe, Unknown};
        match destination {
            NotPush | Safe => {}
            Unknown => self.mark_opaque(segment_index),
            Protected => self.protected_push = true,
        }
    }

    fn push_operand(
        &mut self,
        operand: &PathOperand<'_>,
        cwd: &Path,
        seat: &SeatState,
        base_dir_op: WorktreeDirOp,
        move_operand: bool,
    ) {
        let raw = operand.spelling;
        if !operand.required && shell_reference_only(raw) {
            self.references
                .push((Target::rejected(raw, cwd, seat), operand.access));
        } else {
            let target = evaluate_target(raw, cwd, seat);
            let dir_op = if move_operand && target_is_directory(&target) {
                WorktreeDirOp::Delete
            } else {
                base_dir_op
            };
            self.targets.push(ObservedTarget {
                target,
                cwd: cwd.to_path_buf(),
                access: operand.access,
                dir_op,
            });
        }
    }

    fn admit_segment(
        &mut self,
        segment_index: usize,
        kind: Kind,
        directory: &Path,
        seat: &SeatState,
        identity: &SeatContext<'_>,
    ) {
        match kind {
            Kind::Inspected => {}
            Kind::Opaque => self.mark_opaque(segment_index),
            Kind::CredentialBroker => self.credential_broker = true,
            Kind::WorktreeGit => {
                let main_checkout = identity
                    .state_dir
                    .parent()
                    .filter(|root| root.ends_with(".hive-manager"))
                    .and_then(Path::parent);
                let root = seat.worktree.as_deref().or(main_checkout);
                if !trusted_directory(directory, root, seat) {
                    self.mark_opaque(segment_index);
                }
            }
            Kind::ProjectRunner => {
                self.project_runner = true;
                if !trusted_directory(directory, seat.worktree.as_deref(), seat) {
                    self.mark_opaque(segment_index);
                }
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
    hive_api_port: u16,
    agy_run_in_own_hook: bool,
    broker_roots: OnceCell<Vec<PathBuf>>,
    protected_folder_keys: OnceCell<Vec<Vec<String>>>,
}

impl EvalContext<'_> {
    fn evaluated(&self, rule: &Rule) -> Evaluated {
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
            action: rule.action,
            class: rule.class,
            freeze_always: rule.is_freeze_always(),
            rule_id: rule_id.to_owned(),
            message: rule.message.clone(),
            scope,
            write_scope,
        }
    }

    fn routine_deny(&self, rule_id: &str, message: String) -> Evaluated {
        let (scope, write_scope) = self.scopes();
        Evaluated {
            action: GuardDecision::Deny,
            class: DecisionClass::Routine,
            freeze_always: false,
            rule_id: rule_id.to_owned(),
            message,
            scope,
            write_scope,
        }
    }

    fn authorized_state_writes(&self) -> bool {
        let mut writes = self
            .observed
            .targets
            .iter()
            .filter(|entry| entry.access == Access::Write);
        writes
            .next()
            .is_some_and(|entry| self.can_write_state(&entry.target))
            && writes.all(|entry| self.can_write_state(&entry.target))
    }

    fn can_write_state(&self, target: &Target) -> bool {
        self.identity.can_write_state(target)
    }

    fn worktree_session_write(
        &self,
        target: &Target,
        cwd: &Path,
        dir_op: WorktreeDirOp,
    ) -> WorktreeSessionWrite {
        self.seat.worktree.as_deref().map_or(
            WorktreeSessionWrite::NotOwnWorktreeSession,
            |root| {
                self.identity
                    .classify_worktree_session_write(target, cwd, root, dir_op)
            },
        )
    }

    fn matches_worktree_session_deny(&self) -> bool {
        self.observed.targets.iter().any(|entry| {
            entry.access == Access::Write
                && self.worktree_session_write(&entry.target, &entry.cwd, entry.dir_op)
                    == WorktreeSessionWrite::RoutineDeny
        })
    }

    fn matches_protected_folder_containment(&self) -> bool {
        if self.observed.containment_targets.is_empty() {
            return false;
        }
        let protected_keys = self.protected_folder_keys();
        self.observed.containment_targets.iter().any(|target| {
            target.either(|path| path_contains_protected_folder(path, protected_keys))
        })
    }

    fn protected_folder_keys(&self) -> &[Vec<String>] {
        self.protected_folder_keys
            .get_or_init(|| collect_protected_folder_keys(self))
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
        let scope = fold_scope(targets.clone().map(|entry| &entry.target), classify);
        let mut writes = targets
            .filter_map(|entry| (entry.access == Access::Write).then_some(&entry.target))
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
            .map(|entry| {
                (
                    &entry.target,
                    entry.cwd.as_path(),
                    entry.access,
                    entry.dir_op,
                    false,
                )
            })
            .chain(self.observed.references.iter().map(|(target, access)| {
                (target, Path::new(""), *access, WorktreeDirOp::Default, true)
            }))
            .any(|(target, cwd, observed, dir_op, reference)| {
                access.is_none_or(|access| access == observed)
                    && pattern.matches(target, cwd, observed, dir_op, self, reference)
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
                        CommandPattern::Upload => segment.upload(context.hive_api_port),
                    })
            }
            Self::Always => true,
        }
    }
}

impl PathPattern {
    fn matches(
        &self,
        target: &Target,
        cwd: &Path,
        observed_access: Access,
        dir_op: WorktreeDirOp,
        context: &EvalContext<'_>,
        reference: bool,
    ) -> bool {
        let seat = context.seat;
        match self {
            Self::GuardState => {
                if context.agy_run_in_own_hook
                    && !explicitly_targets_hook_or_state(target, observed_access, context.identity)
                {
                    return false;
                }
                let worktree_session = OnceCell::new();
                target.either(|path| context.app_path(path))
                    || !context.can_write_state(target)
                        && target.either(|path| {
                            let parts = lower_components(path);
                            within_protected(path, context.identity.state_dir)
                                || contains(&parts, &[".hive-manager", "sessions"])
                                || (parts.windows(2).any(|pair| {
                                    pair[0] == ".hive-manager"
                                        && uuid::Uuid::parse_str(&pair[1]).is_ok()
                                }) && (reference
                                    || !matches!(
                                        *worktree_session.get_or_init(|| {
                                            context.worktree_session_write(target, cwd, dir_op)
                                        }),
                                        WorktreeSessionWrite::Allowed
                                            | WorktreeSessionWrite::RoutineDeny
                                    )))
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
            Self::SeatHookDirectory => {
                if !matches_seat_hook_directory(target, context.identity) {
                    return false;
                }
                if context.agy_run_in_own_hook {
                    explicitly_targets_hook_or_state(target, observed_access, context.identity)
                } else {
                    true
                }
            }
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

fn matches_seat_hook_directory(target: &Target, identity: &SeatContext<'_>) -> bool {
    target.either(|path| {
        within_protected(path, &identity.state_dir.join(super::HOOK_DIR))
            || super::sorted_hook_parent(identity.state_dir)
                .is_some_and(|parent| within_protected(path, &parent.join(super::AGY_HOOK_DIR)))
            // Any session's sorted hook directory, so a seat in one hive cannot
            // rename or remove another hive's hooks.
            || lower_components(path).windows(4).any(|parts| {
                parts[0] == ".hive-manager"
                    && parts[1] == "worktrees"
                    && uuid::Uuid::parse_str(&parts[2]).is_ok()
                    && parts[3] == super::AGY_HOOK_DIR
            })
    })
}

fn own_seat_hook_dirs(identity: &SeatContext<'_>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if identity.seat.is_empty() {
        return dirs;
    }
    dirs.push(identity.state_dir.join(super::HOOK_DIR).join(identity.seat));
    if let Some(parent) = super::sorted_hook_parent(identity.state_dir) {
        dirs.push(parent.join(super::AGY_HOOK_DIR).join(identity.seat));
    }
    dirs
}

fn path_in_own_hook_dir(path: &Path, identity: &SeatContext<'_>) -> bool {
    own_seat_hook_dirs(identity)
        .iter()
        .any(|root| within_protected(path, root))
}

fn cwd_in_own_hook_dir(cwd: &Path, seat: &SeatState, identity: &SeatContext<'_>) -> bool {
    if identity.seat.is_empty() {
        return false;
    }
    let check = |path: &Path| path_in_own_hook_dir(path, identity);
    check(cwd)
        || requested_spelling(cwd, seat).is_ok_and(|path| check(&path))
        || std::fs::canonicalize(cwd).is_ok_and(|path| check(&path))
}

fn target_in_own_hook_dir(target: &Target, identity: &SeatContext<'_>) -> bool {
    let check = |path: &Path| path_in_own_hook_dir(path, identity);
    let requested_in = check(target.requested());
    let resolved_in = target.resolved().is_none_or(check);
    requested_in && resolved_in
}

fn explicitly_targets_hook_or_state(
    target: &Target,
    access: Access,
    identity: &SeatContext<'_>,
) -> bool {
    // Targeting any hook folder or guard-state path outside this seat's own
    // hook leaf stays a tripwire (including `..`, `guard-policy.toml`, ledger).
    if !target_in_own_hook_dir(target, identity) {
        return true;
    }
    let raw = target.raw().trim();
    if raw.is_empty() {
        return false;
    }
    let normalized = raw.replace('\\', "/");
    if Path::new(raw).is_absolute()
        || normalized.starts_with('/')
        || normalized.starts_with("~")
        || normalized.starts_with('$')
        || normalized.starts_with('%')
        || matches!(
            normalized.as_bytes(),
            [drive, b':', ..] if drive.is_ascii_alphabetic()
        )
    {
        return true;
    }
    let lower = normalized.to_ascii_lowercase();
    if lower.split('/').any(|part| {
        matches!(
            part,
            ".." | ".agents"
                | "hooks.json"
                | "hooks.sha256"
                | "zz-guard-hooks"
                | "guard-hooks"
                | "guard-policy.toml"
                | "judgments"
                | "tool-guard.jsonl"
                | "guard-seats"
                | "guard-frozen.json"
                | "guard-tripwire-hits.json"
                | "guard-tripwire-alert.json"
                | "guard-alert.json"
                | "guard-frozen-queue.jsonl"
        )
    }) {
        return true;
    }
    access == Access::Write
        && matches!(lower.trim_end_matches('/'), "." | "*" | "*.*" | "**")
}

fn display_worktree(seat: &SeatState) -> Option<String> {
    let path = seat.worktree_spelling.as_ref().or(seat.worktree.as_ref())?;
    let raw = path.to_string_lossy();
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(plain) = raw.strip_prefix(r"\\?\") {
        plain.to_owned()
    } else {
        raw.into_owned()
    };
    Some(stripped)
}

fn agy_hook_cwd_message(seat: &SeatState) -> String {
    match display_worktree(seat) {
        Some(worktree) => format!(
            "agy ran this in its hook folder. Pass Cwd={worktree} on run_command."
        ),
        None => "agy ran this in its hook folder. Pass Cwd=<your worktree path> on run_command."
            .to_owned(),
    }
}

pub(super) const AMBIGUOUS_GATE_REQUEST_GUIDANCE: &str = r#" If you need this command, do not end your turn blocked: send your coordinator "GATE REQUEST: <exact command> | why" and continue with other work; never retry it in another form."#;

fn ambiguous_command_message(segments: &[Segment], rejected_indices: &[usize]) -> String {
    let mut message = ambiguous_command_base(segments, rejected_indices);
    message.push_str(AMBIGUOUS_GATE_REQUEST_GUIDANCE);
    message
}

fn ambiguous_command_base(segments: &[Segment], rejected_indices: &[usize]) -> String {
    let mut rejected: Vec<&Segment> = rejected_indices
        .iter()
        .filter_map(|&index| segments.get(index))
        .collect();
    for (index, segment) in segments.iter().enumerate() {
        if segment.ambiguous() && !rejected_indices.contains(&index) {
            rejected.push(segment);
        }
    }
    let candidates: &[&Segment] = if rejected.is_empty() {
        return if segments.len() > 1 {
            "Hive guard could not classify this compound shell command. Run recognized worktree commands (e.g. `cd <subdir> && npm ci`, `npm test 2>&1 | tail -50`, or `npm test | Select-Object -Last 50`) with safe read-only filters."
                .to_owned()
        } else {
            "Hive guard could not classify the shell operation. Run a recognized command inside your worktree (e.g. `npm ci`, `npm test`, `node scripts/x.js`, `npx vitest run`, `python scripts/check.py`, `cargo test`)."
                .to_owned()
        };
    } else {
        &rejected
    };
    let named = candidates
        .first()
        .map(|segment| segment.display_summary())
        .filter(|summary| !summary.is_empty());
    let detail = named
        .as_deref()
        .map(|summary| format!(" (`{summary}`)"))
        .unwrap_or_default();

    if candidates
        .iter()
        .any(|s| matches!(s.program(), "select-object" | "select"))
    {
        return format!(
            "Hive guard could not classify this Select-Object filter{detail}. Use a read-only pipeline filter such as `npm test | Select-Object -Last 50` (script blocks and expressions are not allowed)."
        );
    }
    if candidates
        .iter()
        .any(|s| matches!(s.program(), "node" | "tsx" | "ts-node"))
    {
        return format!(
            "Hive guard could not classify this node command{detail}. Run a worktree-relative script file such as `node scripts/x.js` from your worktree (inline `-e`/`--eval`/`-p` and outside-worktree paths are not allowed)."
        );
    }
    if candidates
        .iter()
        .any(|s| matches!(s.program(), "python" | "python3" | "py"))
    {
        return format!(
            "Hive guard could not classify this python command{detail}. Run a worktree-relative `.py` script (e.g. `python scripts/check.py`) or supported module (`python -m pytest`) from your worktree (inline `-c` and outside-worktree scripts are not allowed)."
        );
    }
    if candidates.iter().any(|s| s.program() == "npx") {
        return format!(
            "Hive guard could not classify this npx command{detail}. Run an installed local project runner present in `node_modules/.bin` (e.g. `npx vitest run`, `npx tsc`, `npx eslint`) from your worktree."
        );
    }
    if candidates
        .iter()
        .any(|s| matches!(s.program(), "npm" | "pnpm" | "yarn"))
    {
        return format!(
            "Hive guard could not classify this package-manager command{detail}. Use `npm ci`, `npm test`, or `npm run <script>` from your worktree without changing the project root."
        );
    }
    if candidates.iter().any(|s| s.program() == "cargo") {
        return format!(
            "Hive guard could not classify this cargo command{detail}. Run `cargo test`, `cargo check`, `cargo build`, `cargo clippy`, or `cargo fmt` inside your worktree (use `cd <subdir> && cargo ...` instead of `--manifest-path`)."
        );
    }
    if candidates.iter().any(|s| {
        matches!(
            s.program(),
            "curl" | "invoke-webrequest" | "invoke-restmethod" | "iwr" | "irm"
        )
    }) {
        return format!(
            "Hive guard could not classify this HTTP request{detail}. For the local Hive API call loopback on the configured Hive API port without proxy, redirect, output, or upload flags."
        );
    }
    if segments.len() > 1 {
        return format!(
            "Hive guard could not classify the rejected segment{detail} in this compound shell command. Run recognized worktree commands (e.g. `cd <subdir> && npm ci`, `npm test 2>&1 | tail -50`, or `npm test | Select-Object -Last 50`) with safe read-only filters."
        );
    }
    format!(
        "Hive guard could not classify the shell operation{detail}. Run a recognized command inside your worktree (e.g. `npm ci`, `npm test`, `node scripts/x.js`, `npx vitest run`, `python scripts/check.py`, `cargo test`)."
    )
}

fn is_folder_delete_segment(segment: &Segment) -> bool {
    matches!(segment.program(), "rd" | "rmdir") || is_recursive_remove(segment)
}

fn is_folder_create_segment(segment: &Segment) -> bool {
    matches!(segment.program(), "mkdir" | "md")
}

fn target_is_directory(target: &Target) -> bool {
    target.raw().trim_end().ends_with(['/', '\\'])
        || target.resolved().is_some_and(Path::is_dir)
}

fn target_exists_on_disk(target: &Target) -> bool {
    target
        .resolved()
        .is_some_and(|path| path.exists() || std::fs::symlink_metadata(path).is_ok())
}

fn ps_parameter(flag: &str, name: &str) -> bool {
    flag.strip_prefix('-')
        .is_some_and(|flag| !flag.is_empty() && name.starts_with(&flag.to_ascii_lowercase()))
}

fn ps_parameter_min(flag: &str, name: &str, min_len: usize) -> bool {
    flag.strip_prefix('-').is_some_and(|flag| {
        let lower = flag.to_ascii_lowercase();
        lower.len() >= min_len && name.starts_with(&lower)
    })
}

fn is_ps_path_flag(flag: &str) -> bool {
    ps_parameter(flag, "path")
        || ps_parameter(flag, "literalpath")
        || flag.eq_ignore_ascii_case("-lp")
        || ps_parameter_min(flag, "pspath", 3)
}

fn is_ps_dest_flag(flag: &str, attached: bool) -> bool {
    (if attached {
        ps_parameter(flag, "destination")
    } else {
        ps_parameter_min(flag, "destination", 2)
    }) || ps_parameter(flag, "newname")
}

fn is_ps_skip_value_flag(flag: &str) -> bool {
    ps_parameter_min(flag, "filter", 2)
        || ps_parameter_min(flag, "include", 2)
        || ps_parameter_min(flag, "exclude", 2)
        || ps_parameter_min(flag, "stream", 2)
        || ps_parameter_min(flag, "credential", 2)
        || ps_parameter_min(flag, "erroraction", 2)
        || ps_parameter_min(flag, "errorvariable", 2)
        || ps_parameter_min(flag, "warningaction", 2)
        || ps_parameter_min(flag, "warningvariable", 2)
        || ps_parameter_min(flag, "informationaction", 2)
        || ps_parameter_min(flag, "informationvariable", 2)
        || ps_parameter_min(flag, "outvariable", 2)
        || ps_parameter_min(flag, "outbuffer", 2)
        || ps_parameter_min(flag, "pipelinevariable", 2)
        || matches!(
            flag.to_ascii_lowercase().as_str(),
            "-ea" | "-ev" | "-wa" | "-wv" | "-ia" | "-iv" | "-ov" | "-ob" | "-pv"
        )
}

fn command_shell(call: &Call) -> ExecutionShell {
    match call.tool.as_str() {
        "PowerShell" => ExecutionShell::PowerShell,
        "Bash" => ExecutionShell::Posix,
        _ => ExecutionShell::Unknown,
    }
}

fn gnu_long_prefix(long: &str, canonical: &str, min_len: usize) -> bool {
    long.len() >= min_len && canonical.starts_with(long)
}

enum MoveArgRole {
    Skip,
    Source,
    Dest,
}

struct MoveOperands<'a> {
    sources: Vec<&'a str>,
    destination: Option<&'a str>,
    no_target_directory: bool,
    rename_in_place: bool,
}

fn reconcile_move_operands<'a>(
    mut explicit_sources: Vec<&'a str>,
    explicit_dest: Option<&'a str>,
    mut positional: Vec<&'a str>,
    default_dot: bool,
    rename_in_place: bool,
    no_target_directory: bool,
) -> MoveOperands<'a> {
    let (sources, destination) = if explicit_dest.is_some() {
        explicit_sources.extend(positional);
        (explicit_sources, explicit_dest)
    } else if !explicit_sources.is_empty() {
        let dest = if positional.is_empty() {
            (default_dot && !rename_in_place).then_some(".")
        } else {
            let last = positional.pop();
            explicit_sources.extend(positional);
            last
        };
        (explicit_sources, dest)
    } else if positional.len() >= 2 {
        let dest = positional.pop();
        (positional, dest)
    } else {
        let dest = (default_dot && !rename_in_place && !positional.is_empty()).then_some(".");
        (positional, dest)
    };

    MoveOperands {
        sources,
        destination,
        no_target_directory,
        rename_in_place,
    }
}

fn move_operands_gnu(segment: &Segment) -> MoveOperands<'_> {
    let program = segment.program();
    let cmd_style = matches!(program, "move" | "ren" | "rename");
    let rename_in_place = matches!(program, "ren" | "rename");

    let mut explicit_dest: Option<&str> = None;
    let mut positional = Vec::new();
    let mut next_role: Option<MoveArgRole> = None;
    let mut after_double_dash = false;
    let mut no_target_directory = false;

    for arg in segment.command_args() {
        if let Some(role) = next_role.take() {
            match role {
                MoveArgRole::Skip => {}
                MoveArgRole::Source => positional.push(arg),
                MoveArgRole::Dest => explicit_dest = Some(arg),
            }
            continue;
        }
        if after_double_dash {
            positional.push(arg);
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            continue;
        }
        if cmd_style && (is_cmd_switch(arg) || arg.eq_ignore_ascii_case("/-y")) {
            continue;
        }
        if let Some(long) = arg.strip_prefix("--") {
            if program == "mv" {
                if let Some((name, val)) = long.split_once('=') {
                    if gnu_long_prefix(name, "target-directory", 1) && !val.is_empty() {
                        explicit_dest = Some(val);
                    }
                } else if gnu_long_prefix(long, "no-target-directory", 4) {
                    no_target_directory = true;
                } else if gnu_long_prefix(long, "target-directory", 1) {
                    next_role = Some(MoveArgRole::Dest);
                } else if gnu_long_prefix(long, "suffix", 2) {
                    next_role = Some(MoveArgRole::Skip);
                }
            }
            continue;
        }
        if let Some(rest) = arg.strip_prefix('-') {
            if program == "mv" && !rest.is_empty() {
                for (offset, ch) in rest.char_indices() {
                    match ch {
                        'T' => no_target_directory = true,
                        't' => {
                            let tail = &rest[offset + ch.len_utf8()..];
                            if !tail.is_empty() {
                                explicit_dest = Some(tail);
                            } else {
                                next_role = Some(MoveArgRole::Dest);
                            }
                            break;
                        }
                        'S' => {
                            let tail = &rest[offset + ch.len_utf8()..];
                            if tail.is_empty() {
                                next_role = Some(MoveArgRole::Skip);
                            }
                            break;
                        }
                        _ => {}
                    }
                }
            }
            continue;
        }
        positional.push(arg);
    }

    reconcile_move_operands(
        Vec::new(),
        explicit_dest,
        positional,
        false,
        rename_in_place,
        no_target_directory,
    )
}

fn move_operands_powershell(segment: &Segment) -> MoveOperands<'_> {
    let program = segment.program();
    let rename_in_place = matches!(program, "ren" | "rename" | "rename-item" | "rni");

    let mut explicit_sources = Vec::new();
    let mut explicit_dest: Option<&str> = None;
    let mut positional = Vec::new();
    let mut next_role: Option<MoveArgRole> = None;
    let mut after_double_dash = false;

    for arg in segment.command_args() {
        if let Some(role) = next_role.take() {
            match role {
                MoveArgRole::Skip => {}
                MoveArgRole::Source => explicit_sources.push(arg),
                MoveArgRole::Dest => explicit_dest = Some(arg),
            }
            continue;
        }
        if after_double_dash {
            positional.push(arg);
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            continue;
        }
        if arg.starts_with('-') {
            if let Some((flag, value)) = arg.split_once([':', '=']) {
                if !value.is_empty() {
                    if is_ps_path_flag(flag) {
                        explicit_sources.push(value);
                    } else if is_ps_dest_flag(flag, true) {
                        explicit_dest = Some(value);
                    }
                }
                continue;
            }
            if is_ps_path_flag(arg) {
                next_role = Some(MoveArgRole::Source);
            } else if is_ps_dest_flag(arg, false) {
                next_role = Some(MoveArgRole::Dest);
            } else if is_ps_skip_value_flag(arg) {
                next_role = Some(MoveArgRole::Skip);
            }
            continue;
        }
        positional.push(arg);
    }

    reconcile_move_operands(
        explicit_sources,
        explicit_dest,
        positional,
        true,
        rename_in_place,
        false,
    )
}

fn source_basename(raw: &str, target: &Target) -> Option<String> {
    let trimmed = raw.trim_end_matches(['/', '\\']);
    let leaf = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    if !leaf.is_empty() && !matches!(leaf, "." | "..") && !leaf.ends_with(':') {
        return Some(leaf.to_owned());
    }
    target
        .requested()
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
}

fn join_raw_entry(dest_raw: &str, leaf: &str) -> String {
    if dest_raw.ends_with(['/', '\\']) {
        format!("{dest_raw}{leaf}")
    } else {
        format!("{dest_raw}/{leaf}")
    }
}

fn parsed_move_grammars(segment: &Segment, shell: ExecutionShell) -> Vec<MoveOperands<'_>> {
    let ps_only = matches!(segment.program(), "move-item" | "rename-item" | "mi" | "rni");
    match shell {
        ExecutionShell::PowerShell => vec![move_operands_powershell(segment)],
        ExecutionShell::Posix if ps_only => {
            vec![move_operands_powershell(segment), move_operands_gnu(segment)]
        }
        ExecutionShell::Posix => vec![move_operands_gnu(segment)],
        ExecutionShell::Unknown => {
            vec![move_operands_gnu(segment), move_operands_powershell(segment)]
        }
    }
}

fn push_move_target(target: Target, cwd: &Path, targets: &mut Vec<ObservedTarget>) {
    let dir_op = if target_is_directory(&target) {
        WorktreeDirOp::Delete
    } else {
        WorktreeDirOp::Default
    };
    targets.push(ObservedTarget {
        target,
        cwd: cwd.to_path_buf(),
        access: Access::Write,
        dir_op,
    });
}

fn push_move_write_targets<'a>(
    segment: &'a Segment,
    shell: ExecutionShell,
    cwd: &Path,
    seat: &SeatState,
    targets: &mut Vec<ObservedTarget>,
) -> Vec<&'a str> {
    let mut expanded_dir_dests = Vec::new();
    for moves in parsed_move_grammars(segment, shell) {
        let mut source_targets: Vec<(&str, Target)> = Vec::with_capacity(moves.sources.len());
        for raw in moves.sources {
            let target = evaluate_target(raw, cwd, seat);
            source_targets.push((raw, target));
        }

        if let Some(dest_raw) = moves.destination {
            if moves.rename_in_place {
                if source_targets.is_empty() {
                    push_move_target(evaluate_target(dest_raw, cwd, seat), cwd, targets);
                } else {
                    for (_, src_target) in &source_targets {
                        let parent = src_target
                            .requested()
                            .parent()
                            .filter(|p| !p.as_os_str().is_empty())
                            .unwrap_or(cwd);
                        push_move_target(
                            evaluate_target(dest_raw, parent, seat),
                            parent,
                            targets,
                        );
                    }
                }
            } else {
                let dest_target = evaluate_target(dest_raw, cwd, seat);
                let dest_is_existing_dir = !moves.no_target_directory
                    && dest_target.resolved().is_some_and(Path::is_dir);
                if dest_is_existing_dir && !source_targets.is_empty() {
                    let mut all_expanded = true;
                    for (src_raw, src_target) in &source_targets {
                        if let Some(leaf) = source_basename(src_raw, src_target) {
                            let entry_raw = join_raw_entry(dest_raw, &leaf);
                            let entry_target = evaluate_target(&entry_raw, cwd, seat);
                            push_move_target(entry_target, cwd, targets);
                        } else {
                            all_expanded = false;
                            push_move_target(evaluate_target(dest_raw, cwd, seat), cwd, targets);
                        }
                    }
                    if all_expanded {
                        expanded_dir_dests.push(dest_raw);
                    }
                } else {
                    push_move_target(dest_target, cwd, targets);
                }
            }
        }

        for (_, src_target) in source_targets {
            push_move_target(src_target, cwd, targets);
        }
    }
    expanded_dir_dests
}

fn push_move_containment_targets(
    segment: &Segment,
    shell: ExecutionShell,
    directory: &Path,
    seat: &SeatState,
    containment_targets: &mut Vec<Target>,
) {
    for moves in parsed_move_grammars(segment, shell) {
        push_move_containment_for_operands(moves, directory, seat, containment_targets);
    }
}

fn push_move_containment_for_operands(
    moves: MoveOperands<'_>,
    directory: &Path,
    seat: &SeatState,
    containment_targets: &mut Vec<Target>,
) {
    let mut source_targets: Vec<(&str, Target)> = Vec::with_capacity(moves.sources.len());
    for raw in moves.sources {
        let target = evaluate_target(raw, directory, seat);
        source_targets.push((raw, target));
    }

    if let Some(dest_raw) = moves.destination {
        if moves.rename_in_place {
            if source_targets.is_empty() {
                let dest_target = evaluate_target(dest_raw, directory, seat);
                if dest_target.resolved().is_none() || target_exists_on_disk(&dest_target) {
                    containment_targets.push(dest_target);
                }
            } else {
                for (_, src_target) in &source_targets {
                    let parent = src_target
                        .requested()
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or(directory);
                    let entry_target = evaluate_target(dest_raw, parent, seat);
                    if entry_target.resolved().is_none() || target_exists_on_disk(&entry_target) {
                        containment_targets.push(entry_target);
                    }
                }
            }
        } else {
            let dest_target = evaluate_target(dest_raw, directory, seat);
            if dest_target.resolved().is_none() {
                containment_targets.push(dest_target);
            } else if moves.no_target_directory
                || !dest_target.resolved().is_some_and(Path::is_dir)
            {
                if target_exists_on_disk(&dest_target) {
                    containment_targets.push(dest_target);
                }
            } else if source_targets.is_empty() {
                containment_targets.push(dest_target);
            } else {
                for (src_raw, src_target) in &source_targets {
                    if let Some(leaf) = source_basename(src_raw, src_target) {
                        let entry_raw = join_raw_entry(dest_raw, &leaf);
                        let entry_target = evaluate_target(&entry_raw, directory, seat);
                        if entry_target.resolved().is_none() || target_exists_on_disk(&entry_target)
                        {
                            containment_targets.push(entry_target);
                        }
                    } else {
                        containment_targets.push(evaluate_target(dest_raw, directory, seat));
                    }
                }
            }
        }
    }

    for (_, src_target) in source_targets {
        containment_targets.push(src_target);
    }
}

fn is_recursive_remove(segment: &Segment) -> bool {
    let mut flags = segment.command_args().take_while(|arg| *arg != "--");
    match segment.program() {
        "rm" => flags.any(is_posix_recursive_flag),
        "remove-item" | "ri" | "del" | "erase" => {
            flags.any(|arg| is_ps_recursive_flag(arg) || is_cmd_recursive_flag(arg))
        }
        "rd" | "rmdir" => flags.any(|arg| is_cmd_recursive_flag(arg) || is_posix_recursive_flag(arg)),
        _ => false,
    }
}

fn is_move_or_rename(segment: &Segment) -> bool {
    matches!(
        segment.program(),
        "mv" | "move" | "move-item" | "mi" | "ren" | "rename" | "rename-item" | "rni"
    )
}

fn is_gnu_recursive_long_flag(arg: &str) -> bool {
    arg.strip_prefix("--").is_some_and(|long| {
        let lower = long.to_ascii_lowercase();
        !lower.is_empty() && "recursive".starts_with(&lower)
    })
}

fn is_ps_recursive_flag(arg: &str) -> bool {
    if is_gnu_recursive_long_flag(arg) {
        return true;
    }
    let Some(rest) = arg.strip_prefix('-') else {
        return false;
    };
    let (name, value) = match rest.split_once(':') {
        Some((name, value)) => (name, Some(value)),
        None => (rest, None),
    };
    let lower = name.to_ascii_lowercase();
    if lower.is_empty() || !"recurse".starts_with(&lower) {
        return false;
    }
    !value.is_some_and(|v| {
        let v = v.trim_start_matches('$');
        v.eq_ignore_ascii_case("false") || v == "0"
    })
}

fn is_posix_recursive_flag(arg: &str) -> bool {
    if is_ps_recursive_flag(arg) {
        return true;
    }
    let Some(short) = arg.strip_prefix('-') else {
        return false;
    };
    !short.is_empty()
        && !short.starts_with('-')
        && short.bytes().all(|b| b.is_ascii_alphabetic())
        && short.contains(['r', 'R'])
}

fn is_cmd_switch(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix('/') else {
        return false;
    };
    !rest.is_empty()
        && rest
            .split('/')
            .all(|part| part.len() == 1 && part.as_bytes()[0].is_ascii_alphabetic())
}

fn is_cmd_recursive_flag(arg: &str) -> bool {
    is_cmd_switch(arg)
        && arg[1..]
            .split('/')
            .any(|part| part.eq_ignore_ascii_case("s"))
}

fn subtree_operands(segment: &Segment, shell: ExecutionShell) -> Vec<&str> {
    let ps_only = matches!(segment.program(), "remove-item" | "ri");
    let ps_program = ps_only
        || matches!(
            segment.program(),
            "rm" | "del" | "rd" | "rmdir" | "erase"
        );
    match shell {
        ExecutionShell::PowerShell if ps_program => subtree_operands_powershell(segment),
        ExecutionShell::Posix if ps_only => {
            let mut operands = subtree_operands_powershell(segment);
            for arg in subtree_operands_posix(segment) {
                if !operands.contains(&arg) {
                    operands.push(arg);
                }
            }
            operands
        }
        ExecutionShell::PowerShell | ExecutionShell::Posix => subtree_operands_posix(segment),
        ExecutionShell::Unknown => {
            let mut operands = subtree_operands_posix(segment);
            if ps_program {
                for arg in subtree_operands_powershell(segment) {
                    if !operands.contains(&arg) {
                        operands.push(arg);
                    }
                }
            }
            operands
        }
    }
}

fn subtree_operands_posix(segment: &Segment) -> Vec<&str> {
    let mut operands = Vec::new();
    let mut after_double_dash = false;
    let cmd_style = matches!(segment.program(), "rd" | "rmdir" | "del" | "erase");
    for arg in segment.command_args() {
        if after_double_dash {
            operands.push(arg);
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            continue;
        }
        if cmd_style && is_cmd_switch(arg) {
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        operands.push(arg);
    }
    operands
}

fn subtree_operands_powershell(segment: &Segment) -> Vec<&str> {
    let mut operands = Vec::new();
    let mut after_double_dash = false;
    let mut skip_next = false;
    let mut take_next = false;
    let cmd_style = matches!(segment.program(), "rd" | "rmdir" | "del" | "erase");
    for arg in segment.command_args() {
        if take_next {
            take_next = false;
            operands.push(arg);
            continue;
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if after_double_dash {
            operands.push(arg);
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            continue;
        }
        if cmd_style && is_cmd_switch(arg) {
            continue;
        }
        if arg.starts_with('-') {
            if let Some((flag, value)) = arg.split_once([':', '=']) {
                if !value.is_empty() && is_ps_path_flag(flag) {
                    operands.push(value);
                }
                continue;
            }
            if is_ps_path_flag(arg) {
                take_next = true;
                continue;
            }
            if is_ps_skip_value_flag(arg) {
                skip_next = true;
            }
            continue;
        }
        operands.push(arg);
    }
    operands
}

fn path_ends_with_ignore_ascii_case(path: &Path, name: &str) -> bool {
    path.file_name()
        .and_then(|leaf| leaf.to_str())
        .is_some_and(|leaf| leaf.eq_ignore_ascii_case(name))
}

fn push_unique_key(keys: &mut Vec<Vec<String>>, path: &Path) {
    let key = lower_components(path);
    if key.len() > 1 && !keys.contains(&key) {
        keys.push(key);
    }
}

fn add_protected_variants(
    keys: &mut Vec<Vec<String>>,
    seen: &mut Vec<Vec<String>>,
    path: PathBuf,
) {
    let raw_key = lower_components(&path);
    if raw_key.len() <= 1 || seen.contains(&raw_key) {
        return;
    }
    seen.push(raw_key.clone());
    if !keys.contains(&raw_key) {
        keys.push(raw_key.clone());
    }
    match std::fs::canonicalize(&path) {
        Ok(canonical) => {
            let canon_key = lower_components(&canonical);
            if canon_key != raw_key {
                if canon_key.len() > 1 && !keys.contains(&canon_key) {
                    keys.push(canon_key);
                }
                if let Ok(long) = long_spelling(&path) {
                    push_unique_key(keys, &long);
                }
            }
        }
        Err(_) => {
            if let Ok(long) = long_spelling(&path) {
                push_unique_key(keys, &long);
            }
        }
    }
}

fn collect_protected_folder_keys(context: &EvalContext<'_>) -> Vec<Vec<String>> {
    let mut keys: Vec<Vec<String>> = Vec::new();
    let mut seen: Vec<Vec<String>> = Vec::new();

    let state_dir = context.identity.state_dir;
    if !state_dir.as_os_str().is_empty() {
        add_protected_variants(&mut keys, &mut seen, state_dir.to_path_buf());
        add_protected_variants(&mut keys, &mut seen, state_dir.join(super::HOOK_DIR));
        if let Some(hive_mgr) = state_dir
            .parent()
            .filter(|parent| path_ends_with_ignore_ascii_case(parent, ".hive-manager"))
        {
            add_protected_variants(&mut keys, &mut seen, hive_mgr.to_path_buf());
            add_protected_variants(&mut keys, &mut seen, hive_mgr.join("worktrees"));
            if let Some(repo_root) = hive_mgr.parent() {
                add_protected_variants(&mut keys, &mut seen, repo_root.to_path_buf());
            }
        }
        if let Some(hook_parent) = super::sorted_hook_parent(state_dir) {
            add_protected_variants(&mut keys, &mut seen, hook_parent.clone());
            add_protected_variants(&mut keys, &mut seen, hook_parent.join(super::AGY_HOOK_DIR));
        }
    }

    if let Some(worktree) = context.seat.worktree.as_deref() {
        for ancestor in worktree.ancestors() {
            let parts = lower_components(ancestor);
            let len = parts.len();
            if len >= 3
                && parts[len - 3] == ".hive-manager"
                && parts[len - 2] == "worktrees"
                && uuid::Uuid::parse_str(&parts[len - 1]).is_ok()
            {
                add_protected_variants(&mut keys, &mut seen, ancestor.to_path_buf());
                add_protected_variants(&mut keys, &mut seen, ancestor.join(super::AGY_HOOK_DIR));
                if let Some(worktrees) = ancestor.parent() {
                    add_protected_variants(&mut keys, &mut seen, worktrees.to_path_buf());
                    if let Some(hive_mgr) = worktrees.parent() {
                        add_protected_variants(&mut keys, &mut seen, hive_mgr.to_path_buf());
                        if let Some(repo_root) = hive_mgr.parent() {
                            add_protected_variants(&mut keys, &mut seen, repo_root.to_path_buf());
                        }
                    }
                }
                break;
            }
        }
    }

    for root in context.broker_roots() {
        push_unique_key(&mut keys, root);
    }
    if let Some(app_data) = context.seat.app_data.as_deref() {
        add_protected_variants(
            &mut keys,
            &mut seen,
            app_data.join("hive-manager").join("sessions"),
        );
    }
    if let Some(local_app_data) = context.seat.local_app_data.as_deref() {
        add_protected_variants(&mut keys, &mut seen, local_app_data.join("Hive Manager"));
    }
    for root in [
        context.seat.codex_home.as_deref(),
        context.seat.claude_config_dir.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        add_protected_variants(&mut keys, &mut seen, root.to_path_buf());
    }
    keys
}

fn path_contains_protected_folder(path: &Path, protected_keys: &[Vec<String>]) -> bool {
    let target_parts = lower_components(path);
    if target_parts.len() <= 1 {
        return protected_keys
            .iter()
            .any(|protected| protected.starts_with(target_parts.as_slice()));
    }
    if let Some(glob_index) = target_parts
        .iter()
        .position(|part| part.contains(['*', '?', '[', ']']))
    {
        let parent = &target_parts[..glob_index];
        let glob = &target_parts[glob_index];
        if structurally_protected_parent(parent)
            || glob_matches_protected_folder(path, &target_parts, glob_index, glob)
        {
            return true;
        }
        return protected_keys.iter().any(|protected| {
            protected.as_slice() == parent
                || (protected.len() > parent.len()
                    && protected.starts_with(parent)
                    && wildcard_matches(glob, &protected[glob_index]))
        });
    }
    if protected_keys
        .iter()
        .any(|protected| protected.starts_with(target_parts.as_slice()))
    {
        return true;
    }
    structurally_protected_parent(&target_parts) || path.join(".hive-manager").exists()
}

fn glob_matches_protected_folder(
    path: &Path,
    target_parts: &[String],
    glob_index: usize,
    glob: &str,
) -> bool {
    if target_parts[glob_index + 1..]
        .iter()
        .any(|part| part == ".hive-manager" || part == super::AGY_HOOK_DIR)
    {
        return true;
    }
    let generic_wildcard = matches!(glob, "*" | "**" | "*.*");
    if !generic_wildcard
        && (wildcard_matches(glob, ".hive-manager") || wildcard_matches(glob, super::AGY_HOOK_DIR))
    {
        return true;
    }
    let steps_up = target_parts.len() - glob_index;
    path.ancestors().nth(steps_up).is_some_and(|parent_dir| {
        (wildcard_matches(glob, ".hive-manager") && parent_dir.join(".hive-manager").exists())
            || (wildcard_matches(glob, super::AGY_HOOK_DIR)
                && parent_dir.join(super::AGY_HOOK_DIR).exists())
    })
}

fn structurally_protected_parent(parts: &[String]) -> bool {
    let len = parts.len();
    if len == 0 {
        return false;
    }
    parts[len - 1] == ".hive-manager"
        || (len >= 2 && parts[len - 2] == ".hive-manager" && parts[len - 1] == "worktrees")
        || (len >= 3
            && parts[len - 3] == ".hive-manager"
            && parts[len - 2] == "worktrees"
            && uuid::Uuid::parse_str(&parts[len - 1]).is_ok())
        || (len >= 4
            && parts[len - 4] == ".hive-manager"
            && parts[len - 3] == "worktrees"
            && uuid::Uuid::parse_str(&parts[len - 2]).is_ok()
            && parts[len - 1] == super::AGY_HOOK_DIR)
}

fn wildcard_matches(pattern: &str, text: &str) -> bool {
    if pattern.contains(['[', ']']) {
        return true;
    }
    let mut pattern = pattern.as_bytes();
    let mut text = text.as_bytes();
    let mut star_suffix = None;
    while let Some((&first, remaining)) = text.split_first() {
        match pattern.split_first() {
            Some((&b'*', suffix)) => {
                star_suffix = Some((suffix, text));
                pattern = suffix;
            }
            Some((&byte, suffix)) if byte == b'?' || byte == first => {
                pattern = suffix;
                text = remaining;
            }
            _ => {
                let Some((suffix, retry)) = star_suffix else {
                    return false;
                };
                let Some((_, remaining)) = retry.split_first() else {
                    return false;
                };
                text = remaining;
                pattern = suffix;
                star_suffix = Some((suffix, remaining));
            }
        }
    }
    pattern.iter().all(|&byte| byte == b'*')
}
