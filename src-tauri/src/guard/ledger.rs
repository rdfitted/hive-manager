//! Readable, cross-process JSONL decision stream and started-call receipts.

use super::call::{is_label_byte, LABEL_LIMIT};
use super::{invalid, redact};
use chrono::{SecondsFormat, Utc};
use fs2::FileExt;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

pub const SURFACE: &str = "hive.tool-guard.decision";
pub const LEDGER_FILE: &str = "tool-guard.jsonl";
const JUDGMENTS: &str = "judgments";
const RECEIPTS: &str = "tool-guard-started";
const LOCK_WAIT: Duration = Duration::from_millis(80);
const SECRET_ENV: &[&str] = &[
    "HIVE_AGENT_TOKEN",
    "TYPESAFE_API_KEY",
    "AI_GATEWAY_API_KEY",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
];

pub(super) fn failed_tool_label(name: &str) -> String {
    let secrets: Vec<String> = SECRET_ENV
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .filter(|value| value.len() >= 8)
        .collect();
    let secrets: Vec<&str> = secrets.iter().map(String::as_str).collect();
    sanitize_tool_label(name, &secrets)
}

pub(super) fn sanitize_tool_label(name: &str, secrets: &[&str]) -> String {
    // Inspect the original label so sanitizing or bounding it cannot obscure a secret match.
    if tool_label_contains_secret(name, secrets) {
        return "[REDACTED]".into();
    }
    let sanitized: String = name
        .bytes()
        .take(LABEL_LIMIT)
        .map(|byte| if is_label_byte(byte) { char::from(byte) } else { '?' })
        .collect();
    // Ignore substitution markers during detection too, so quotes or an invalid
    // byte inside a credential key cannot hide the key from the pattern.
    if tool_label_contains_secret(&sanitized, secrets)
        || (sanitized.contains('?')
            && tool_label_contains_secret(&sanitized.replace('?', ""), secrets))
    {
        return "[REDACTED]".into();
    }
    sanitized
}

fn tool_label_contains_secret(label: &str, secrets: &[&str]) -> bool {
    secret_label_pattern().is_match(label) || redact::redact(label, secrets) != label
}

fn secret_label_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)(?:sk-|gh[pousr]_|github_pat_|xox[baprs]-|aiza)[a-z0-9_-]{16,}",
            r#"|(?:api[_-]?key|access[_-]?token|password|authorization)["']?\s*[:=]\s*\S+"#,
            r"|bearer\s+[a-z0-9._-]{16,}",
        ))
        .expect("valid tool label secret pattern")
    })
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardDecision {
    Allow,
    Deny,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionClass {
    Routine,
    Tripwire,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionScope {
    InWorktree,
    OutsideWorktree,
    StateDir,
    Mixed,
    NoWriteTargets,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DecisionRow {
    pub surface: String,
    pub ts: String,
    pub session: String,
    pub seat: String,
    pub vendor: String,
    pub tool: String,
    pub input_summary: String,
    pub decision: GuardDecision,
    pub reason_code: String,
    pub rule_id: String,
    pub class: DecisionClass,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<DecisionScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_scope: Option<DecisionScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
}

pub fn timestamp() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

pub fn append(state_dir: &Path, row: &DecisionRow) -> io::Result<()> {
    append_until(state_dir, row, Instant::now() + LOCK_WAIT)
}

pub(super) fn append_until(
    state_dir: &Path,
    row: &DecisionRow,
    deadline: Instant,
) -> io::Result<()> {
    AdmissionLock::acquire(state_dir, deadline)?.append(row)
}

#[derive(Debug)]
pub(crate) struct AdmissionLock {
    state_dir: PathBuf,
    directory: PathBuf,
    _lock: File,
}

impl AdmissionLock {
    pub(crate) fn acquire_for_spawn(state_dir: &Path) -> io::Result<Self> {
        Self::acquire(state_dir, Instant::now() + LOCK_WAIT)
    }

    pub fn acquire(state_dir: &Path, deadline: Instant) -> io::Result<Self> {
        let directory = state_dir.join(JUDGMENTS);
        fs::create_dir_all(&directory)?;
        let lock = acquire_lock(&directory.join("tool-guard.jsonl.lock"), deadline)?;
        Ok(Self {
            state_dir: state_dir.to_owned(),
            directory,
            _lock: lock,
        })
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn append(&self, row: &DecisionRow) -> io::Result<()> {
        if row.surface != SURFACE {
            return Err(invalid("unexpected guard ledger surface"));
        }
        let mut line = serde_json::to_vec(row)?;
        if line.len() > 16 * 1024 {
            return Err(invalid("guard ledger row exceeds size limit"));
        }
        line.push(b'\n');
        let mut ledger = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.directory.join(LEDGER_FILE))?;
        ledger.write_all(&line)?;
        ledger.sync_data()
    }
}

fn acquire_lock(path: &Path, deadline: Instant) -> io::Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    while Instant::now() < deadline {
        match FileExt::try_lock_exclusive(&lock) {
            Ok(()) => return Ok(lock),
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                thread::sleep(remaining.min(Duration::from_millis(2)));
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "guard ledger lock deadline",
    ))
}

pub fn record_disabled_spawn(
    state_dir: &Path,
    session: &str,
    seat: &str,
    vendor: &str,
) -> io::Result<()> {
    append(
        state_dir,
        &DecisionRow {
            surface: SURFACE.into(),
            ts: timestamp(),
            session: session.into(),
            seat: seat.into(),
            vendor: vendor.into(),
            tool: "seat_spawn".into(),
            input_summary: "operator launch override".into(),
            decision: GuardDecision::Allow,
            reason_code: "guard_disabled_at_launch".into(),
            rule_id: "launch_override".into(),
            class: DecisionClass::Routine,
            call_id: None,
            scope: None,
            write_scope: None,
            subagent_id: None,
            conversation_id: None,
            profile: None,
            tier: None,
        },
    )
}

#[derive(Clone)]
pub(super) struct Receipt(PathBuf);

impl Receipt {
    pub fn new(state_dir: &Path) -> Self {
        Self(
            state_dir
                .join(JUDGMENTS)
                .join(RECEIPTS)
                .join(uuid::Uuid::new_v4().to_string()),
        )
    }

    pub fn start(&self, seat: &str) -> io::Result<()> {
        fs::create_dir_all(
            self.0
                .parent()
                .ok_or_else(|| invalid("receipt has no parent"))?,
        )?;
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&self.0)?;
        file.write_all(seat.as_bytes())?;
        file.sync_data()
    }

    pub fn finish(&self) -> io::Result<()> {
        fs::remove_file(&self.0)
    }
}

pub fn gap_count(state_dir: &Path, deadline: Duration) -> io::Result<usize> {
    let receipts = match fs::read_dir(state_dir.join(JUDGMENTS).join(RECEIPTS)) {
        Ok(receipts) => receipts,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let now = std::time::SystemTime::now();
    let mut count = 0;
    for entry in receipts {
        let entry = entry?;
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if metadata.is_file()
            && now.duration_since(metadata.modified()?).unwrap_or_default() >= deadline
        {
            count += 1;
        }
    }
    Ok(count)
}
