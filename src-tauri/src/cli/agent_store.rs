//! Per-agent CLI state isolation (#207).
//!
//! Codex keeps its SQLite state — `state_5.sqlite`, `logs_2.sqlite`, `goals_1.sqlite`,
//! `memories_1.sqlite`, `queue_1.sqlite` — in one directory shared by every process that
//! inherits the operator's environment. Workers spawned together therefore race the same
//! lock, and once that store is large enough the losers die during startup with
//! `failed to initialize state runtime ... (code: 5) database is locked`.
//!
//! `sqlite_home` relocates only that store. Credentials (`auth.json`) and configuration
//! (`config.toml`) deliberately stay in the single shared `CODEX_HOME`. Giving each worker
//! a whole private home instead would copy OAuth tokens into per-session directories and
//! let N copies refresh — and rotate — the same refresh token against each other. Verified
//! against codex-cli 0.147.0: with `sqlite_home` set, every `*.sqlite` lands in the
//! override directory and the shared home stays DB-free.

use std::path::{Path, PathBuf};

/// Root directory for Hive Manager's heavy temporary state (`cli-state` SQLite stores).
///
/// Honors absolute `HIVE_MANAGER_TEMP_DIR`, then absolute `AGENT_SCRATCH_DIR/hive-manager`,
/// falling back to `<system-temp>/hive-manager`. Relative overrides are ignored so child
/// processes with a different working directory never resolve to the wrong path. Isolated
/// fixture instances always stay inside their own re-rooted `std::env::temp_dir()`.
pub fn hive_temp_root() -> PathBuf {
    hive_temp_root_with(
        crate::instance::is_isolated(),
        |key| std::env::var_os(key),
        std::env::temp_dir(),
    )
}

fn hive_temp_root_with<F>(isolated: bool, mut env_lookup: F, fallback_temp: PathBuf) -> PathBuf
where
    F: FnMut(&str) -> Option<std::ffi::OsString>,
{
    if !isolated {
        if let Some(dir) = env_lookup("HIVE_MANAGER_TEMP_DIR").filter(|v| !v.is_empty()) {
            let path = PathBuf::from(dir);
            if path.is_absolute() {
                return path;
            }
            tracing::warn!(
                path = %path.display(),
                "ignoring relative HIVE_MANAGER_TEMP_DIR override; falling back to next candidate"
            );
        }
        if let Some(scratch) = env_lookup("AGENT_SCRATCH_DIR").filter(|v| !v.is_empty()) {
            let path = PathBuf::from(scratch);
            if path.is_absolute() {
                return path.join("hive-manager");
            }
            tracing::warn!(
                path = %path.display(),
                "ignoring relative AGENT_SCRATCH_DIR override; falling back to system temp"
            );
        }
    }
    fallback_temp.join("hive-manager")
}

/// Root directory holding every per-agent CLI state store.
///
/// Follows the same temp-dir convention the Windows batch writer already uses. These
/// stores are regenerable caches, and keeping worker traffic out of the operator's real
/// `~/.codex` is what stops that store from growing without bound.
pub fn store_root() -> PathBuf {
    hive_temp_root().join("cli-state")
}

/// Restrict the store root to the current user on platforms with a shared, world-writable
/// temp directory. On Windows, `%TEMP%` is already per-user; on Unix, `/tmp` is shared and
/// the per-agent paths are predictable, so without this another local user could pre-own
/// them. Best-effort: isolation still works if the chmod fails, it is just less private.
#[cfg(unix)]
fn restrict_to_current_user(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

#[cfg(windows)]
fn current_user_sid_string() -> std::io::Result<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        GetSidIdentifierAuthority, GetSidSubAuthority, GetSidSubAuthorityCount,
        GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo-handle; OpenProcessToken initializes `token`.
    let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if opened == 0 {
        return Err(std::io::Error::last_os_error());
    }

    struct TokenGuard(HANDLE);
    impl Drop for TokenGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is an owned token handle returned by OpenProcessToken.
                unsafe { CloseHandle(self.0) };
            }
        }
    }
    let _guard = TokenGuard(token);

    let mut needed: u32 = 0;
    // SAFETY: Querying required buffer size for TokenUser.
    unsafe {
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        return Err(std::io::Error::last_os_error());
    }

    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` has size `needed` as reported by GetTokenInformation.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }

    // SAFETY: GetTokenInformation(TokenUser) populates a valid TOKEN_USER header + SID in `buf`.
    let sid = unsafe { (*(buf.as_ptr().cast::<TOKEN_USER>())).User.Sid };
    if sid.is_null() {
        return Err(std::io::Error::other("TokenUser returned null SID"));
    }

    // SAFETY: `sid` is a valid Windows SID owned by `buf`.
    let (authority, sub_count, subs) = unsafe {
        let auth_ptr = GetSidIdentifierAuthority(sid);
        let count_ptr = GetSidSubAuthorityCount(sid);
        if auth_ptr.is_null() || count_ptr.is_null() {
            return Err(std::io::Error::other("invalid Windows SID"));
        }
        let v = (*auth_ptr).Value;
        let auth: u64 = ((v[0] as u64) << 40)
            | ((v[1] as u64) << 32)
            | ((v[2] as u64) << 24)
            | ((v[3] as u64) << 16)
            | ((v[4] as u64) << 8)
            | (v[5] as u64);
        let count = *count_ptr as u32;
        let mut sub_vals = Vec::with_capacity(count as usize);
        for idx in 0..count {
            let sub_ptr = GetSidSubAuthority(sid, idx);
            if sub_ptr.is_null() {
                return Err(std::io::Error::other("invalid Windows SID sub-authority"));
            }
            sub_vals.push(*sub_ptr);
        }
        (auth, count, sub_vals)
    };

    let mut sid_str = format!("S-1-{authority}");
    for idx in 0..sub_count as usize {
        sid_str.push('-');
        sid_str.push_str(&subs[idx].to_string());
    }
    Ok(sid_str)
}

#[cfg(windows)]
fn restrict_to_current_user(dir: &Path) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let sid = current_user_sid_string()?;
    let icacls = std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join("System32").join("icacls.exe"))
        .unwrap_or_else(|| PathBuf::from("icacls.exe"));

    let status = Command::new(&icacls)
        .arg(dir)
        .arg("/inheritance:r")
        .arg("/grant:r")
        .arg(format!("*{sid}:(OI)(CI)F"))
        .arg("*S-1-5-18:(OI)(CI)F")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()?;

    if !status.success() {
        return Err(std::io::Error::other(format!(
            "icacls failed with status {status} while restricting {}",
            dir.display()
        )));
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn restrict_to_current_user(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Create the per-agent store directory, enforcing current-user-only permissions on the
/// store root and per-agent directory (required on Windows when relocated off `%TEMP%`).
pub fn ensure_store_dir(store_dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(store_dir)?;
    if let Some(root) = store_dir.parent() {
        restrict_to_current_user(root)?;
    }
    restrict_to_current_user(store_dir)?;
    Ok(())
}

/// State-store directory for a single agent.
pub fn store_dir_for(agent_id: &str) -> PathBuf {
    store_root().join(sanitize_component(agent_id))
}

/// Flags that point `command` at its own state store.
///
/// Returns empty for every CLI that has no shared-store problem, so non-codex agents keep
/// their argv byte-for-byte identical.
pub fn isolation_args(command: &str, store_dir: &Path) -> Vec<String> {
    if !is_codex(command) {
        return Vec::new();
    }

    // Two argv entries rather than one pre-joined string: the Windows batch writer quotes
    // any single arg containing a space, which is what lets a store path under
    // `D:\Code Projects\...` survive. Passing `-c sqlite_home=<path>` unquoted splits at
    // the space and silently consumes the positional prompt slot.
    vec![
        "-c".to_string(),
        format!("sqlite_home={}", store_dir.display()),
    ]
}

/// Whether `command` is a CLI with a shared-store contention problem — i.e. codex,
/// tolerating a full path or an `.exe` suffix. Callers use this both to inject the
/// isolation flags and to stagger spawns.
pub fn has_contended_store(command: &str) -> bool {
    is_codex(command)
}

/// Whether `command` names the codex CLI, tolerating a full path or an `.exe` suffix.
fn is_codex(command: &str) -> bool {
    Path::new(command)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("codex"))
}

/// How long an untouched per-agent store survives before the startup janitor removes it.
const STALE_STORE_RETENTION: std::time::Duration =
    std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// Dedicated subdirectory inside the current user's private `%TEMP%` for tiny executable
/// Windows agent batch launchers (`agent-<uuid>.bat` / `hive_agent_<uuid>.bat`).
///
/// Keeping launchers in the user's private temp directory avoids inheriting looser ACLs
/// from a shared scratch volume while still letting startup cleanup sweep expired files.
pub fn batch_launcher_root() -> PathBuf {
    std::env::temp_dir()
        .join("hive-manager")
        .join("batch-launchers")
}

/// Whether `name` matches one of Hive Manager's exact UUID-based Windows batch launchers.
#[cfg(any(windows, test))]
fn is_generated_batch_launcher(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".bat") else {
        return false;
    };
    let Some(raw_uuid) = stem
        .strip_prefix("agent-")
        .or_else(|| stem.strip_prefix("hive_agent_"))
    else {
        return false;
    };
    uuid::Uuid::parse_str(raw_uuid).is_ok()
}

/// Whether `name` matches legacy `local_pty` Windows batch launchers (`hive_agent_<uuid>.bat`)
/// that were previously written directly inside `%TEMP%`.
#[cfg(any(windows, test))]
fn is_legacy_local_pty_batch_launcher(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".bat") else {
        return false;
    };
    let Some(raw_uuid) = stem.strip_prefix("hive_agent_") else {
        return false;
    };
    uuid::Uuid::parse_str(raw_uuid).is_ok()
}

/// Best-effort removal of per-agent stores that have not been touched within the
/// retention window (#207 fix 6, for the stores this app creates).
///
/// These are regenerable caches keyed by agent id; a finished session never touches its
/// stores again, so anything old is garbage. Without this the fix for unbounded growth of
/// `~/.codex` would just relocate the growth here. Every failure is skipped silently — a
/// janitor must never take the app down.
pub fn cleanup_stale_stores() {
    if crate::instance::is_isolated() {
        return;
    }
    let now = std::time::SystemTime::now();
    let current_root = store_root();
    let legacy_root = std::env::temp_dir().join("hive-manager").join("cli-state");
    cleanup_stale_cli_stores_in(&current_root, now);
    if legacy_root != current_root {
        cleanup_stale_cli_stores_in(&legacy_root, now);
    }
    #[cfg(windows)]
    {
        cleanup_stale_batch_wrappers_in(
            &[
                batch_launcher_root(),
                std::env::temp_dir().join("hive-manager"),
            ],
            now,
            is_generated_batch_launcher,
        );
        cleanup_stale_batch_wrappers_in(
            &[std::env::temp_dir()],
            now,
            is_legacy_local_pty_batch_launcher,
        );
    }
}

fn cleanup_stale_cli_stores_in(root: &Path, now: std::time::SystemTime) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };

    let mut removed = 0usize;
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        // Age by the newest timestamp of the directory AND everything inside it: a
        // directory's own mtime does not move when SQLite writes into an existing file,
        // so judging the directory alone could reap a store that is still in active use
        // (e.g. by a long-lived process from a prior session).
        let newest = std::fs::read_dir(entry.path())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|child| child.metadata().ok()?.modified().ok())
            .chain(metadata.modified().ok())
            .max();
        let expired = newest
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > STALE_STORE_RETENTION);
        if expired && std::fs::remove_dir_all(entry.path()).is_ok() {
            removed += 1;
        }
    }

    if removed > 0 {
        tracing::info!(
            removed,
            root = %root.display(),
            "removed stale per-agent CLI state stores"
        );
    }
}

#[cfg(any(windows, test))]
fn cleanup_stale_batch_wrappers_in(
    dirs: &[PathBuf],
    now: std::time::SystemTime,
    matcher: fn(&str) -> bool,
) {
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut removed_bats = 0usize;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !matcher(name_str) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let expired = meta
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > STALE_STORE_RETENTION);
            if expired && std::fs::remove_file(entry.path()).is_ok() {
                removed_bats += 1;
            }
        }
        if removed_bats > 0 {
            tracing::info!(
                removed_bats,
                root = %dir.display(),
                "removed stale agent batch wrappers"
            );
        }
    }
}

/// Agent ids are `{session-uuid}-worker-{n}` today, but they reach the filesystem here, so
/// anything outside a conservative allowlist collapses to `_`.
fn sanitize_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();

    if cleaned.is_empty() {
        "agent".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_gets_a_private_sqlite_home() {
        let args = isolation_args("codex", Path::new("/tmp/store"));
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], "-c");
        assert!(args[1].starts_with("sqlite_home="));
        assert!(args[1].contains("store"));
    }

    #[test]
    fn the_store_path_stays_one_argv_entry_so_spaces_survive_quoting() {
        // Regression guard for the failure that makes codex exit 2 with
        // "unexpected argument": if the path were pre-joined onto `-c`, or split here,
        // a store under `D:\Code Projects\...` would break the positional prompt.
        let args = isolation_args("codex", Path::new(r"D:\Code Projects\hive\store"));
        assert_eq!(args.len(), 2);
        assert!(args[1].contains("Code Projects"));
    }

    #[test]
    fn non_codex_clis_are_left_untouched() {
        for cli in ["claude", "cursor"] {
            assert!(
                isolation_args(cli, Path::new("/tmp/store")).is_empty(),
                "{cli} should not be given codex flags"
            );
        }
    }

    #[test]
    fn codex_is_detected_through_a_path_or_exe_suffix() {
        let store = Path::new("/tmp/store");
        assert!(!isolation_args("codex.exe", store).is_empty());
        assert!(!isolation_args("CODEX", store).is_empty());
        assert!(!isolation_args("/opt/homebrew/bin/codex", store).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn codex_is_detected_through_a_windows_path() {
        // Backslashes are path separators only on Windows.
        let store = Path::new("/tmp/store");
        assert!(!isolation_args(r"C:\npm\bin\codex.exe", store).is_empty());
    }

    #[test]
    fn each_agent_id_maps_to_its_own_directory() {
        let a = store_dir_for("sess-worker-1");
        let b = store_dir_for("sess-worker-2");
        assert_ne!(a, b);
        assert!(a.starts_with(store_root()));
    }

    #[test]
    fn path_separators_in_an_agent_id_cannot_escape_the_store_root() {
        let escaped = store_dir_for("../../etc/passwd");
        assert!(escaped.starts_with(store_root()));
        assert_eq!(escaped.components().count(), store_root().components().count() + 1);
    }

    #[test]
    fn hive_temp_root_prefers_explicit_env_then_agent_scratch_then_fallback() {
        use std::ffi::OsString;
        let fallback = if cfg!(windows) {
            PathBuf::from(r"C:\sys\tmp")
        } else {
            PathBuf::from("/sys/tmp")
        };
        let custom = if cfg!(windows) {
            r"D:\custom-hive"
        } else {
            "/d/custom-hive"
        };
        let scratch = if cfg!(windows) {
            r"D:\agent-scratch"
        } else {
            "/d/agent-scratch"
        };

        let explicit = hive_temp_root_with(
            false,
            |k| match k {
                "HIVE_MANAGER_TEMP_DIR" => Some(OsString::from(custom)),
                "AGENT_SCRATCH_DIR" => Some(OsString::from(scratch)),
                _ => None,
            },
            fallback.clone(),
        );
        assert_eq!(explicit, PathBuf::from(custom));

        let from_scratch = hive_temp_root_with(
            false,
            |k| match k {
                "AGENT_SCRATCH_DIR" => Some(OsString::from(scratch)),
                _ => None,
            },
            fallback.clone(),
        );
        assert_eq!(from_scratch, PathBuf::from(scratch).join("hive-manager"));

        let default_root = hive_temp_root_with(false, |_| None, fallback.clone());
        assert_eq!(default_root, fallback.join("hive-manager"));

        // Relative overrides must be ignored so child processes with a different cwd never break.
        let relative = hive_temp_root_with(
            false,
            |k| match k {
                "HIVE_MANAGER_TEMP_DIR" => Some(OsString::from("relative/hive")),
                "AGENT_SCRATCH_DIR" => Some(OsString::from("relative/scratch")),
                _ => None,
            },
            fallback.clone(),
        );
        assert_eq!(relative, fallback.join("hive-manager"));

        // Isolated fixture instances must ignore host scratch overrides.
        let isolated = hive_temp_root_with(
            true,
            |k| match k {
                "HIVE_MANAGER_TEMP_DIR" => Some(OsString::from(custom)),
                "AGENT_SCRATCH_DIR" => Some(OsString::from(scratch)),
                _ => None,
            },
            fallback.clone(),
        );
        assert_eq!(isolated, fallback.join("hive-manager"));
    }

    #[test]
    fn batch_launcher_cleanup_matches_only_uuid_names_and_runs_without_cli_state() {
        let dir = std::env::temp_dir().join(format!("hive-bat-test-{}", uuid::Uuid::new_v4()));
        let launchers = dir.join("batch-launchers");
        std::fs::create_dir_all(&launchers).unwrap();

        let generated_a = launchers.join(format!("agent-{}.bat", uuid::Uuid::new_v4()));
        let generated_b = dir.join(format!("hive_agent_{}.bat", uuid::Uuid::new_v4()));
        let unrelated = dir.join("agent-setup.bat");
        std::fs::write(&generated_a, b"@echo a").unwrap();
        std::fs::write(&generated_b, b"@echo b").unwrap();
        std::fs::write(&unrelated, b"@echo keep").unwrap();

        // Simulate a future clock past STALE_STORE_RETENTION; cli-state does not exist.
        let future = std::time::SystemTime::now()
            + STALE_STORE_RETENTION
            + std::time::Duration::from_secs(60);
        cleanup_stale_cli_stores_in(&dir.join("cli-state"), future);
        cleanup_stale_batch_wrappers_in(
            &[launchers.clone(), dir.clone()],
            future,
            is_generated_batch_launcher,
        );

        assert!(!generated_a.exists(), "expired agent-<uuid>.bat should be removed");
        assert!(!generated_b.exists(), "expired hive_agent_<uuid>.bat should be removed");
        assert!(unrelated.exists(), "non-UUID batch file must never be deleted");

        // Legacy %TEMP% sweep removes only hive_agent_<uuid>.bat and leaves agent-<uuid>.bat untouched.
        let legacy_temp = dir.join("legacy-temp");
        std::fs::create_dir_all(&legacy_temp).unwrap();
        let legacy_hive = legacy_temp.join(format!("hive_agent_{}.bat", uuid::Uuid::new_v4()));
        let other_agent = legacy_temp.join(format!("agent-{}.bat", uuid::Uuid::new_v4()));
        std::fs::write(&legacy_hive, b"@echo legacy").unwrap();
        std::fs::write(&other_agent, b"@echo other").unwrap();
        cleanup_stale_batch_wrappers_in(
            &[legacy_temp.clone()],
            future,
            is_legacy_local_pty_batch_launcher,
        );
        assert!(!legacy_hive.exists(), "expired legacy hive_agent_<uuid>.bat should be removed");
        assert!(other_agent.exists(), "root temp sweep must not touch non-hive_agent files");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn ensure_store_dir_applies_private_windows_acl() {
        use std::os::windows::process::CommandExt;
        let root = std::env::temp_dir().join(format!("hive-acl-test-{}", uuid::Uuid::new_v4()));
        let store = root.join("cli-state").join("agent-1");
        ensure_store_dir(&store).expect("ensure_store_dir should apply private ACL");

        let out = std::process::Command::new("icacls")
            .arg(&store)
            .creation_flags(0x0800_0000)
            .output()
            .expect("icacls should inspect store");
        assert!(out.status.success());
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(!text.contains("BUILTIN\\Users"), "ACL must strip inherited Users access: {text}");
        assert!(!text.contains("Everyone"), "ACL must strip Everyone access: {text}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
