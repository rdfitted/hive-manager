use super::{GateClass, GatePhase, GateRow, SeatSample};
use chrono::{DateTime, Utc};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

const SEGMENT_BYTES: u64 = 4 * 1024 * 1024;
const ARCHIVES: usize = 4;
const GATES: &str = "gates";
const INSTANCES: &str = "instances";

pub(crate) struct TelemetryStore {
    root: PathBuf,
    segment_bytes: u64,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct GateQuery {
    pub repo: Option<String>,
    pub class: Option<GateClass>,
    pub since: Option<DateTime<Utc>>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct InstanceQuery {
    pub repo: Option<String>,
    pub since: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize)]
pub(crate) struct GatesResponse {
    pub rows: Vec<GateRow>,
    pub summary: Vec<GateSummary>,
}

#[derive(Debug, Serialize)]
pub(crate) struct GateSummary {
    pub repo_key: Option<String>,
    pub class: GateClass,
    pub p50_duration_ms: Option<u64>,
    pub p95_duration_ms: Option<u64>,
    pub job_peak_commit_bytes: Option<u64>,
}

impl TelemetryStore {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self {
            root,
            segment_bytes: SEGMENT_BYTES,
        }
    }

    pub(crate) fn roaming() -> io::Result<Self> {
        Ok(Self::new(crate::machine::roaming_data_root()?.join("telemetry")))
    }

    pub(crate) fn write_gate(&self, row: &GateRow) -> io::Result<()> {
        self.append(GATES, row)
    }

    pub(crate) fn write_seat(&self, row: &SeatSample) -> io::Result<()> {
        self.append(INSTANCES, row)
    }

    pub(crate) fn gates(&self, filter: GateQuery) -> io::Result<GatesResponse> {
        let mut rows: Vec<GateRow> = self.read(GATES)?;
        rows.retain(|row| {
            filter.repo.as_ref().is_none_or(|repo| row.repo_key.as_ref() == Some(repo))
                && filter.class.is_none_or(|class| row.class == class)
                && filter.since.is_none_or(|since| row.recorded_at >= since)
        });
        let summary = summarize(&rows);
        Ok(GatesResponse { rows, summary })
    }

    pub(crate) fn instances(&self, filter: InstanceQuery) -> io::Result<Vec<SeatSample>> {
        let mut rows: Vec<SeatSample> = self.read(INSTANCES)?;
        rows.retain(|row| {
            filter.repo.as_ref().is_none_or(|repo| row.repo_key.as_ref() == Some(repo))
                && filter.since.is_none_or(|since| row.sampled_at >= since)
        });
        Ok(rows)
    }

    fn segment(&self, stream: &str, archive: usize) -> PathBuf {
        let name = if archive == 0 {
            format!("{stream}.jsonl")
        } else {
            format!("{stream}.{archive}.jsonl")
        };
        self.root.join(name)
    }

    fn lock_path(&self, stream: &str) -> PathBuf {
        self.root.join(format!("{stream}.lock"))
    }

    fn open_active(&self, stream: &str) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .create(true)
            .append(true)
            .open(self.segment(stream, 0))
    }

    fn append<T: Serialize>(&self, stream: &str, row: &T) -> io::Result<()> {
        let mut line = serde_json::to_vec(row)?;
        line.push(b'\n');
        if line.len() as u64 > self.segment_bytes {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "telemetry row exceeds segment limit"));
        }

        fs::create_dir_all(&self.root)?;
        // The sidecar stays in place while the active data file is rotated.
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.lock_path(stream))?;
        lock.lock()?;

        let mut active = self.open_active(stream)?;
        let length = active.metadata()?.len();
        let needs_separator = length != 0 && !ends_in_newline(&mut active)?;
        let appended_bytes = line.len() as u64 + u64::from(needs_separator);
        if length.saturating_add(appended_bytes) > self.segment_bytes {
            drop(active);
            self.rotate(stream)?;
            active = self.open_active(stream)?;
        } else if needs_separator {
            // Keep a previous interrupted write from swallowing the new row.
            line.insert(0, b'\n');
        }
        active.write_all(&line)
    }

    fn rotate(&self, stream: &str) -> io::Result<()> {
        match fs::remove_file(self.segment(stream, ARCHIVES)) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        for archive in (0..ARCHIVES).rev() {
            match fs::rename(self.segment(stream, archive), self.segment(stream, archive + 1)) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::NotFound && archive != 0 => (),
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn read<T: DeserializeOwned>(&self, stream: &str) -> io::Result<Vec<T>> {
        let lock = match File::open(self.lock_path(stream)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        lock.lock_shared()?;
        let mut rows = Vec::new();
        let mut unreadable = 0;
        let mut line = Vec::new();
        for archive in (0..=ARCHIVES).rev() {
            let mut reader = match File::open(self.segment(stream, archive)) {
                Ok(file) => BufReader::new(file.take(self.segment_bytes)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            loop {
                line.clear();
                if reader.read_until(b'\n', &mut line)? == 0 {
                    break;
                }
                match line.ends_with(b"\n").then(|| serde_json::from_slice(&line)) {
                    Some(Ok(row)) => rows.push(row),
                    _ => unreadable += 1,
                }
            }
        }
        if unreadable != 0 {
            tracing::warn!(stream, unreadable, "skipped unreadable telemetry rows");
        }
        Ok(rows)
    }
}

fn ends_in_newline(file: &mut File) -> io::Result<bool> {
    let mut byte = [0];
    file.seek(SeekFrom::End(-1))?;
    file.read_exact(&mut byte)?;
    Ok(byte[0] == b'\n')
}

#[derive(Default)]
struct Measurements {
    durations: Vec<u64>,
    peak: Option<u64>,
}

fn summarize(rows: &[GateRow]) -> Vec<GateSummary> {
    let mut groups = BTreeMap::<_, Measurements>::new();
    for row in rows.iter().filter(|row| row.phase == GatePhase::RunCompleted) {
        let group = groups.entry((row.repo_key.clone(), row.class)).or_default();
        group.durations.extend(row.duration_ms);
        group.peak = group.peak.max(row.job_peak_commit_bytes);
    }

    groups.into_iter().map(|((repo_key, class), mut group)| {
        group.durations.sort_unstable();
        GateSummary {
            repo_key,
            class,
            p50_duration_ms: percentile(&group.durations, 50),
            p95_duration_ms: percentile(&group.durations, 95),
            job_peak_commit_bytes: group.peak,
        }
    }).collect()
}

fn percentile(ordered: &[u64], percent: usize) -> Option<u64> {
    let rank = (ordered.len() * percent).div_ceil(100);
    rank.checked_sub(1).map(|index| ordered[index])
}

#[cfg(test)]
mod tests;
