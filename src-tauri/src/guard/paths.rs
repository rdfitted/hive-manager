//! Requested and resolved path views used by the same policy predicates.

use super::{invalid, SeatState};
use std::io;
use std::path::{Component, Path, PathBuf};

pub(super) struct Target {
    raw: String,
    spelling: PathBuf,
    requested: Option<PathBuf>,
    resolved: Option<PathBuf>,
}

impl Target {
    pub fn new(raw: &str, cwd: &Path, seat: &SeatState) -> io::Result<Self> {
        let expanded = expand(raw, seat)?;
        let candidate = if expanded.is_absolute() {
            expanded
        } else if expanded.has_root()
            || matches!(expanded.components().next(), Some(Component::Prefix(_)))
        {
            return Err(invalid("drive-relative guard target"));
        } else {
            cwd.join(expanded)
        };
        let spelling = lexical(&candidate)?;
        let requested = requested_spelling(&spelling, seat).ok();
        let resolved = physical_path(&candidate).ok();
        Ok(Self {
            raw: raw.to_owned(),
            spelling,
            requested,
            resolved,
        })
    }

    pub fn raw(&self) -> &str {
        &self.raw
    }

    pub fn either(&self, predicate: impl Fn(&Path) -> bool) -> bool {
        predicate(&self.spelling)
            || self
                .requested
                .as_deref()
                .filter(|path| *path != self.spelling)
                .is_some_and(&predicate)
            || self.resolved.as_deref().is_some_and(predicate)
    }

    pub fn inside(&self, root: Option<&Path>) -> bool {
        self.requested_inside(root)
            && root.is_some_and(|root| self.resolved().is_some_and(|path| within(path, root)))
    }

    pub fn requested_inside(&self, root: Option<&Path>) -> bool {
        root.is_some_and(|root| {
            self.requested
                .as_deref()
                .is_some_and(|path| within(path, root))
        })
    }

    pub fn requested(&self) -> &Path {
        self.requested.as_deref().unwrap_or(&self.spelling)
    }

    pub fn has_resolved_target(&self) -> bool {
        self.resolved.is_some()
    }

    pub fn is_resolved(&self) -> bool {
        self.requested.is_some() && self.has_resolved_target()
    }

    pub fn resolved(&self) -> Option<&Path> {
        self.requested.as_ref()?;
        self.resolved.as_deref()
    }

    /// Keep a name for denial rules even when Windows rejects its spelling.
    /// The fallback cannot establish containment or authorize an operation.
    pub fn rejected(raw: &str, cwd: &Path, seat: &SeatState) -> Self {
        let spelling = denial_spelling(raw);
        let spelling = expand(&spelling, seat).unwrap_or_else(|_| PathBuf::from(spelling));
        let candidate = cwd.join(spelling);
        let spelling = lexical(&candidate).unwrap_or(candidate);
        Self {
            raw: raw.to_owned(),
            requested: requested_spelling(&spelling, seat).ok(),
            spelling,
            resolved: None,
        }
    }
}

fn denial_spelling(raw: &str) -> String {
    let normalized = raw.replace('\\', "/");
    let stripped = normalized
        .strip_prefix("//?/")
        .or_else(|| normalized.strip_prefix("//./"));
    let restored = match stripped {
        Some(path)
            if path
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("UNC/")) =>
        {
            format!("//{}", &path[4..])
        }
        Some(path) => path.to_owned(),
        None => normalized,
    };
    restored
        .split('/')
        .enumerate()
        .map(|(index, part)| {
            let folded = part.to_ascii_lowercase();
            if matches!(part, "." | "..")
                || index == 0 && part.len() == 2 && part.ends_with(':')
                || folded.starts_with("$env:")
                || folded.starts_with("${env:")
            {
                part
            } else {
                part.split(':')
                    .next()
                    .unwrap_or_default()
                    .trim_end_matches(['.', ' '])
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn expand(raw: &str, seat: &SeatState) -> io::Result<PathBuf> {
    let normalized = if cfg!(windows) {
        raw.replace('/', "\\")
    } else {
        raw.replace('\\', "/")
    };
    let separator = std::path::MAIN_SEPARATOR;
    let mut parts = normalized.splitn(2, separator);
    let first = parts.next().unwrap_or_default();
    let first_lower = first.to_ascii_lowercase();
    let variable = first_lower.trim_matches(|ch| matches!(ch, '%' | '$' | '{' | '}'));
    let variable = variable.strip_prefix("env:").unwrap_or(variable);
    let known_root = match (first, variable) {
        ("~", _) => Some(seat.home.as_ref()),
        (_, "home" | "userprofile") if first.starts_with(['%', '$']) => Some(seat.home.as_ref()),
        (_, "appdata") if first.starts_with(['%', '$']) => Some(seat.app_data.as_ref()),
        (_, "localappdata") if first.starts_with(['%', '$']) => Some(seat.local_app_data.as_ref()),
        (_, "codex_home") if first.starts_with(['%', '$']) => Some(seat.codex_home.as_ref()),
        (_, "claude_config_dir") if first.starts_with(['%', '$']) => {
            Some(seat.claude_config_dir.as_ref())
        }
        (_, "gh_config_dir") if first.starts_with(['%', '$']) => Some(seat.gh_config_dir.as_ref()),
        _ => None,
    };
    if let Some(root) = known_root {
        let root = root.ok_or_else(|| invalid("guard path environment is unknown"))?;
        let suffix = parts.next().unwrap_or_default();
        validate_raw(suffix)?;
        return Ok(root.join(suffix));
    }
    validate_raw(&normalized)?;
    Ok(normalized.into())
}

fn validate_raw(value: &str) -> io::Result<()> {
    if value.contains(['\0', '\n', '\r', '$', '%', '*', '?']) {
        let verbatim = cfg!(windows)
            && value.starts_with("\\\\?\\")
            && !value[4..].contains(['\0', '\n', '\r', '$', '%', '*', '?']);
        if !verbatim {
            return Err(invalid("ambiguous guard path"));
        }
    }
    Ok(())
}

/// Inferred shell operands that look like formats, expressions, or globs
/// still reach the lexical denial rules without requiring a resolved path.
pub(super) fn shell_reference_only(word: &str) -> bool {
    validate_raw(word).is_err() && !known_root_spelling(word)
}

fn known_root_spelling(word: &str) -> bool {
    if word.starts_with(['/']) || word.starts_with("\\\\") {
        return true;
    }
    if let [drive, b':', ..] = word.as_bytes() {
        if drive.is_ascii_alphabetic() {
            return true;
        }
    }
    let Some((prefix, _)) = word.split_once(['/', '\\']) else {
        return false;
    };
    prefix == "~" || environment_root_spelling(prefix)
}

fn environment_root_spelling(prefix: &str) -> bool {
    let prefix = prefix.to_ascii_lowercase();
    if let Some(variable) = prefix
        .strip_prefix('%')
        .and_then(|name| name.strip_suffix('%'))
    {
        return !variable.is_empty();
    }
    let Some(variable) = prefix.strip_prefix('$') else {
        return false;
    };
    let variable = variable
        .strip_prefix('{')
        .and_then(|name| name.strip_suffix('}'))
        .unwrap_or(variable);
    let variable = variable.strip_prefix("env:").unwrap_or(variable);
    !variable.is_empty()
        && variable
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn lexical(path: &Path) -> io::Result<PathBuf> {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !result.pop() {
                    return Err(invalid("path escapes its root"));
                }
            }
            Component::Normal(value) => {
                let value = value
                    .to_str()
                    .ok_or_else(|| invalid("non-Unicode guard path"))?;
                if cfg!(windows)
                    && (reserved_component(value)
                        || value.ends_with(['.', ' '])
                        || value.contains(':'))
                {
                    return Err(invalid("ambiguous Windows path component"));
                }
                result.push(component);
            }
            Component::Prefix(prefix)
                if cfg!(windows)
                    && matches!(
                        prefix.kind(),
                        std::path::Prefix::DeviceNS(_) | std::path::Prefix::Verbatim(_)
                    ) =>
            {
                return Err(invalid("unsupported device path"))
            }
            _ => result.push(component),
        }
    }
    Ok(result)
}

pub(super) fn requested_spelling(path: &Path, seat: &SeatState) -> io::Result<PathBuf> {
    let path = long_spelling(path)?;
    // The application selected this route when it provisioned the worktree.
    // The physical target is still resolved independently for authorization.
    if let (Some(spelling), Some(worktree)) = (&seat.worktree_spelling, &seat.worktree) {
        if let Ok(relative) = path.strip_prefix(spelling) {
            return Ok(worktree.join(relative));
        }
    }
    Ok(path)
}

pub(super) fn long_spelling(path: &Path) -> io::Result<PathBuf> {
    let path = lexical(path)?;
    #[cfg(windows)]
    let path = resolve_ancestor(&path, windows::long_path)?;
    #[cfg(target_os = "macos")]
    let path = macos_system_spelling(path);
    Ok(path)
}

#[cfg(target_os = "macos")]
fn macos_system_spelling(path: PathBuf) -> PathBuf {
    // Support the system routes used by macOS TEMP, including older seat state
    // that predates the recorded worktree spelling.
    for (system, physical) in [("/var", "/private/var"), ("/tmp", "/private/tmp")] {
        let Ok(suffix) = path.strip_prefix(system) else {
            continue;
        };
        if std::fs::read_link(system)
            .is_ok_and(|target| Path::new("/").join(target) == Path::new(physical))
        {
            return Path::new(physical).join(suffix);
        }
    }
    path
}

fn physical_path(path: &Path) -> io::Result<PathBuf> {
    resolve_ancestor(path, |path| std::fs::canonicalize(path))
}

fn resolve_ancestor(
    path: &Path,
    resolve: impl Fn(&Path) -> io::Result<PathBuf>,
) -> io::Result<PathBuf> {
    let mut pending = Vec::new();
    let mut ancestor = path;
    loop {
        match resolve(ancestor) {
            Ok(mut resolved) => {
                for part in pending.iter().rev() {
                    resolved.push(part);
                }
                return lexical(&resolved);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(ancestor) {
                    Ok(_) => return Err(invalid("guard path has a dangling or unresolved target")),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
                let leaf = ancestor.file_name().ok_or(error)?;
                pending.push(leaf);
                ancestor = ancestor
                    .parent()
                    .ok_or_else(|| invalid("no existing guard path ancestor"))?;
            }
            Err(error) => return Err(error),
        }
    }
}

pub(super) fn within(path: &Path, root: &Path) -> bool {
    compare_paths(path, root, |path, root| path.starts_with(root))
}

pub(super) fn within_protected(path: &Path, root: &Path) -> bool {
    within(path, root) || matches_physical_root(root, |root| within(path, root))
}

pub(super) fn same_protected_path(path: &Path, expected: &Path) -> bool {
    let equal = |expected: &Path| compare_paths(path, expected, |path, expected| path == expected);
    equal(expected) || matches_physical_root(expected, equal)
}

#[cfg(unix)]
fn matches_physical_root(root: &Path, matches: impl FnOnce(&Path) -> bool) -> bool {
    physical_path(root).is_ok_and(|physical| matches(&physical))
}

#[cfg(not(unix))]
fn matches_physical_root(_root: &Path, _matches: impl FnOnce(&Path) -> bool) -> bool {
    false
}

fn compare_paths(path: &Path, root: &Path, compare: impl Fn(&[String], &[String]) -> bool) -> bool {
    let path_key = components(path);
    let root_key = components(root);
    if compare(&path_key, &root_key) {
        return true;
    }
    #[cfg(windows)]
    {
        // Drive letters and UNC servers do not participate in 8.3 expansion.
        if path_key.get(..2) != root_key.get(..2) {
            return false;
        }
        if let (Ok(path), Ok(root)) = (long_spelling(path), long_spelling(root)) {
            return compare(&components(&path), &components(&root));
        }
    }
    false
}

pub(super) fn components(path: &Path) -> Vec<String> {
    let display = path.to_string_lossy().replace('\\', "/");
    let display = if let Some(physical) = display.strip_prefix("//?/") {
        if physical
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("UNC/"))
        {
            format!("//{}", &physical[4..])
        } else {
            physical.to_owned()
        }
    } else {
        display
    };
    let prefix = if display.starts_with("//") {
        "//"
    } else if display.starts_with('/') {
        "/"
    } else {
        ""
    };
    std::iter::once(prefix.into())
        .chain(
            display
                .split('/')
                .filter(|part| !part.is_empty())
                .map(|part| {
                    if cfg!(windows) {
                        part.to_lowercase()
                    } else {
                        part.to_owned()
                    }
                }),
        )
        .collect()
}

pub(super) fn reserved_component(value: &str) -> bool {
    let stem = value
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "CONIN$" | "CONOUT$" | "PRN" | "AUX" | "NUL"
    ) || matches!(
        stem.strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT")),
        Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "Ã‚Â¹" | "Ã‚Â²" | "Ã‚Â³")
    )
}

#[cfg(windows)]
#[path = "windows_paths.rs"]
mod windows;

#[cfg(all(test, windows))]
pub(super) use windows::short_path;
