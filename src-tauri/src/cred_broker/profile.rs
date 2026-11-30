use super::{Failure, Result};
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

const MAX_FILE: u64 = 128 * 1024;
const MAX_SECRET: usize = 4096;
pub(super) const PROFILE_FILE: &str = "credential-profiles.toml";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Tier {
    Read,
    WriteNonprod,
    ProdWrite,
}

impl Tier {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::WriteNonprod => "write_nonprod",
            Self::ProdWrite => "prod_write",
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Source {
    AppEnv { name: String },
    RepoEnvFile { path: PathBuf, key: String },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    pub(super) tier: Tier,
    pub(super) child_env: String,
    pub(super) source: Source,
    commands: Vec<CommandPattern>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CommandPattern {
    executable: PathBuf,
    argv: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profiles {
    version: u32,
    pub(super) profiles: std::collections::BTreeMap<String, Profile>,
}

impl Profiles {
    pub(super) fn read(path: &Path) -> Result<Self> {
        let raw = match File::open(path) {
            Ok(file) => read_text(file).map_err(|_| Failure::ProfileInvalid)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(Failure::ProfileMissing)
            }
            Err(_) => return Err(Failure::ProfileInvalid),
        };
        let parsed: Self = toml::from_str(&raw).map_err(|_| Failure::ProfileInvalid)?;
        if parsed.version != 1 {
            return Err(Failure::ProfileInvalid);
        }
        for (name, profile) in &parsed.profiles {
            if !valid_label(name) || !profile.valid() {
                return Err(Failure::ProfileInvalid);
            }
        }
        Ok(parsed)
    }
}

impl Profile {
    fn valid(&self) -> bool {
        valid_env_name(&self.child_env)
            && !super::child::reserved_env(&self.child_env)
            && self.source.valid()
            && !self.commands.is_empty()
            && self.commands.iter().all(CommandPattern::valid)
    }

    pub(super) fn match_command(
        &self,
        executable: &OsStr,
        args: &[OsString],
    ) -> Result<(PathBuf, usize)> {
        let executable = Path::new(executable);
        if !valid_native_path(executable) {
            return Err(Failure::CommandDenied);
        }
        let actual = fs::canonicalize(executable).map_err(|_| Failure::CommandDenied)?;
        if !valid_native_path(&actual) || !actual.is_file() {
            return Err(Failure::CommandDenied);
        }
        let matched = self.commands.iter().position(|pattern| {
            pattern
                .argv
                .iter()
                .map(OsStr::new)
                .eq(args.iter().map(OsString::as_os_str))
                && fs::canonicalize(&pattern.executable).is_ok_and(|expected| expected == actual)
        });
        matched
            .map(|index| (actual, index + 1))
            .ok_or(Failure::CommandDenied)
    }
}

impl CommandPattern {
    fn valid(&self) -> bool {
        valid_native_path(&self.executable)
            && self.argv.len() <= 128
            && self
                .argv
                .iter()
                .all(|arg| arg.len() <= 8192 && !arg.contains('\0'))
    }
}

impl Source {
    fn valid(&self) -> bool {
        match self {
            Self::AppEnv { name } => valid_env_name(name) && !super::child::reserved_env(name),
            Self::RepoEnvFile { path, key } => relative_file(path) && valid_env_name(key),
        }
    }

    pub(super) fn resolve(&self, root: &Path, in_app: bool) -> Result<String> {
        let value = match self {
            Self::AppEnv { name } if in_app => {
                std::env::var(name).map_err(|_| Failure::SecretUnavailable)?
            }
            Self::AppEnv { .. } => return Err(Failure::AppUnavailable),
            Self::RepoEnvFile { path, key } => read_repo_secret(root, path, key)?,
        };
        if value.is_empty() || value.len() > MAX_SECRET || value.contains('\0') {
            return Err(Failure::SecretUnavailable);
        }
        Ok(value)
    }
}

fn read_repo_secret(root: &Path, path: &Path, key: &str) -> Result<String> {
    let secrets =
        fs::canonicalize(root.join(".secrets")).map_err(|_| Failure::SecretUnavailable)?;
    if secrets.parent() != Some(root)
        || !secrets
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(".secrets"))
    {
        return Err(Failure::SecretUnavailable);
    }
    let file = fs::canonicalize(secrets.join(path)).map_err(|_| Failure::SecretUnavailable)?;
    if !file.starts_with(&secrets) || !file.is_file() {
        return Err(Failure::SecretUnavailable);
    }
    let opened = File::open(&file).map_err(|_| Failure::SecretUnavailable)?;
    if !opened.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(Failure::SecretUnavailable);
    }
    #[cfg(windows)]
    if opened_path(&opened).as_deref() != Some(file.as_path()) {
        return Err(Failure::SecretUnavailable);
    }
    let text = read_text(opened).map_err(|_| Failure::SecretUnavailable)?;
    let mut matches = text.lines().filter_map(|line| {
        let (name, value) = line.trim().split_once('=')?;
        (name.trim() == key).then_some(value.trim())
    });
    let value = matches.next().ok_or(Failure::SecretUnavailable)?;
    if matches.next().is_some() {
        return Err(Failure::SecretUnavailable);
    }
    let value = match value.as_bytes().first() {
        Some(b'\'' | b'"') => value
            .strip_prefix(&value[..1])
            .and_then(|rest| rest.strip_suffix(&value[..1]))
            .ok_or(Failure::SecretUnavailable)?,
        _ => value,
    };
    Ok(value.to_owned())
}

#[cfg(windows)]
pub(super) fn opened_path(file: &File) -> Option<PathBuf> {
    use std::ffi::c_void;
    use std::os::windows::{ffi::OsStringExt as _, io::AsRawHandle as _};
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFinalPathNameByHandleW(
            file: *mut c_void,
            path: *mut u16,
            length: u32,
            flags: u32,
        ) -> u32;
    }
    let mut raw = vec![0u16; 32_768];
    // The open file owns a live handle and raw is the writable UTF-16 destination.
    let used = unsafe {
        GetFinalPathNameByHandleW(file.as_raw_handle(), raw.as_mut_ptr(), raw.len() as u32, 0)
    } as usize;
    (used > 0 && used < raw.len()).then(|| PathBuf::from(OsString::from_wide(&raw[..used])))
}

pub(super) fn read_text(file: File) -> std::io::Result<String> {
    let mut text = String::new();
    file.take(MAX_FILE + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_FILE {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok(text)
}

pub(super) fn valid_label(value: &str) -> bool {
    matches!(value.len(), 1..=64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn valid_env_name(value: &str) -> bool {
    valid_label(value) && !value.contains('-') && !value.as_bytes()[0].is_ascii_digit()
}

fn relative_file(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.components().all(|part| match part {
            Component::Normal(name) => name
                .to_str()
                .is_some_and(|name| !name.contains([':', '\0'])),
            _ => false,
        })
}

fn valid_native_path(path: &Path) -> bool {
    path.is_absolute()
        && path.components().all(|part| match part {
            Component::Normal(name) => name
                .to_str()
                .is_some_and(|name| !name.contains([':', '\0'])),
            Component::ParentDir | Component::CurDir => false,
            _ => true,
        })
        && (!cfg!(windows)
            || path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe")))
}
