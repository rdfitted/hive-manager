//! Incremental, transaction-scoped reads of Antigravity's account-wide prompt history.
//!
//! agy 1.5.19 records even a queued prompt at Enter. A matching row prevents
//! another Enter, and confirms delivery only when the pre-write composer was idle.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;

const READ_LIMIT: usize = 2 * 1024 * 1024;
const CHECKPOINT_BYTES: usize = 128;

#[derive(Deserialize)]
struct HistoryEntry {
    display: String,
    workspace: String,
    timestamp: u64,
    #[serde(rename = "type")]
    entry_type: Option<String>,
}

/// One reader follows one delivery nonce across polls.
pub struct AgyHistoryReader {
    path: PathBuf,
    workspace: Option<String>,
    created: Option<SystemTime>,
    offset: u64,
    checkpoint: Vec<u8>,
    partial: Vec<u8>,
    discarding: bool,
    recorded: bool,
    caught_up: bool,
}

impl AgyHistoryReader {
    pub fn new(root: PathBuf, cwd: &Path) -> Self {
        Self {
            path: root.join("history.jsonl"),
            workspace: cwd.to_str().map(normalize_workspace),
            created: None,
            offset: 0,
            checkpoint: Vec::new(),
            partial: Vec::new(),
            discarding: false,
            recorded: false,
            caught_up: false,
        }
    }

    /// A missing file or read failure is unknown evidence. An incomplete record is
    /// retained until the writer appends its newline.
    pub fn poll(&mut self, nonce: &str, since: SystemTime) -> io::Result<bool> {
        match self.read_entries(nonce, since) {
            Ok(()) => Ok(self.recorded),
            Err(error) => {
                self.reset();
                Err(error)
            }
        }
    }

    pub fn message_recorded(&self) -> bool {
        self.recorded
    }

    pub(super) fn is_caught_up(&self) -> bool {
        self.caught_up
    }

    fn reset(&mut self) {
        self.offset = 0;
        self.checkpoint.clear();
        self.partial.clear();
        self.discarding = false;
        self.recorded = false;
        self.caught_up = false;
    }

    fn read_entries(&mut self, nonce: &str, since: SystemTime) -> io::Result<()> {
        let metadata = self.path.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "agy history is not a file"));
        }
        let mut file = File::open(&self.path)?;
        let metadata = file.metadata()?;
        let created = metadata.created().ok();
        if created != self.created || metadata.len() < self.offset || !self.same_prefix(&mut file)? {
            self.reset();
            self.created = created;
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut bytes = Vec::new();
        (&mut file).take(READ_LIMIT as u64).read_to_end(&mut bytes)?;
        self.offset += bytes.len() as u64;
        let keep = CHECKPOINT_BYTES.saturating_sub(bytes.len());
        self.checkpoint.drain(..self.checkpoint.len().saturating_sub(keep));
        self.checkpoint.extend_from_slice(&bytes[bytes.len().saturating_sub(CHECKPOINT_BYTES)..]);
        self.consume(&bytes, nonce, since);
        self.caught_up = self.offset == file.metadata()?.len()
            && self.partial.is_empty() && !self.discarding;
        Ok(())
    }

    /// Also catch a truncate-and-regrow between polls, even if the file stayed the
    /// same size or the filesystem reused the old creation time.
    fn same_prefix(&self, file: &mut File) -> io::Result<bool> {
        let len = self.checkpoint.len();
        if len == 0 {
            return Ok(true);
        }
        file.seek(SeekFrom::Start(self.offset - len as u64))?;
        let mut prefix = [0_u8; CHECKPOINT_BYTES];
        match file.read_exact(&mut prefix[..len]) {
            Ok(()) => Ok(prefix[..len] == self.checkpoint),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn consume(&mut self, mut bytes: &[u8], nonce: &str, since: SystemTime) {
        if self.discarding {
            let Some(newline) = bytes.iter().position(|byte| *byte == b'\n') else { return };
            bytes = &bytes[newline + 1..];
            self.discarding = false;
        }
        self.partial.extend_from_slice(bytes);
        if let Some(last) = self.partial.iter().rposition(|byte| *byte == b'\n') {
            let workspace = self.workspace.as_deref();
            self.recorded |= self.partial[..last].split(|byte| *byte == b'\n')
                .any(|line| line.len() <= READ_LIMIT && matches_entry(line, workspace, nonce, since));
            self.partial.drain(..=last);
        }
        if self.partial.len() > READ_LIMIT {
            self.partial.clear();
            self.discarding = true;
        }
    }
}

fn normalize_workspace(path: &str) -> String {
    let path = path.replace('\\', "/").to_lowercase();
    if let Some(unc) = path.strip_prefix("//?/unc/") {
        format!("//{unc}")
    } else {
        path.strip_prefix("//?/").unwrap_or(&path).to_owned()
    }
}

fn matches_entry(line: &[u8], workspace: Option<&str>, nonce: &str, since: SystemTime) -> bool {
    let Ok(entry) = serde_json::from_slice::<HistoryEntry>(line) else { return false };
    let since_ms = since.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
    entry.entry_type.as_deref() != Some("slash_command")
        && u128::from(entry.timestamp) >= since_ms
        && entry.display.lines().any(|line| line == nonce)
        && workspace.is_some_and(|cwd| cwd == normalize_workspace(&entry.workspace))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::{confirm, Confirmation, Delivery, TRANSCRIPT_CONFIRMED};
    use std::io::Write;
    use std::time::Duration;

    const WORKSPACE: &str = "c:/HIVE-test/seat-1";
    const NONCE: &str = "[hive-msg:a1b2c3d4]";
    const MATCH: &[u8] = include_bytes!("fixtures/agy-history-match.jsonl");
    const NEGATIVES: &[u8] = include_bytes!("fixtures/agy-history-negatives.jsonl");

    fn since() -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(1_795_800_000_000)
    }

    fn history(root: &Path) -> AgyHistoryReader {
        AgyHistoryReader::new(root.to_path_buf(), Path::new(WORKSPACE))
    }

    fn write_fixture(root: &Path, fixture: &[u8]) {
        std::fs::write(root.join("history.jsonl"), fixture).unwrap();
    }

    fn fixture_line(index: usize) -> &'static [u8] {
        NEGATIVES.split_inclusive(|byte| *byte == b'\n').nth(index).unwrap()
    }

    #[test]
    fn agy_history_fixture_confirms_an_idle_submit_at_the_same_millisecond() {
        let temp = tempfile::tempdir().unwrap();
        write_fixture(temp.path(), MATCH);
        let mut agent = Confirmation::new(
            "antigravity", None, Path::new(WORKSPACE), since(),
            temp.path().join("codex"), temp.path().join("claude"), temp.path().to_path_buf(),
        );
        let Confirmation::Agy { idle_at_submit, .. } = &mut agent else { panic!("expected agy") };
        *idle_at_submit = true;
        let result = confirm(&mut agent, NONCE, since());
        assert_eq!(result.confirmed, Some(true));
        assert_eq!(result.basis, TRANSCRIPT_CONFIRMED);
        assert_eq!(result.source, "transcript");
        assert_eq!(result.turn_id, None);
    }

    #[test]
    fn agy_history_row_for_queued_or_unobserved_submit_remains_pending() {
        let temp = tempfile::tempdir().unwrap();
        write_fixture(temp.path(), MATCH);
        let mut agent = Confirmation::Agy { reader: history(temp.path()), idle_at_submit: false };
        assert_eq!(confirm(&mut agent, NONCE, since()), Delivery::pending_busy());
        assert!(agent.message_recorded(NONCE), "the queue receipt suppresses another Enter");
    }

    #[test]
    fn agy_history_another_workspace_never_confirms() {
        let temp = tempfile::tempdir().unwrap();
        write_fixture(temp.path(), fixture_line(0));
        assert!(!history(temp.path()).poll(NONCE, since()).unwrap());
    }

    #[test]
    fn agy_history_older_timestamp_never_confirms() {
        let temp = tempfile::tempdir().unwrap();
        write_fixture(temp.path(), fixture_line(1));
        assert!(!history(temp.path()).poll(NONCE, since()).unwrap());
    }

    #[test]
    fn agy_history_slash_command_never_confirms_even_with_an_exact_nonce_line() {
        let temp = tempfile::tempdir().unwrap();
        let mut slash: serde_json::Value = serde_json::from_slice(fixture_line(2)).unwrap();
        slash["display"] = serde_json::json!(format!("/status\n{NONCE}"));
        let mut bytes = serde_json::to_vec(&slash).unwrap();
        bytes.push(b'\n');
        write_fixture(temp.path(), &bytes);
        assert!(!history(temp.path()).poll(NONCE, since()).unwrap());
    }

    #[test]
    fn agy_history_an_inline_nonce_never_confirms() {
        let temp = tempfile::tempdir().unwrap();
        let mut entry: serde_json::Value = serde_json::from_slice(fixture_line(2)).unwrap();
        entry.as_object_mut().unwrap().remove("type");
        let mut bytes = serde_json::to_vec(&entry).unwrap();
        bytes.push(b'\n');
        write_fixture(temp.path(), &bytes);
        assert!(!history(temp.path()).poll(NONCE, since()).unwrap());
    }

    #[test]
    fn agy_history_missing_or_unreadable_is_unavailable() {
        let temp = tempfile::tempdir().unwrap();
        let mut agent = Confirmation::Agy { reader: history(temp.path()), idle_at_submit: true };
        assert_eq!(confirm(&mut agent, NONCE, since()), Delivery::unavailable());

        std::fs::create_dir(temp.path().join("history.jsonl")).unwrap();
        assert_eq!(confirm(&mut agent, NONCE, since()), Delivery::unavailable());
    }

    #[test]
    fn agy_history_accepts_crlf_and_retains_the_partial_tail() {
        let temp = tempfile::tempdir().unwrap();
        write_fixture(temp.path(), NEGATIVES);
        assert!(history(temp.path()).poll("[hive-msg:c41f0001]", since()).unwrap());
        let mut reader = history(temp.path());
        assert!(!reader.poll(NONCE, since()).unwrap());

        let mut file = std::fs::OpenOptions::new().append(true)
            .open(temp.path().join("history.jsonl")).unwrap();
        file.write_all(b"0000}\n").unwrap();
        assert!(reader.poll(NONCE, since()).unwrap());
    }

    #[test]
    fn agy_history_backlog_is_not_evidence_for_another_enter() {
        let temp = tempfile::tempdir().unwrap();
        let mut bytes = vec![b' '; READ_LIMIT - 1];
        bytes.push(b'\n');
        bytes.extend_from_slice(MATCH);
        write_fixture(temp.path(), &bytes);

        let mut agent = Confirmation::Agy { reader: history(temp.path()), idle_at_submit: true };
        assert_eq!(confirm(&mut agent, NONCE, since()), Delivery::pending());
        assert!(!agent.message_recorded(NONCE));
        assert!(agent.may_have_recorded_message(NONCE));

        assert_eq!(confirm(&mut agent, NONCE, since()).confirmed, Some(true));
    }

    #[test]
    fn agy_history_discards_evidence_after_truncation_and_rotation() {
        let temp = tempfile::tempdir().unwrap();
        write_fixture(temp.path(), MATCH);
        let mut reader = history(temp.path());
        assert!(reader.poll(NONCE, since()).unwrap());

        let mut unrelated = fixture_line(0).to_vec();
        unrelated.resize(MATCH.len(), b' ');
        write_fixture(temp.path(), &unrelated);
        assert!(!reader.poll(NONCE, since()).unwrap());

        let path = temp.path().join("history.jsonl");
        std::fs::rename(path, temp.path().join("history.previous")).unwrap();
        write_fixture(temp.path(), MATCH);
        assert!(reader.poll(NONCE, since()).unwrap());
    }
}
