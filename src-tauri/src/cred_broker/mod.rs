//! Credential use through an exact command profile and a redacted child boundary.

pub(crate) mod approval;
mod channel;
mod child;
pub(crate) mod context;
pub(crate) mod http;
mod profile;
mod stream;
#[cfg(test)]
mod tests;
mod ticket;
#[cfg(test)]
pub(crate) use tests::run_prod_write_fixture;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use context::Context;
use profile::{Profile, Profiles, Source, Tier};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use crate::guard::{frozen, ledger, DecisionClass, DecisionRow, GuardDecision};

pub(crate) type Result<T> = std::result::Result<T, Failure>;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Failure {
    #[error("expected cred run <profile> -- <absolute executable> [args]")]
    Usage,
    #[error("the broker could not establish the managed seat context")]
    ContextInvalid,
    #[error("credential profiles are unavailable")]
    ProfileMissing,
    #[error("credential profile configuration is invalid")]
    ProfileInvalid,
    #[error("credential profile is unknown")]
    ProfileUnknown,
    #[error("command is outside the credential profile")]
    CommandDenied,
    #[error("Hive is frozen")]
    Frozen,
    #[error("guard policy or state is unavailable")]
    GuardUnavailable,
    #[error("credential source is unavailable")]
    SecretUnavailable,
    #[error("credential values are not allowed in command arguments")]
    SecretInCommand,
    #[error("the local app credential service is unavailable")]
    AppUnavailable,
    #[error("the app credential source was not isolated at seat launch")]
    SourceNotIsolated,
    #[error("production approval is unavailable")]
    ApprovalUnavailable,
    #[error("production approval expired")]
    ApprovalExpired,
    #[error("the operator rejected the production request")]
    ApprovalRejected,
    #[error("the allowed command changed while approval was pending")]
    ApprovalMismatch,
    #[error("credential decision could not be recorded")]
    LedgerUnavailable,
    #[error("the broker could not start the approved child")]
    ChildStart,
    #[error("the broker could not safely collect child output")]
    ChildOutput,
    #[error("the approved child exceeded the execution deadline")]
    ChildTimeout,
}

impl Failure {
    fn code(self) -> &'static str {
        match self {
            Self::Usage => "broker_usage",
            Self::ContextInvalid => "broker_context_invalid",
            Self::ProfileMissing => "broker_profiles_missing",
            Self::ProfileInvalid => "broker_profiles_invalid",
            Self::ProfileUnknown => "broker_profile_unknown",
            Self::CommandDenied => "broker_command_outside_profile",
            Self::Frozen => "hive_frozen",
            Self::GuardUnavailable => "broker_guard_unavailable",
            Self::SecretUnavailable => "broker_secret_unavailable",
            Self::SecretInCommand => "broker_secret_in_command",
            Self::AppUnavailable => "broker_app_unavailable",
            Self::SourceNotIsolated => "broker_source_not_isolated",
            Self::ApprovalUnavailable => "broker_approval_unavailable",
            Self::ApprovalExpired => "broker_approval_expired",
            Self::ApprovalRejected => "broker_approval_rejected",
            Self::ApprovalMismatch => "broker_approval_mismatch",
            Self::LedgerUnavailable => "ledger_unavailable",
            Self::ChildStart => "broker_child_start",
            Self::ChildOutput => "broker_child_output",
            Self::ChildTimeout => "broker_child_timeout",
        }
    }
}

struct Invocation {
    profile: String,
    executable: OsString,
    args: Vec<OsString>,
}

struct Broker<'a> {
    context: &'a Context,
    profile_file: PathBuf,
}

struct Matched {
    profile: Profile,
    executable: PathBuf,
    cwd: PathBuf,
    command_index: usize,
}

pub(crate) fn run_cli(args: impl Iterator<Item = OsString>) -> i32 {
    let result = cli(args).and_then(write_output);
    match result {
        Ok(status) => status,
        Err(failure) => {
            let _ = writeln!(io::stderr().lock(), "Credential broker refused: {failure}.");
            2
        }
    }
}

fn cli(args: impl Iterator<Item = OsString>) -> Result<child::Output> {
    let session = std::env::var("HIVE_SESSION_ID").map_err(|_| Failure::ContextInvalid)?;
    let seat = std::env::var("HIVE_AGENT_ID").map_err(|_| Failure::ContextInvalid)?;
    let token = std::env::var("HIVE_AGENT_TOKEN").map_err(|_| Failure::ContextInvalid)?;
    let context = Context::load(&session, &seat, &token)?;
    let broker = Broker::new(&context)?;
    let cwd = std::env::current_dir()
        .and_then(std::fs::canonicalize)
        .map_err(|_| Failure::ContextInvalid);
    if !cwd.is_ok_and(|cwd| cwd.starts_with(&context.worktree)) {
        return broker.refuse(None, None, Failure::ContextInvalid);
    }
    let invocation = match Invocation::parse(args) {
        Ok(invocation) => invocation,
        Err(error) => return broker.refuse(None, None, error),
    };
    broker.dispatch(invocation, &token)
}

impl Invocation {
    fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Self> {
        let subcommand = args.next().ok_or(Failure::Usage)?;
        let profile = args
            .next()
            .and_then(|value| value.into_string().ok())
            .ok_or(Failure::Usage)?;
        let separator = args.next().ok_or(Failure::Usage)?;
        let executable = args.next().ok_or(Failure::Usage)?;
        if subcommand != "run" || separator != "--" || !profile::valid_label(&profile) {
            return Err(Failure::Usage);
        }
        let args: Vec<_> = args.take(129).collect();
        if args.len() > 128 {
            return Err(Failure::Usage);
        }
        Ok(Self {
            profile,
            executable,
            args,
        })
    }
}

impl<'a> Broker<'a> {
    fn new(context: &'a Context) -> Result<Self> {
        Ok(Self {
            context,
            profile_file: context::app_root()?.join(profile::PROFILE_FILE),
        })
    }

    fn dispatch(&self, invocation: Invocation, token: &str) -> Result<child::Output> {
        let matched = self.admit(&invocation)?;
        if matched.profile.tier != Tier::ProdWrite
            && matches!(matched.profile.source, Source::RepoEnvFile { .. })
        {
            return self.execute(&invocation, matched, false);
        }
        match http::request(self.context, token, &invocation) {
            Ok(result) => result,
            Err(error) => self.refuse(Some(&invocation.profile), Some(matched.profile.tier), error),
        }
    }

    fn execute_from_app(&self, invocation: &Invocation) -> Result<child::Output> {
        let matched = self.admit(invocation)?;
        self.execute(invocation, matched, true)
    }

    fn select(&self, invocation: &Invocation) -> Result<Matched> {
        self.match_profile(invocation, self.lookup(invocation)?)
    }

    fn lookup(&self, invocation: &Invocation) -> Result<Profile> {
        check_ready(self.context)?;
        Profiles::read(&self.profile_file)?
            .profiles
            .remove(&invocation.profile)
            .ok_or(Failure::ProfileUnknown)
    }

    fn match_profile(&self, invocation: &Invocation, profile: Profile) -> Result<Matched> {
        profile
            .match_command(&invocation.executable, &invocation.args)
            .and_then(|(executable, command_index)| {
                let cwd = executable
                    .parent()
                    .ok_or(Failure::CommandDenied)?
                    .to_owned();
                // Config and libraries under the managed worktree can change under a pinned argv.
                if executable.starts_with(&self.context.project_root)
                    || executable.starts_with(&self.context.worktree)
                {
                    return Err(Failure::CommandDenied);
                }
                Ok(Matched {
                    profile,
                    executable,
                    cwd,
                    command_index,
                })
            })
    }

    fn admit(&self, invocation: &Invocation) -> Result<Matched> {
        let profile = match self.lookup(invocation) {
            Ok(profile) => profile,
            Err(error) => return self.refuse(None, None, error),
        };
        let tier = profile.tier;
        let result = self.match_profile(invocation, profile);
        match result {
            Ok(matched) => Ok(matched),
            Err(error) => self.refuse(Some(&invocation.profile), Some(tier), error),
        }
    }

    fn execute(
        &self,
        invocation: &Invocation,
        mut matched: Matched,
        in_app: bool,
    ) -> Result<child::Output> {
        let tier = matched.profile.tier;
        if tier == Tier::ProdWrite && !in_app {
            return self.refuse(
                Some(&invocation.profile),
                Some(tier),
                Failure::ApprovalUnavailable,
            );
        }
        let preparation = (|| {
            if tier == Tier::ProdWrite {
                let fingerprint = matched.fingerprint(invocation)?;
                approval::wait(
                    self.context,
                    &invocation.profile,
                    matched.command_index,
                    fingerprint.clone(),
                )?;
                matched = self.select(invocation)?;
                if matched.fingerprint(invocation)? != fingerprint {
                    return Err(Failure::ApprovalMismatch);
                }
            }
            if let Source::AppEnv { name } = &matched.profile.source {
                if !self
                    .context
                    .scrubbed_app_env
                    .iter()
                    .any(|scrubbed| env_name_matches(scrubbed, name))
                {
                    return Err(Failure::SourceNotIsolated);
                }
            }
            child::verify_native_executable(&matched.executable)?;
            let secret = matched
                .profile
                .source
                .resolve(&self.context.project_root, in_app)?;
            let patterns = stream::Patterns::new(&secret);
            if matched.has_secret(invocation, &patterns) {
                return Err(Failure::SecretInCommand);
            }
            check_ready(self.context)?;
            Ok((secret, patterns))
        })();
        let (secret, patterns) = match preparation {
            Ok(secrets) => secrets,
            Err(Failure::SecretInCommand) => {
                return self.refuse(None, Some(tier), Failure::SecretInCommand)
            }
            Err(error) => return self.refuse(Some(&invocation.profile), Some(tier), error),
        };
        self.start_authorized(invocation, &matched, &secret)?
            .finish(patterns)
    }

    fn start_authorized(
        &self,
        invocation: &Invocation,
        matched: &Matched,
        secret: &str,
    ) -> Result<child::Running> {
        // Freeze, the decision row, and supervised spawn use the hook's lock.
        // Return the running child so output collection waits outside the lock.
        let lock = ledger::AdmissionLock::acquire_for_spawn(&self.context.state_dir)
            .map_err(|_| Failure::LedgerUnavailable)?;
        let failure = match frozen::is_frozen(&self.context.state_dir) {
            Ok(false) => None,
            Ok(true) => Some(Failure::Frozen),
            Err(_) => Some(Failure::GuardUnavailable),
        };
        let (decision, code) = match failure {
            Some(error) => (GuardDecision::Deny, error.code()),
            None => (GuardDecision::Allow, "broker_command_allowed"),
        };
        lock.append(&self.row(
            Some(&invocation.profile),
            Some(matched.profile.tier),
            decision,
            code,
        ))
        .map_err(|_| Failure::LedgerUnavailable)?;
        if let Some(error) = failure {
            return Err(error);
        }
        child::start(
            &matched.executable,
            &matched.cwd,
            &invocation.args,
            &self.context.child_environment,
            &matched.profile.child_env,
            secret,
        )
    }

    fn refuse<T>(&self, profile: Option<&str>, tier: Option<Tier>, error: Failure) -> Result<T> {
        self.record(profile, tier, GuardDecision::Deny, error.code())?;
        Err(error)
    }

    fn record(
        &self,
        profile: Option<&str>,
        tier: Option<Tier>,
        decision: GuardDecision,
        code: &str,
    ) -> Result<()> {
        ledger::append(
            &self.context.state_dir,
            &self.row(profile, tier, decision, code),
        )
        .map_err(|_| Failure::LedgerUnavailable)
    }

    fn row(
        &self,
        profile: Option<&str>,
        tier: Option<Tier>,
        decision: GuardDecision,
        code: &str,
    ) -> DecisionRow {
        DecisionRow {
            surface: ledger::SURFACE.into(),
            ts: ledger::timestamp(),
            session: self.context.session.clone(),
            seat: self.context.seat.clone(),
            vendor: self.context.vendor.clone(),
            tool: "cred.run".into(),
            input_summary: "credential profile invocation".into(),
            decision,
            reason_code: code.into(),
            rule_id: "credential_broker.v1".into(),
            class: DecisionClass::Routine,
            call_id: None,
            scope: None,
            write_scope: None,
            subagent_id: None,
            conversation_id: None,
            profile: profile.map(str::to_owned),
            tier: tier.map(|tier| tier.name().to_owned()),
        }
    }
}

fn env_name_matches(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

impl Matched {
    fn fingerprint(&self, invocation: &Invocation) -> Result<String> {
        let args: Option<Vec<_>> = invocation.args.iter().map(|arg| arg.to_str()).collect();
        let bytes = serde_json::to_vec(&(
            &self.executable,
            &self.cwd,
            args.ok_or(Failure::CommandDenied)?,
            &self.profile,
        ))
        .map_err(|_| Failure::CommandDenied)?;
        Ok(context::fingerprint(&bytes))
    }

    fn has_secret(&self, invocation: &Invocation, patterns: &stream::Patterns) -> bool {
        let secret_in_text = |value: &str| patterns.contains(value.as_bytes());
        secret_in_text(&invocation.profile)
            || [&self.executable, &self.cwd]
                .into_iter()
                .any(|path| path.to_str().is_none_or(secret_in_text))
            || invocation
                .args
                .iter()
                .any(|arg| arg.to_str().is_none_or(secret_in_text))
    }
}

fn check_ready(context: &Context) -> Result<()> {
    context.check_current()?;
    match frozen::is_frozen(&context.state_dir) {
        Ok(false) => {
            crate::guard::validate_policy(&context.state_dir.join(crate::guard::POLICY_FILE))
                .map_err(|_| Failure::GuardUnavailable)
        }
        Ok(true) => Err(Failure::Frozen),
        _ => Err(Failure::GuardUnavailable),
    }
}

/// Environment variable names to remove from every managed seat's launch envelope.
/// A missing operator file means there are no broker-managed environment sources.
pub(crate) fn app_env_names() -> Result<Vec<String>> {
    let source = context::app_root()?.join(profile::PROFILE_FILE);
    app_env_names_at(&source)
}

fn app_env_names_at(source: &Path) -> Result<Vec<String>> {
    let profiles = match Profiles::read(source) {
        Ok(profiles) => profiles,
        Err(Failure::ProfileMissing) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut names: Vec<_> = profiles
        .profiles
        .into_values()
        .filter_map(|profile| match profile.source {
            Source::AppEnv { name } => Some(name),
            Source::RepoEnvFile { .. } => None,
        })
        .collect();
    names.sort_unstable();
    names.dedup();
    Ok(names)
}

fn write_output(output: child::Output) -> Result<i32> {
    let stdout = STANDARD
        .decode(output.stdout)
        .map_err(|_| Failure::ChildOutput)?;
    let stderr = STANDARD
        .decode(output.stderr)
        .map_err(|_| Failure::ChildOutput)?;
    io::stdout()
        .lock()
        .write_all(&stdout)
        .map_err(|_| Failure::ChildOutput)?;
    io::stderr()
        .lock()
        .write_all(&stderr)
        .map_err(|_| Failure::ChildOutput)?;
    Ok(output.status)
}
