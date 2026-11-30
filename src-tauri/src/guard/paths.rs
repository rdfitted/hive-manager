//! Requested and resolved path views used by the same policy predicates.

use super::{invalid, SeatState};
use std::io;
use std::path::{Component, Path, PathBuf};

pub(super) struct Target {
    requested: PathBuf,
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
        let requested = lexical(&candidate)?;
        let resolved = resolve_existing_ancestor(&candidate).ok();
        Ok(Self {
            requested,
            resolved,
        })
    }

    pub fn either(&self, predicate: impl Fn(&Path) -> bool) -> bool {
        predicate(&self.requested) || self.resolved.as_deref().is_some_and(predicate)
    }

    pub fn inside(&self, root: Option<&Path>) -> bool {
        root.is_some_and(|root| {
            within(&self.requested, root)
                && self
                    .resolved
                    .as_deref()
                    .is_some_and(|path| within(path, root))
        })
    }

    pub fn requested_inside(&self, root: Option<&Path>) -> bool {
        root.is_some_and(|root| within(&self.requested, root))
    }

    pub fn requested(&self) -> &Path {
        &self.requested
    }

    pub fn is_resolved(&self) -> bool {
        self.resolved.is_some()
    }

    pub fn resolved(&self) -> Option<&Path> {
        self.resolved.as_deref()
    }

    /// Keep a name for denial rules even when Windows rejects its spelling.
    /// The fallback cannot establish containment or authorize an operation.
    pub fn rejected(raw: &str, cwd: &Path, seat: &SeatState) -> Self {
        let spelling = denial_spelling(raw);
        let spelling = expand(&spelling, seat).unwrap_or_else(|_| PathBuf::from(spelling));
        let candidate = cwd.join(spelling);
        Self {
            requested: lexical(&candidate).unwrap_or(candidate),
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

fn resolve_existing_ancestor(path: &Path) -> io::Result<PathBuf> {
    let mut pending = Vec::new();
    let mut ancestor = path;
    loop {
        match std::fs::canonicalize(ancestor) {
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
    let root = components(root);
    if root.is_empty() {
        return false;
    }
    components(path).starts_with(&root)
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
        Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
    )
}
