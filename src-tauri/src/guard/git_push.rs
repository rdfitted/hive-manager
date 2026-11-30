//! Classify push destinations using GitÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¾Ãƒâ€šÃ‚Â¢s effective configuration and current worktree.

use super::command::Segment;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Destination {
    NotPush,
    Safe,
    Unknown,
    Protected,
}

use Destination::{Protected, Safe, Unknown};

pub(super) fn changes_repository_environment(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.starts_with("GIT_CONFIG")
        || matches!(
            name.as_str(),
            "PATH"
                | "GIT_DIR"
                | "GIT_COMMON_DIR"
                | "GIT_WORK_TREE"
                | "GIT_NAMESPACE"
                | "HOME"
                | "USERPROFILE"
                | "XDG_CONFIG_HOME"
        )
}

pub(super) fn inspect(
    segment: &Segment,
    cwd: &Path,
    worktree: Option<&Path>,
    trust_repository: bool,
) -> Destination {
    if segment.program() != "git" {
        return Destination::NotPush;
    }
    let mut cwd = cwd.to_path_buf();
    let mut aliases = Vec::new();
    let mut overrides = Vec::new();
    let mut args = segment.command_args();
    while let Some(arg) = args.next() {
        match arg {
            "push" => return push(args, &cwd, worktree, &overrides, trust_repository),
            "-C" => {
                let Some(path) = args.next() else {
                    return Unknown;
                };
                cwd = cwd.join(path);
            }
            "-c" => {
                let Some(value) = args.next() else {
                    return Unknown;
                };
                remember_override(value, &mut aliases, &mut overrides);
            }
            arg if arg.starts_with("-c") => {
                remember_override(&arg[2..], &mut aliases, &mut overrides);
            }
            "--git-dir" | "--work-tree" | "--namespace" | "--config-env" => {
                args.next();
                overrides.push(("unresolved", ""));
            }
            arg if arg.starts_with('-') => overrides.push(("unresolved", "")),
            verb => {
                let alias = aliases
                    .iter()
                    .find(|(key, _): &&(&str, &str)| key.eq_ignore_ascii_case(verb));
                return alias.map_or(Destination::NotPush, |(_, body)| {
                    alias_push(body, args, &cwd, worktree, &overrides, trust_repository)
                });
            }
        }
    }
    Destination::NotPush
}

fn remember_override<'a>(
    value: &'a str,
    aliases: &mut Vec<(&'a str, &'a str)>,
    overrides: &mut Vec<(&'a str, &'a str)>,
) {
    let Some((key, value)) = value.split_once('=') else {
        overrides.push(("unresolved", ""));
        return;
    };
    match key.get(..6) {
        Some(prefix) if prefix.eq_ignore_ascii_case("alias.") => aliases.push((&key[6..], value)),
        _ => overrides.push((key, value)),
    }
}

fn alias_push<'a>(
    body: &'a str,
    args: impl Iterator<Item = &'a str>,
    cwd: &Path,
    worktree: Option<&Path>,
    overrides: &[(&str, &str)],
    trust_repository: bool,
) -> Destination {
    if let Some(shell) = body.trim_start().strip_prefix('!') {
        return if shell.contains("git push") && shell.contains("--force") {
            Protected
        } else {
            Unknown
        };
    }
    let mut words = body.split_ascii_whitespace();
    if words
        .next()
        .is_some_and(|verb| verb.eq_ignore_ascii_case("push"))
    {
        let operands: Vec<_> = words.chain(args).collect();
        return push(
            operands.into_iter(),
            cwd,
            worktree,
            overrides,
            trust_repository,
        );
    }
    Unknown
}

#[derive(Default)]
struct Operands<'a> {
    remote: Option<&'a str>,
    specs: Vec<&'a str>,
    delete: bool,
    opaque: bool,
}

fn push<'a>(
    args: impl Iterator<Item = &'a str>,
    cwd: &Path,
    worktree: Option<&Path>,
    overrides: &[(&str, &str)],
    trust_repository: bool,
) -> Destination {
    let Some(parsed) = parse_operands(args) else {
        return Protected;
    };
    let literal = parsed
        .specs
        .iter()
        .map(|spec| refspec(spec))
        .max()
        .unwrap_or(Safe);
    let config_risk = overrides
        .iter()
        .map(|(key, value)| override_risk(key, value))
        .max()
        .unwrap_or(Safe);
    if literal == Protected || config_risk == Protected {
        return Protected;
    }
    if parsed.opaque || !trust_repository || !overrides.is_empty() || literal == Unknown {
        return Unknown;
    }
    Repository::query(cwd, worktree).map_or(Unknown, |repository| repository.destination(&parsed))
}

fn parse_operands<'a>(mut args: impl Iterator<Item = &'a str>) -> Option<Operands<'a>> {
    let mut parsed = Operands::default();
    let mut flags = true;
    let mut positionals = Vec::new();
    while let Some(arg) = args.next() {
        match arg {
            "--" if flags => flags = false,
            "--repo" if flags => parsed.remote = args.next(),
            "-o" | "--push-option" if flags => parsed.opaque |= args.next().is_none(),
            arg if flags && arg.starts_with("--repo=") => parsed.remote = Some(&arg[7..]),
            arg if flags && arg.starts_with("--") => long_option(arg, &mut parsed)?,
            arg if flags && arg.starts_with('-') => {
                if short_options(arg, &mut parsed)? && args.next().is_none() {
                    parsed.opaque = true;
                }
            }
            _ => positionals.push(arg),
        }
    }
    let mut positionals = positionals.into_iter();
    if parsed.remote.is_none() {
        parsed.remote = positionals.next();
    }
    parsed.specs.extend(positionals);
    Some(parsed)
}

fn long_option(arg: &str, parsed: &mut Operands<'_>) -> Option<()> {
    let (flag, _) = arg.split_once('=').unwrap_or((arg, ""));
    match flag {
        "--force"
        | "--force-with-lease"
        | "--force-if-includes"
        | "--mirror"
        | "--all"
        | "--branches" => return None,
        "--delete" => parsed.delete = true,
        "--set-upstream"
        | "--no-verify"
        | "--dry-run"
        | "--porcelain"
        | "--quiet"
        | "--verbose"
        | "--atomic"
        | "--no-atomic"
        | "--progress"
        | "--no-progress"
        | "--no-force-with-lease"
        | "--follow-tags"
        | "--tags"
        | "--push-option" => {}
        _ => parsed.opaque = true,
    }
    Some(())
}

fn short_options(arg: &str, parsed: &mut Operands<'_>) -> Option<bool> {
    let mut flags = arg[1..].chars();
    while let Some(flag) = flags.next() {
        match flag {
            'f' => return None,
            'd' => parsed.delete = true,
            'o' => return Some(flags.as_str().is_empty()),
            'u' | 'n' | 'q' | 'v' => {}
            _ => parsed.opaque = true,
        }
    }
    Some(false)
}

fn override_risk(key: &str, value: &str) -> Destination {
    let key = key.to_ascii_lowercase();
    if (key == "push.default" && value.eq_ignore_ascii_case("matching"))
        || (key.starts_with("remote.") && key.ends_with(".mirror") && git_true(value))
    {
        return Protected;
    }
    if key.starts_with("remote.") && key.ends_with(".push") {
        return refspec(value);
    }
    Unknown
}

fn git_true(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "" | "true" | "yes" | "on" | "1"
    )
}

fn head(reference: &str) -> bool {
    matches!(reference, "HEAD" | "@")
}

fn refspec(spec: &str) -> Destination {
    let destination = spec
        .rsplit_once(':')
        .map_or(spec, |(_, destination)| destination);
    if spec.starts_with('+')
        || spec == ":"
        || matches!(
            destination.to_ascii_lowercase().as_str(),
            "main" | "master" | "refs/heads/main" | "refs/heads/master"
        )
    {
        Protected
    } else if spec.contains(':') && head(destination) {
        Unknown
    } else {
        unresolved_spelling(spec)
    }
}

fn unresolved_spelling(spec: &str) -> Destination {
    if spec.is_empty() || spec.ends_with(':') || spec.contains(['*', '$', '\u{0060}', '%']) {
        Unknown
    } else {
        Safe
    }
}
struct Repository {
    branch: Option<String>,
    config: Vec<(String, String)>,
}

impl Repository {
    fn query(cwd: &Path, worktree: Option<&Path>) -> Option<Self> {
        let git = git_executable(worktree.unwrap_or(cwd))?;
        let branch = worktree_branch(cwd)?;
        let deadline = Instant::now() + QUERY_TIMEOUT;
        let keys = r"^(push\.default|remote\.pushdefault|remote\..*\.(push|mirror|url|pushurl|fetch|vcs|receivepack)|branch\..*\.(remote|merge|pushremote)|url\..*\.(insteadof|pushinsteadof))$";
        let (status, config) = run_git(
            &git,
            cwd,
            &["config", "--includes", "--null", "--get-regexp", keys],
            deadline,
        )?;
        let config = match status {
            0 => config.strip_suffix('\0')?,
            1 if config.is_empty() => "",
            _ => return None,
        };
        let config = config
            .split_terminator('\0')
            .map(|entry| {
                let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
                (key.to_owned(), value.to_owned())
            })
            .collect();
        Some(Self { branch, config })
    }

    fn last(&self, key: &str) -> Option<&str> {
        self.config
            .iter()
            .rfind(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    fn remote<'a>(&'a self, branch: &str, explicit: Option<&'a str>) -> &'a str {
        explicit
            .or_else(|| self.last(&format!("branch.{branch}.pushremote")))
            .or_else(|| self.last("remote.pushdefault"))
            .or_else(|| self.last(&format!("branch.{branch}.remote")))
            .or_else(|| self.only_remote())
            .unwrap_or("origin")
    }

    fn only_remote(&self) -> Option<&str> {
        let mut remotes = self.config.iter().filter_map(|(key, _)| {
            let (remote, _) = key.strip_prefix("remote.")?.rsplit_once('.')?;
            Some(remote)
        });
        let first = remotes.next()?;
        remotes.all(|remote| remote == first).then_some(first)
    }

    fn unresolved_transport(&self, remote: &str) -> bool {
        let url_key = format!("remote.{remote}.url");
        let push_url_key = format!("remote.{remote}.pushurl");
        let vcs_key = format!("remote.{remote}.vcs");
        if self.last(&vcs_key).is_some()
            || self.last(&format!("remote.{remote}.receivepack")).is_some()
        {
            return true;
        }
        let has_push_urls = self.last(&push_url_key).is_some();
        let candidates = self.config.iter().filter_map(|(key, url)| {
            (key == &push_url_key || !has_push_urls && key == &url_key).then_some(url.as_str())
        });
        std::iter::once(remote).chain(candidates).any(|url| {
            url.contains("::")
                || self.config.iter().any(|(key, prefix)| {
                    key.starts_with("url.")
                        && (key.ends_with(".insteadof") || key.ends_with(".pushinsteadof"))
                        && url.starts_with(prefix)
                })
        })
    }

    fn destination(&self, push: &Operands<'_>) -> Destination {
        let branch = self.branch.as_deref().unwrap_or_default();
        let remote = self.remote(branch, push.remote);
        if self
            .last(&format!("remote.{remote}.mirror"))
            .is_some_and(git_true)
        {
            return Protected;
        }
        let destination = self.branch_destination(push, branch, remote);
        if destination != Protected && self.unresolved_transport(remote) {
            Unknown
        } else {
            destination
        }
    }

    fn branch_destination(&self, push: &Operands<'_>, branch: &str, remote: &str) -> Destination {
        if push.delete {
            return push
                .specs
                .iter()
                .map(|spec| if head(spec) { Unknown } else { refspec(spec) })
                .max()
                .unwrap_or(Unknown);
        }
        let key = format!("remote.{remote}.push");
        let specs: Vec<_> = self
            .config
            .iter()
            .filter(|(name, _)| name == &key)
            .map(|(_, spec)| spec.as_str())
            .collect();
        if push.specs.is_empty() {
            return if specs.is_empty() {
                self.default_destination(branch, remote)
            } else {
                specs.into_iter().map(refspec).max().unwrap_or(Unknown)
            };
        }
        push.specs
            .iter()
            .map(|spec| self.explicit_destination(spec, branch, &specs))
            .max()
            .unwrap_or(Unknown)
    }

    fn default_destination(&self, branch: &str, remote: &str) -> Destination {
        if branch.is_empty() {
            return Unknown;
        }
        match self.last("push.default").unwrap_or("simple") {
            "matching" => Protected,
            "current" => refspec(branch),
            "simple" if remote != self.fetch_remote(branch) => refspec(branch),
            "simple" => match self.upstream(branch) {
                Some(merge) if merge == format!("refs/heads/{branch}") => refspec(branch),
                _ => Unknown,
            },
            "upstream" | "tracking" if remote == self.fetch_remote(branch) => {
                self.upstream(branch).map_or(Unknown, refspec)
            }
            _ => Unknown,
        }
    }

    fn fetch_remote(&self, branch: &str) -> &str {
        self.last(&format!("branch.{branch}.remote"))
            .or_else(|| self.only_remote())
            .unwrap_or("origin")
    }

    fn upstream(&self, branch: &str) -> Option<&str> {
        let key = format!("branch.{branch}.merge");
        let mut merges = self.config.iter().filter(|(name, _)| name == &key);
        let (_, first) = merges.next()?;
        merges.next().is_none().then_some(first.as_str())
    }

    fn explicit_destination(&self, spec: &str, branch: &str, configured: &[&str]) -> Destination {
        if spec.contains(':') {
            return refspec(spec);
        }
        let source = if head(spec) { branch } else { spec };
        if source.is_empty() {
            return Unknown;
        }
        let source = source.strip_prefix("refs/heads/").unwrap_or(source);
        configured
            .iter()
            .filter_map(|mapping| {
                let (from, _) = mapping.trim_start_matches('+').split_once(':')?;
                let from = from.strip_prefix("refs/heads/").unwrap_or(from);
                (from == source || from.contains('*') || from.is_empty()).then(|| refspec(mapping))
            })
            .max()
            .unwrap_or_else(|| refspec(source))
    }
}

fn worktree_branch(cwd: &Path) -> Option<Option<String>> {
    // Repository-selection overrides can make Git use a different HEAD.
    // GIT_CONFIG applies only to git config, so it would give push a different view.
    let selectors = [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_NAMESPACE",
        "GIT_CEILING_DIRECTORIES",
        "GIT_CONFIG",
    ];
    if selectors.iter().any(|key| std::env::var_os(key).is_some()) {
        return None;
    }
    let marker = cwd
        .ancestors()
        .map(|path| path.join(".git"))
        .find(|path| path.exists())?;
    let git = if marker.is_dir() {
        marker
    } else {
        let pointer = git_text(&marker)?;
        marker
            .parent()?
            .join(pointer.trim().strip_prefix("gitdir: ")?)
    };
    let common = match std::fs::symlink_metadata(git.join("commondir")) {
        Ok(_) => git.join(git_text(&git.join("commondir"))?.trim()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => git.clone(),
        Err(_) => return None,
    };
    if !common.join("objects").is_dir()
        || !common.join("refs").is_dir()
        || ["remotes", "branches"]
            .iter()
            .any(|dir| has_legacy_remote(&common.join(dir)))
    {
        return None;
    }
    let head = git_text(&git.join("HEAD"))?;
    let Some(reference) = head.trim_end().strip_prefix("ref: ") else {
        return Some(None);
    };
    let branch = reference.strip_prefix("refs/heads/")?;
    if !Path::new(branch)
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)))
        || !direct_branch_ref(&common.join(reference))
    {
        return None;
    }
    Some(Some(branch.to_owned()))
}

fn direct_branch_ref(path: &Path) -> bool {
    // A loose symbolic ref can redirect HEAD to a different branch. Packed or
    // unborn branches have no loose file and can keep the branch in HEAD.
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => git_text(path).is_some_and(|name| {
            let name = name.trim_end();
            matches!(name.len(), 40 | 64) && name.bytes().all(|byte| byte.is_ascii_hexdigit())
        }),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        _ => false,
    }
}

fn has_legacy_remote(directory: &Path) -> bool {
    match std::fs::read_dir(directory) {
        Ok(mut files) => files.next().is_some(),
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

fn git_text(path: &Path) -> Option<String> {
    String::from_utf8(crate::guard::read_bounded(path).ok()?).ok()
}

#[cfg(not(test))]
const QUERY_TIMEOUT: Duration = Duration::from_millis(800);
// Fixture Git processes can queue behind concurrent HTTP test setup on Windows.
#[cfg(test)]
pub(super) const QUERY_TIMEOUT: Duration = Duration::from_secs(30);

fn git_executable(worktree: &Path) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let executable = if cfg!(windows) { "git.exe" } else { "git" };
    let git = std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(executable))
        .find(|candidate| candidate.is_file())?;
    let git = native_git_executable(git);
    let resolved = git.canonicalize().ok()?;
    (!super::paths::within(&git, worktree) && !super::paths::within(&resolved, worktree))
        .then_some(git)
}

fn native_git_executable(git: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(location) = git
        .parent()
        .filter(|dir| dir.ends_with("cmd") || dir.ends_with("bin"))
    {
        if let Some(root) = location.parent() {
            // Git for Windows places console-launcher shims in cmd/ and bin/.
            // Use the same installation's native executable for the bounded probe.
            for variant in ["mingw64", "mingw32"] {
                let native = root.join(variant).join("bin/git.exe");
                if native.is_file() {
                    return native;
                }
            }
        }
    }
    git
}

fn run_git(git: &Path, cwd: &Path, args: &[&str], deadline: Instant) -> Option<(i32, String)> {
    if Instant::now() >= deadline {
        return None;
    }
    let mut command = Command::new(git);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::process::hide_std_console_window(&mut command);
    #[cfg(test)]
    FIXTURE_CONFIG.with(|config| {
        if let Some(path) = config.borrow().as_ref() {
            command
                .env("GIT_CONFIG_GLOBAL", path)
                .env("GIT_CONFIG_NOSYSTEM", "1");
        }
    });
    let mut child = command.spawn().ok()?;
    let output = child.stdout.take().expect("piped Git stdout");
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = output.take(256 * 1024 + 1).read_to_end(&mut bytes);
        let _ = sender.send(
            result
                .ok()
                .filter(|size| *size <= 256 * 1024)
                .map(|_| bytes),
        );
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code()?,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let output = receiver
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()??;
    Some((status, String::from_utf8(output).ok()?))
}

#[cfg(test)]
thread_local! {
    static FIXTURE_CONFIG: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn with_fixture_config<T>(config: &Path, check: impl FnOnce() -> T) -> T {
    static GIT_FIXTURES: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _fixture = GIT_FIXTURES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    FIXTURE_CONFIG.set(Some(config.to_owned()));
    let result = check();
    FIXTURE_CONFIG.set(None);
    result
}
