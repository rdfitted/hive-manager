//! Session freeze marker shared with the app's tripwire gate.

use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

pub const FLAG_FILE: &str = "guard-frozen.json";

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FreezeRecord {
    pub ts: String,
    pub seat: String,
    pub vendor: String,
    pub tool: String,
    pub reason_code: String,
    pub rule_id: String,
    pub input_summary: String,
}

pub fn is_frozen(state_dir: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(state_dir.join(FLAG_FILE)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub fn freeze(state_dir: &Path, record: &FreezeRecord) -> io::Result<()> {
    let lock = super::ledger::AdmissionLock::acquire(state_dir, freeze_deadline())?;
    freeze_locked(&lock, record)
}

pub(super) fn freeze_locked(
    lock: &super::ledger::AdmissionLock,
    record: &FreezeRecord,
) -> io::Result<()> {
    super::persist_if_new(
        &lock.state_dir().join(FLAG_FILE),
        &serde_json::to_vec(record)?,
    )
}

pub fn clear(state_dir: &Path) -> io::Result<()> {
    let lock = super::ledger::AdmissionLock::acquire(state_dir, freeze_deadline())?;
    match std::fs::remove_file(lock.state_dir().join(FLAG_FILE)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn freeze_deadline() -> Instant {
    Instant::now() + Duration::from_millis(80)
}
