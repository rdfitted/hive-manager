//! Session freeze marker and tripwire alert state shared with the app's tripwire gate.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

pub const FLAG_FILE: &str = "guard-frozen.json";
pub const ALERT_FILE: &str = "guard-tripwire-alert.json";
const HITS_FILE: &str = "guard-tripwire-hits.json";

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

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TripwireAlert {
    #[serde(flatten)]
    pub record: FreezeRecord,
    pub count: u32,
    pub threshold: u32,
    pub window_secs: u64,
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

/// Record a tripwire denial under the ledger lock: always persists an operator
/// alert, and escalates to a real hive freeze only when `freeze_always` is set
/// or when the same seat hits `threshold` tripwires within `window_secs`.
pub(super) fn record_tripwire_locked(
    lock: &super::ledger::AdmissionLock,
    record: &FreezeRecord,
    freeze_always: bool,
    threshold: u32,
    window_secs: u64,
) -> io::Result<bool> {
    record_tripwire_at_locked(
        lock,
        record,
        freeze_always,
        threshold,
        window_secs,
        chrono::Utc::now().timestamp(),
    )
}

pub(super) fn record_tripwire_at_locked(
    lock: &super::ledger::AdmissionLock,
    record: &FreezeRecord,
    freeze_always: bool,
    threshold: u32,
    window_secs: u64,
    now_epoch_secs: i64,
) -> io::Result<bool> {
    let hits_path = lock.state_dir().join(HITS_FILE);
    let mut hits: HashMap<String, Vec<i64>> = match super::read_bounded(&hits_path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => HashMap::new(),
        Err(error) => return Err(error),
    };
    let cutoff = now_epoch_secs.saturating_sub(window_secs as i64);
    for timestamps in hits.values_mut() {
        timestamps.retain(|&ts| ts >= cutoff);
    }
    hits.retain(|_, timestamps| !timestamps.is_empty());

    let seat_hits = hits.entry(record.seat.clone()).or_default();
    seat_hits.push(now_epoch_secs);
    let count = u32::try_from(seat_hits.len()).unwrap_or(u32::MAX);

    super::persist(&hits_path, &serde_json::to_vec(&hits)?)?;

    let alert = TripwireAlert {
        record: record.clone(),
        count,
        threshold,
        window_secs,
    };
    super::persist(
        &lock.state_dir().join(ALERT_FILE),
        &serde_json::to_vec(&alert)?,
    )?;

    if freeze_always || count >= threshold {
        freeze_locked(lock, record)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

pub fn clear_alert(state_dir: &Path) -> io::Result<()> {
    let lock = super::ledger::AdmissionLock::acquire(state_dir, freeze_deadline())?;
    remove_if_present(&lock.state_dir().join(ALERT_FILE))
}

pub fn clear(state_dir: &Path) -> io::Result<()> {
    let lock = super::ledger::AdmissionLock::acquire(state_dir, freeze_deadline())?;
    remove_if_present(&lock.state_dir().join(FLAG_FILE))?;
    remove_if_present(&lock.state_dir().join(ALERT_FILE))?;
    remove_if_present(&lock.state_dir().join(HITS_FILE))
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn freeze_deadline() -> Instant {
    Instant::now() + Duration::from_millis(80)
}
