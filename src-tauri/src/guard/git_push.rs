//! Read only the local Git metadata needed to classify push destinations.

use super::command::Segment;
use std::io;
use std::path::Path;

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
            "GIT_DIR"
                | "GIT_COMMON_DIR"
                | "GIT_WORK_TREE"
                | "GIT_NAMESPACE"
                | "HOME"
                | "USERPROFILE"
                | "XDG_CONFIG_HOME"
        )
}

pub(super) fn inspect(segment: &Segment, cwd: &Path, trust_repository: bool) -> Destination {
    if segment.program() != "git" {
        return Destination::NotPush;
    }
    let mut cwd = cwd.to_path_buf();
    let mut aliases = Vec::new();
    let mut overrides = Vec::new();
    let mut args = segment.args();
    while let Some(arg) = args.next() {
        match arg {
            "push" => return push(args, &cwd, &overrides, trust_repository),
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
                    alias_push(body, args, &cwd, &overrides, trust_repository)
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
        return push(operands.into_iter(), cwd, overrides, trust_repository);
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
    overrides: &[(&str, &str)],
    trust_repository: bool,
) -> Destination {
    let Some(parsed) = parse_operands(args) else {
        return Protected;
    };
    let literal = parsed
        .specs
        .iter()
        .map(|spec| {
            if parsed.delete || spec.contains(':') || spec.starts_with('+') {
                refspec(spec)
            } else {
                unresolved_spelling(spec)
            }
        })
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
    let repository = match Repository::discover(cwd) {
        Ok(repository) => repository,
        Err(_) => return Unknown,
    };
    match repository {
        Some(repository) => repository.destination(&parsed),
        None if parsed.specs.is_empty() || parsed.specs.iter().any(|spec| head(spec)) => Unknown,
        None => parsed
            .specs
            .iter()
            .map(|spec| refspec(spec))
            .max()
            .unwrap_or(Unknown),
    }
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
    fn discover(cwd: &Path) -> io::Result<Option<Self>> {
        let Some(path) = cwd
            .ancestors()
            .map(|path| path.join(".git"))
            .find(|path| path.exists())
        else {
            return Ok(None);
        };
        let git = if path.is_dir() {
            path
        } else {
            let pointer = read(&path)?;
            let directory = pointer
                .trim()
                .strip_prefix("gitdir: ")
                .ok_or_else(invalid)?;
            path.parent().ok_or_else(invalid)?.join(directory)
        };
        Self::from_git_dir(&git).map(Some)
    }

    fn from_git_dir(git: &Path) -> io::Result<Self> {
        let head = read(&git.join("HEAD")).ok();
        let branch = head
            .as_deref()
            .and_then(|head| head.trim().strip_prefix("ref: refs/heads/"))
            .map(str::to_owned);
        let common = match read(&git.join("commondir")) {
            Ok(dir) => git.join(dir.trim()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => git.to_path_buf(),
            Err(error) => return Err(error),
        };
        let mut config = Vec::new();
        read_config(&common.join("config"), &mut config)?;
        if config
            .iter()
            .any(|(key, value)| key == "extensions.worktreeconfig" && git_true(value))
        {
            read_config(&git.join("config.worktree"), &mut config)?;
        }
        Ok(Self { branch, config })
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
            .unwrap_or("origin")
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
            "current" | "simple" => refspec(branch),
            "upstream" | "tracking" => {
                let fetch_remote = self.last(&format!("branch.{branch}.remote"));
                let merge = self.last(&format!("branch.{branch}.merge"));
                if fetch_remote != Some(remote) {
                    Unknown
                } else {
                    merge.map_or(Unknown, refspec)
                }
            }
            _ => Unknown,
        }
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

fn read_config(path: &Path, entries: &mut Vec<(String, String)>) -> io::Result<()> {
    let text = match read(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut section = String::new();
    for line in text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with(['#', ';']))
    {
        if let Some(header) = line.strip_prefix('[') {
            section = section_name(header)?;
            continue;
        }
        let (key, value) = line.split_once('=').unwrap_or((line, ""));
        let key = key.trim().to_ascii_lowercase();
        if matches!(
            key.as_str(),
            "pushremote"
                | "remote"
                | "merge"
                | "pushdefault"
                | "mirror"
                | "push"
                | "default"
                | "worktreeconfig"
        ) {
            let value = config_value(value)?;
            entries.push((format!("{section}.{key}"), value.to_owned()));
        }
    }
    Ok(())
}

fn section_name(header: &str) -> io::Result<String> {
    let content = header.split_once(']').ok_or_else(invalid)?.0.trim();
    let (kind, name) = content
        .split_once(char::is_whitespace)
        .unwrap_or((content, ""));
    let kind = kind.to_ascii_lowercase();
    if kind.starts_with("include") || content.contains('\\') {
        return Err(invalid());
    }
    if name.is_empty() {
        return Ok(kind);
    }
    let name = name
        .trim()
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .ok_or_else(invalid)?;
    Ok(format!("{kind}.{name}"))
}

fn config_value(value: &str) -> io::Result<&str> {
    let value = value.trim();
    if let Some(quoted) = value.strip_prefix('"') {
        return quoted
            .split_once('"')
            .filter(|(value, _)| !value.contains('\\'))
            .map(|(value, _)| value)
            .ok_or_else(invalid);
    }
    let value = value.split(['#', ';']).next().unwrap_or_default().trim();
    if value.contains('\\') {
        return Err(invalid());
    }
    Ok(value)
}

fn read(path: &Path) -> io::Result<String> {
    String::from_utf8(crate::guard::read_bounded(path)?).map_err(io::Error::other)
}

fn invalid() -> io::Error {
    io::Error::other("unsupported Git push metadata")
}
