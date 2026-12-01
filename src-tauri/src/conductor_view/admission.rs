use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    #[error("admission entry not found")]
    NotFound,
    #[error("admission entry is no longer pending")]
    NotPending,
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Join(#[from] tokio::task::JoinError),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum EntryState {
    Pending,
    Dispatching,
    Started { session_id: String },
    Failed { error: String },
    Interrupted,
    Cancelled,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Entry {
    pub id: Uuid,
    pub enqueued_at: DateTime<Utc>,
    pub payload: Value,
    #[serde(flatten)]
    pub state: EntryState,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct QueueSnapshot {
    pub paused: bool,
    pub entries: Vec<Entry>,
}

impl QueueSnapshot {
    pub fn ready(&self) -> bool {
        !self.paused
            && self
                .entries
                .iter()
                .any(|entry| matches!(entry.state, EntryState::Pending))
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Headroom {
    pub memory_fresh: bool,
    pub admission_allows: bool,
    pub heavy_occupancy: Option<usize>,
    pub heavy_limit: usize,
}

impl Headroom {
    fn allows_start(self) -> bool {
        self.memory_fresh
            && self.admission_allows
            && self
                .heavy_occupancy
                .is_some_and(|held| held < self.heavy_limit)
    }
}

#[derive(Clone)]
pub struct AdmissionQueue {
    root: PathBuf,
}

impl AdmissionQueue {
    pub fn new(app_data: &Path) -> Self {
        Self {
            root: app_data.join("admission"),
        }
    }

    pub fn list(&self) -> Result<QueueSnapshot, QueueError> {
        let lock = match File::open(self.root.join("queue.lock")) {
            Ok(lock) => lock,
            // The first writer creates the lock before publishing a snapshot.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(QueueSnapshot::default());
            }
            Err(error) => return Err(error.into()),
        };
        FileExt::lock_shared(&lock)?;
        self.read_snapshot()
    }

    // Callers hold the shared or exclusive lock until this closes the snapshot file.
    fn read_snapshot(&self) -> Result<QueueSnapshot, QueueError> {
        match File::open(self.root.join("queue.json")) {
            Ok(file) => Ok(serde_json::from_reader(io::BufReader::new(file))?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(QueueSnapshot::default()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn enqueue(&self, payload: Value) -> Result<Entry, QueueError> {
        let entry = Entry {
            id: Uuid::new_v4(),
            enqueued_at: Utc::now(),
            payload,
            state: EntryState::Pending,
        };
        self.write(|snapshot| {
            snapshot.entries.push(entry.clone());
            Ok(Some(()))
        })?;
        Ok(entry)
    }

    pub fn set_paused(&self, paused: bool) -> Result<(), QueueError> {
        self.write(|snapshot| {
            let changed = snapshot.paused != paused;
            snapshot.paused = paused;
            Ok(changed.then_some(()))
        })?;
        Ok(())
    }

    pub fn cancel(&self, id: Uuid) -> Result<(), QueueError> {
        self.change_entry(id, |state| match state {
            EntryState::Pending | EntryState::Cancelled => Ok(EntryState::Cancelled),
            _ => Err(QueueError::NotPending),
        })
    }

    /// Hold this lease for the watcher's lifetime. Another app process can take
    /// over only after the current watcher exits or crashes.
    pub(super) fn try_watch_lease(&self) -> Result<Option<File>, QueueError> {
        let lease = self.lock_file("watcher.lock")?;
        match FileExt::try_lock_exclusive(&lease) {
            Ok(()) => Ok(Some(lease)),
            Err(error)
                if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
            {
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn recover_interrupted(&self) -> Result<(), QueueError> {
        self.write(|snapshot| {
            let mut changed = false;
            for entry in &mut snapshot.entries {
                if matches!(entry.state, EntryState::Dispatching) {
                    // The previous watcher may have successfully created a session
                    // before recording its ID. Expose the uncertainty without relaunching.
                    entry.state = EntryState::Interrupted;
                    changed = true;
                }
            }
            Ok(changed.then_some(()))
        })?;
        Ok(())
    }

    pub(super) async fn tick<L, Fut>(&self, headroom: Headroom, launch: L) -> Result<(), QueueError>
    where
        L: FnOnce(Value) -> Fut,
        Fut: Future<Output = Result<String, String>>,
    {
        if !headroom.allows_start() {
            return Ok(());
        }
        let queue = self.clone();
        let Some(entry) = tokio::task::spawn_blocking(move || queue.take_next()).await?? else {
            return Ok(());
        };

        let outcome = match launch(entry.payload).await {
            Ok(session_id) => EntryState::Started { session_id },
            Err(error) => EntryState::Failed { error },
        };
        let queue = self.clone();
        tokio::task::spawn_blocking(move || queue.change_entry(entry.id, |_| Ok(outcome)))
            .await??;
        Ok(())
    }

    fn take_next(&self) -> Result<Option<Entry>, QueueError> {
        self.write(|snapshot| {
            if snapshot.paused {
                return Ok(None);
            }
            let pending = snapshot
                .entries
                .iter_mut()
                .find(|entry| matches!(entry.state, EntryState::Pending));
            Ok(pending.map(|entry| {
                entry.state = EntryState::Dispatching;
                entry.clone()
            }))
        })
    }

    fn change_entry<F>(&self, id: Uuid, update: F) -> Result<(), QueueError>
    where
        F: FnOnce(&EntryState) -> Result<EntryState, QueueError>,
    {
        self.write(|snapshot| {
            let entry = snapshot
                .entries
                .iter_mut()
                .find(|entry| entry.id == id)
                .ok_or(QueueError::NotFound)?;
            entry.state = update(&entry.state)?;
            Ok(Some(()))
        })?;
        Ok(())
    }

    fn write<F, T>(&self, update: F) -> Result<Option<T>, QueueError>
    where
        F: FnOnce(&mut QueueSnapshot) -> Result<Option<T>, QueueError>,
    {
        let lock = self.lock_file("queue.lock")?;
        FileExt::lock_exclusive(&lock)?;
        let mut snapshot = self.read_snapshot()?;
        let changed = update(&mut snapshot)?;
        if changed.is_some() {
            let mut temp = tempfile::NamedTempFile::new_in(&self.root)?;
            serde_json::to_writer(&mut temp, &snapshot)?;
            temp.as_file().sync_all()?;
            temp.persist(self.root.join("queue.json"))
                .map_err(|error| error.error)?;
        }
        Ok(changed)
    }

    fn lock_file(&self, name: &str) -> io::Result<File> {
        fs::create_dir_all(&self.root)?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::mpsc;
    use std::time::Duration;

    const BOTH: Headroom = Headroom {
        memory_fresh: true,
        admission_allows: true,
        heavy_occupancy: Some(0),
        heavy_limit: 1,
    };

    #[test]
    fn queue_reader_waits_for_the_writers_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let queue = AdmissionQueue::new(dir.path());
        queue.set_paused(false).unwrap();
        let (started, reader_started) = mpsc::channel();
        let (finished, reader_finished) = mpsc::channel();

        std::thread::scope(|scope| {
            queue.write(|snapshot| {
                let queue = &queue;
                scope.spawn(move || {
                    started.send(()).unwrap();
                    finished.send(queue.list().unwrap()).unwrap();
                });

                reader_started.recv_timeout(Duration::from_secs(10)).unwrap();
                assert!(matches!(
                    reader_finished.recv_timeout(Duration::from_millis(100)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ));
                snapshot.paused = true;
                Ok(Some(()))
            }).unwrap();

            let snapshot = reader_finished.recv_timeout(Duration::from_secs(10)).unwrap();
            assert!(snapshot.paused);
        });
    }

    #[tokio::test]
    async fn watcher_dispatches_only_queued_payloads_with_both_limits_clear() {
        let dir = tempfile::tempdir().unwrap();
        let queue = AdmissionQueue::new(dir.path());
        queue.tick(BOTH, |_| async { panic!("empty queue launched a session") }).await.unwrap();

        let payload = json!({"project_path":"fixture", "mode":"hive", "default_principal_cli":"codex"});
        queue.enqueue(payload.clone()).unwrap();
        for headroom in [
            Headroom { memory_fresh: false, ..BOTH },
            Headroom { admission_allows: false, ..BOTH },
            Headroom { heavy_occupancy: None, ..BOTH },
            Headroom { heavy_occupancy: Some(1), ..BOTH },
        ] {
            queue
                .tick(headroom, |_| async { panic!("blocked queue launched a session") })
                .await
                .unwrap();
        }
        queue.tick(BOTH, |queued| async move {
            assert_eq!(queued, payload);
            Ok("started-session".to_owned())
        }).await.unwrap();
        assert!(matches!(&queue.list().unwrap().entries[0].state, EntryState::Started { session_id } if session_id == "started-session"));
        queue.tick(BOTH, |_| async { panic!("started entry launched twice") }).await.unwrap();
    }

    #[tokio::test]
    async fn pause_and_pending_payload_survive_restart_cancel_prevents_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let payload = json!({"project_path":"fixture", "mode":"hive"});
        let id = {
            let before = AdmissionQueue::new(dir.path());
            before.set_paused(true).unwrap();
            before.enqueue(payload.clone()).unwrap().id
        };
        let queue = AdmissionQueue::new(dir.path());
        let persisted = queue.list().unwrap();
        assert!(persisted.paused);
        assert_eq!(persisted.entries[0].payload, payload);
        queue.tick(BOTH, |_| async { panic!("pause failed after restart") }).await.unwrap();
        queue.cancel(id).unwrap();
        queue.set_paused(false).unwrap();
        queue.tick(BOTH, |_| async { panic!("cancelled entry launched") }).await.unwrap();
        assert!(matches!(queue.list().unwrap().entries[0].state, EntryState::Cancelled));
    }

    #[tokio::test]
    async fn abandoned_dispatch_is_visible_and_is_not_repeated() {
        let dir = tempfile::tempdir().unwrap();
        let queue = AdmissionQueue::new(dir.path());
        let lease = queue.try_watch_lease().unwrap().unwrap();
        assert!(queue.try_watch_lease().unwrap().is_none());
        queue.enqueue(json!({"project_path":"fixture", "mode":"hive"})).unwrap();
        assert!(queue.take_next().unwrap().is_some());
        drop(lease);

        let restarted = AdmissionQueue::new(dir.path());
        let _lease = restarted.try_watch_lease().unwrap().unwrap();
        restarted.recover_interrupted().unwrap();
        restarted.tick(BOTH, |_| async { panic!("an ambiguous launch was automatically retried") }).await.unwrap();
        assert!(matches!(restarted.list().unwrap().entries[0].state, EntryState::Interrupted));
    }
}
