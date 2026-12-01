use crate::telemetry::GateClass;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

#[cfg(windows)]
mod windows;

const POLL_INTERVAL: Duration = Duration::from_millis(100);
const REPORT_INTERVAL: Duration = Duration::from_secs(60);
const OWNER_LIMIT: u64 = 4_096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GateOccupancy {
    pub heavy: usize,
    pub medium: usize,
}

/// Count the held OS locks without creating files or updating holder records.
pub fn occupancy(gates_root: &Path) -> io::Result<GateOccupancy> {
    Ok(GateOccupancy {
        heavy: occupied(&gates_root.join("heavy"))?,
        medium: occupied(&gates_root.join("medium"))?,
    })
}

fn occupied(directory: &Path) -> io::Result<usize> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut held = 0;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(index) = name.to_str().and_then(|name| name.strip_suffix(".lock")) else {
            continue;
        };
        if !index.parse::<u32>().is_ok_and(|slot| slot.to_string() == index) {
            continue;
        }
        match RangeLock::open(&entry.path(), false) {
            Ok(None) => held += 1,
            Ok(Some(_)) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(held)
}

pub(super) struct Lease {
    index: u32,
    lock: RangeLock,
}

impl Lease {
    pub(super) fn index(&self) -> u32 {
        self.index
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Clear the diagnostic record before dropping the lock that guards it.
        let _ = self.lock.file.set_len(0);
    }
}

struct RangeLock {
    file: File,
}

impl RangeLock {
    fn open(path: &Path, create: bool) -> io::Result<Option<Self>> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(create).truncate(false);
        #[cfg(windows)]
        windows::share_slot(&mut options);
        let file = options.open(path)?;
        Ok(try_lock(&file)?.then(|| Self { file }))
    }
}

impl Drop for RangeLock {
    fn drop(&mut self) {
        unlock(&self.file);
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Holder {
    pid: u32,
    created: Option<u64>,
    since: DateTime<Utc>,
    session: Option<String>,
    seat: Option<String>,
    command: String,
}

impl Holder {
    pub(super) fn new(session: Option<String>, seat: Option<String>, command: String) -> Self {
        let pid = std::process::id();
        Self {
            pid,
            created: process_identity(pid),
            since: Utc::now(),
            session,
            seat,
            command,
        }
    }

    fn description(&self) -> String {
        format!(
            "{}/{}/{}, since {}",
            self.session.as_deref().unwrap_or("unknown"),
            self.seat.as_deref().unwrap_or("unknown"),
            self.command,
            self.since.to_rfc3339()
        )
    }

    fn read(path: &Path) -> Option<Self> {
        let file = File::open(path).ok()?;
        let mut line = Vec::new();
        BufReader::new(file.take(OWNER_LIMIT)).read_until(b'\n', &mut line).ok()?;
        let holder: Self = serde_json::from_slice(&line).ok()?;
        // The slot may have been re-locked after an earlier owner died.
        (holder.created.is_some() && process_identity(holder.pid) == holder.created)
            .then_some(holder)
    }

    fn write(mut self, file: &mut File) -> io::Result<()> {
        self.since = Utc::now();
        let mut bytes = serde_json::to_vec(&self).map_err(io::Error::other)?;
        bytes.push(b'\n');
        file.write_all(&bytes)
    }
}

pub(super) fn acquire(
    root: &Path,
    class: GateClass,
    limit: u32,
    wait: Duration,
    holder: Holder,
    report: impl FnMut(&str),
) -> io::Result<Lease> {
    acquire_with_interval(root, class, limit, wait, holder, REPORT_INTERVAL, report)
}

fn acquire_with_interval(
    root: &Path,
    class: GateClass,
    limit: u32,
    wait: Duration,
    holder: Holder,
    report_interval: Duration,
    mut report: impl FnMut(&str),
) -> io::Result<Lease> {
    let name = class_name(class);
    let directory = root.join(name);
    fs::create_dir_all(&directory)?;
    let start = Instant::now();
    let mut next_report = report_interval;
    loop {
        let elapsed = start.elapsed();
        // Probe once after the deadline too. An occupancy read can briefly hold a free slot.
        let final_pass = elapsed >= wait;
        let report_now = !final_pass && elapsed >= next_report;
        let mut owner = None;
        for index in 0..limit {
            let path = directory.join(format!("{index}.lock"));
            if let Some(mut lock) = RangeLock::open(&path, true)? {
                let _ = holder.write(&mut lock.file);
                return Ok(Lease { index, lock });
            }
            if report_now && owner.is_none() {
                owner = Holder::read(&path);
            }
        }
        if final_pass {
            break;
        }
        if report_now {
            let detail = owner.map_or_else(
                || "unknown holder, since unknown".to_owned(),
                |holder| holder.description(),
            );
            report(&format!("waiting for {name} gate slot; held by {detail}"));
            next_report = start.elapsed().saturating_add(report_interval);
        }
        std::thread::sleep(POLL_INTERVAL.min(wait.saturating_sub(start.elapsed())));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("timed out waiting for {name} gate slot after {wait:?}"),
    ))
}

fn class_name(class: GateClass) -> &'static str {
    match class {
        GateClass::Heavy => "heavy",
        GateClass::Medium => "medium",
        GateClass::Free => "free",
    }
}

#[cfg(windows)]
use windows::{process_identity, try_lock, unlock};

#[cfg(unix)]
fn try_lock(file: &File) -> io::Result<bool> {
    match fs2::FileExt::try_lock_exclusive(file) {
        Ok(()) => Ok(true),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn unlock(file: &File) {
    let _ = fs2::FileExt::unlock(file);
}

#[cfg(unix)]
fn process_identity(_pid: u32) -> Option<u64> {
    // A portable Unix PID probe cannot distinguish rapidly reused PIDs.
    None
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn reports_the_blocking_holder_and_retries_at_the_deadline() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        let mut holder = Some(acquire(
            root,
            GateClass::Heavy,
            1,
            Duration::ZERO,
            Holder::new(Some("session".into()), Some("seat".into()), "fixture.exe".into()),
            |_| panic!("the uncontended slot should not report"),
        ).unwrap());
        let wait = Duration::from_secs(1);
        let mut lines = Vec::new();
        let lease = acquire_with_interval(
            root,
            GateClass::Heavy,
            1,
            wait,
            Holder::new(None, None, "waiter.exe".into()),
            Duration::from_millis(25),
            |line| {
                assert!(holder.is_some());
                lines.push(line.to_owned());
                // Release only after the wait deadline so acquisition needs the final pass.
                std::thread::sleep(wait);
                drop(holder.take());
            },
        ).unwrap();
        assert_eq!(lease.index(), 0);
        assert_eq!(lines.len(), 1);
        let since = lines[0]
            .strip_prefix("waiting for heavy gate slot; held by session/seat/fixture.exe, since ")
            .expect("the wait line should name the active holder");
        assert!(DateTime::parse_from_rfc3339(since).is_ok());
    }
}
