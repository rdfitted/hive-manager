use parking_lot::RwLock as PLRwLock;
use std::collections::{HashMap, VecDeque};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use crate::tauri_shim::{AppHandle, Emitter};
use tokio::sync::RwLock;

use crate::actions::ActionRegistry;
use crate::coordination::{InjectionManager, QueueManager};
use crate::domain::event::{Event, EventType, Severity};
use crate::events::EventBus;
use crate::pty::PtyManager;
use crate::session::SessionController;
use crate::storage::ConversationMessage;
use crate::storage::{AppConfig, ApplicationStateDb, ConversationAuthor, SessionStorage};

pub(crate) const FROZEN_QUEUE_FILE: &str = "guard-frozen-queue.jsonl";
pub(crate) const MAX_FROZEN_QUEUE_ITEMS: usize = 200;
pub(crate) const MAX_FROZEN_QUEUE_BYTES: usize = 4 * 1024 * 1024;

/// A message or injection received while a session is frozen, queued for
/// ordered FIFO delivery when an operator resumes the hive (#522).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum QueuedFrozenDelivery {
    Conversation {
        agent_id: String,
        from: String,
        content: String,
        authenticated_actor: Option<ConversationAuthor>,
    },
    OperatorInject {
        target_agent_id: String,
        message: String,
        submit: bool,
    },
    QueenInject {
        queen_id: String,
        target_worker_id: String,
        message: String,
        submit: bool,
    },
    EvaluatorInject {
        evaluator_id: String,
        target_agent_id: String,
        message: String,
        submit: bool,
    },
}

impl QueuedFrozenDelivery {
    pub(crate) fn kind_label(&self) -> &'static str {
        match self {
            Self::Conversation { .. } => "conversation",
            Self::OperatorInject { .. } => "operator_inject",
            Self::QueenInject { .. } => "queen_inject",
            Self::EvaluatorInject { .. } => "evaluator_inject",
        }
    }

    pub(crate) fn target_label(&self) -> &str {
        match self {
            Self::Conversation { agent_id, .. } => agent_id,
            Self::OperatorInject { target_agent_id, .. } => target_agent_id,
            Self::QueenInject { target_worker_id, .. } => target_worker_id,
            Self::EvaluatorInject { target_agent_id, .. } => target_agent_id,
        }
    }
}

#[derive(Default)]
struct SessionFrozenQueue {
    items: VecDeque<QueuedFrozenDelivery>,
    total_bytes: usize,
}

#[derive(Default)]
pub(crate) struct FrozenQueueStore {
    queues: parking_lot::Mutex<HashMap<String, SessionFrozenQueue>>,
    session_locks: parking_lot::Mutex<HashMap<String, Arc<parking_lot::Mutex<()>>>>,
    drain_locks: parking_lot::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Bumped on every discard (Abort, Clear, stop, close, purge). A delivery
    /// peeked under one generation may only be written or committed under the
    /// same one, so a stale in-flight item can never be delivered after a
    /// discard or consume an item queued after it (#522 F4 fix-confirm).
    generations: parking_lot::Mutex<HashMap<String, u64>>,
}

impl FrozenQueueStore {
    pub(crate) fn session_lock(&self, session_id: &str) -> Arc<parking_lot::Mutex<()>> {
        let mut locks = self.session_locks.lock();
        Arc::clone(
            locks
                .entry(session_id.to_owned())
                .or_insert_with(|| Arc::new(parking_lot::Mutex::new(()))),
        )
    }

    pub(crate) fn drain_lock(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.drain_locks.lock();
        Arc::clone(
            locks
                .entry(session_id.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }
}

pub(crate) enum FrozenEnqueueOutcome {
    Queued,
    NotFrozen,
    SessionStopped,
    QueueFull,
    Unavailable(String),
}

#[allow(dead_code)]
pub struct AppState {
    pub(crate) pending_approvals: parking_lot::Mutex<std::collections::HashMap<String, crate::actions::approval::PendingApproval>>,
    pub(crate) frozen_message_queue: FrozenQueueStore,
    pub config: Arc<RwLock<AppConfig>>,
    pub pty_manager: Arc<PLRwLock<PtyManager>>,
    pub session_controller: Arc<PLRwLock<SessionController>>,
    pub injection_manager: Arc<PLRwLock<InjectionManager>>,
    pub storage: Arc<SessionStorage>,
    pub event_bus: Arc<EventBus>,
    pub app_state_db: Arc<ApplicationStateDb>,
    /// Durable sub-agent run queue (#126). The `agent_run_queue` table is the source of
    /// truth for queued/running/finalized workers; `Session.agents` is a UI cache.
    pub queue_manager: Arc<QueueManager>,
    pub app_handle: Option<AppHandle>,
    /// Unified action registry, dispatched by both the Tauri and HTTP surfaces.
    /// Wrapped in `OnceLock` so `AppState` can be constructed before the registry
    /// exists and then have it attached once (avoids a construction-order cycle:
    /// the registry's actions reach back into `AppState` via `ActionContext`).
    pub registry: std::sync::OnceLock<Arc<ActionRegistry>>,
    pub transports: std::sync::OnceLock<Arc<crate::transport::TransportRegistry>>,
}

impl AppState {
    pub fn new(
        config: Arc<RwLock<AppConfig>>,
        pty_manager: Arc<PLRwLock<PtyManager>>,
        session_controller: Arc<PLRwLock<SessionController>>,
        injection_manager: Arc<PLRwLock<InjectionManager>>,
        storage: Arc<SessionStorage>,
        event_bus: Arc<EventBus>,
        app_state_db: Arc<ApplicationStateDb>,
        queue_manager: Arc<QueueManager>,
        app_handle: Option<AppHandle>,
    ) -> Self {
        session_controller.write().set_queue_repo(Arc::clone(queue_manager.repo()));
        let state = Self {
            pending_approvals: parking_lot::Mutex::new(std::collections::HashMap::new()),
            frozen_message_queue: FrozenQueueStore::default(),
            config,
            pty_manager,
            session_controller,
            injection_manager,
            storage,
            event_bus,
            app_state_db,
            queue_manager,
            app_handle,
            registry: std::sync::OnceLock::new(),
            transports: std::sync::OnceLock::new(),
        };
        state
            .pty_manager
            .read()
            .attach_transports(Arc::clone(state.transports()));
        state
    }

    /// Attach the action registry. Idempotent — the first set wins.
    pub fn set_registry(&self, registry: Arc<ActionRegistry>) {
        let _ = self.registry.set(registry);
    }

    pub fn transports(&self) -> &Arc<crate::transport::TransportRegistry> {
        self.transports.get_or_init(|| {
            // Tests must explicitly supply a scrubbed fixture root.
            #[cfg(test)]
            let claude_root = None;
            #[cfg(not(test))]
            let claude_root = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
                .map(|home| std::path::PathBuf::from(home).join(".claude").join("projects"));
            Arc::new(crate::transport::TransportRegistry::new(self.storage.sessions_dir(), claude_root.clone()).with_codex_root(claude_root.and_then(|root| root.parent()?.parent().map(|home| home.join(".codex").join("sessions")))))
        })
    }

    /// The attached registry. Panics if dispatched-through before
    /// [`AppState::set_registry`] ran (a startup-wiring bug, not a runtime path).
    pub fn registry(&self) -> &Arc<ActionRegistry> {
        self.registry
            .get()
            .expect("ActionRegistry not attached to AppState")
    }

    pub async fn emit_conversation_message(
        &self,
        session_id: &str,
        agent_id: &str,
        message: &ConversationMessage,
    ) -> Result<(), String> {
        let mut payload = serde_json::to_value(message).map_err(|error| error.to_string())?;
        if let Some(fields) = payload.as_object_mut() {
            fields.insert("session_id".into(), serde_json::json!(session_id));
            fields.insert("agent_id".into(), serde_json::json!(agent_id));
        }

        if let Some(app_handle) = self.app_handle.as_ref() {
            app_handle
                .emit("conversation-message", payload.clone())
                .map_err(|error| format!("Failed to emit Tauri conversation message: {error}"))?;
        }

        self.event_bus
            .publish(Event {
                id: uuid::Uuid::new_v4().to_string(),
                session_id: session_id.to_string(),
                cell_id: None,
                agent_id: Some(agent_id.to_string()),
                event_type: EventType::ConversationMessage,
                timestamp: message.timestamp,
                payload,
                severity: Severity::Info,
            })
            .await
    }

    pub(crate) fn frozen_session_lock(&self, session_id: &str) -> Arc<parking_lot::Mutex<()>> {
        self.frozen_message_queue.session_lock(session_id)
    }

    pub(crate) fn frozen_drain_lock(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.frozen_message_queue.drain_lock(session_id)
    }

    pub(crate) fn session_state_dir(&self, session_id: &str) -> Option<PathBuf> {
        let project = self
            .session_controller
            .read()
            .get_session(session_id)
            .map(|session| session.project_path)
            .or_else(|| {
                self.storage
                    .load_session(session_id)
                    .ok()
                    .map(|session| PathBuf::from(session.project_path))
                    .filter(|path| path.is_absolute())
            })?;
        Some(crate::session::tripwire::state_dir(&project, session_id))
    }

    pub(crate) fn is_session_stopped_for_queue(&self, session_id: &str) -> bool {
        if let Some(session) = self.session_controller.read().get_session(session_id) {
            return crate::session::tripwire::is_stopped(&session.state);
        }
        if let Ok(persisted) = self.storage.load_session(session_id) {
            return matches!(
                persisted.state.to_ascii_lowercase().as_str(),
                "completed" | "closed"
            );
        }
        false
    }

    /// Atomically checks session state + freeze marker under the per-session
    /// queue lock and, if still frozen and active, appends to both the on-disk
    /// JSONL log (`guard-frozen-queue.jsonl`) and the in-memory FIFO queue (#522 F4).
    pub(crate) fn try_enqueue_if_frozen(
        &self,
        session_id: &str,
        item: QueuedFrozenDelivery,
    ) -> FrozenEnqueueOutcome {
        let lock = self.frozen_session_lock(session_id);
        let _guard = lock.lock();
        let Some(state_dir) = self.session_state_dir(session_id) else {
            return FrozenEnqueueOutcome::NotFrozen;
        };
        match crate::guard::frozen::is_frozen(&state_dir) {
            Ok(false) => return FrozenEnqueueOutcome::NotFrozen,
            Ok(true) => {}
            Err(error) => {
                return FrozenEnqueueOutcome::Unavailable(format!(
                    "Could not check freeze state: {error}"
                ));
            }
        }
        if self.is_session_stopped_for_queue(session_id) {
            return FrozenEnqueueOutcome::SessionStopped;
        }
        let mut line = match serde_json::to_string(&item) {
            Ok(line) => line,
            Err(error) => {
                return FrozenEnqueueOutcome::Unavailable(format!(
                    "Could not serialize queued delivery: {error}"
                ));
            }
        };
        line.push('\n');
        let line_bytes = line.len();

        let mut queues = self.frozen_message_queue.queues.lock();
        let entry = queues.entry(session_id.to_owned()).or_default();
        if entry.items.len() >= MAX_FROZEN_QUEUE_ITEMS
            || entry.total_bytes.saturating_add(line_bytes) > MAX_FROZEN_QUEUE_BYTES
        {
            return FrozenEnqueueOutcome::QueueFull;
        }
        if let Err(error) = append_frozen_queue_line(&state_dir, line.as_bytes()) {
            return FrozenEnqueueOutcome::Unavailable(format!(
                "Could not persist frozen queue item: {error}"
            ));
        }
        entry.items.push_back(item);
        entry.total_bytes = entry.total_bytes.saturating_add(line_bytes);
        FrozenEnqueueOutcome::Queued
    }

    /// Returns the queue generation and a copy of the next FIFO item for
    /// draining, only if the session is still active and currently unfrozen. The
    /// item stays at the front of the queue (and on disk, and inside the capacity
    /// accounting) until [`commit_frozen_delivery`] removes it. Only the drainer
    /// (serialized by the drain lock) removes items, so while the generation is
    /// unchanged the front is still this item (#522 F4 fix-confirm).
    pub(crate) fn peek_next_frozen_delivery_if_unfrozen(
        &self,
        session_id: &str,
    ) -> Option<(u64, QueuedFrozenDelivery)> {
        let lock = self.frozen_session_lock(session_id);
        let _guard = lock.lock();
        if !self.frozen_delivery_allowed_locked(session_id) {
            return None;
        }
        let generation = self.frozen_queue_generation(session_id);
        let queues = self.frozen_message_queue.queues.lock();
        let item = queues.get(session_id)?.items.front().cloned()?;
        Some((generation, item))
    }

    /// Runs `write` while holding the per-session queue lock, only if the item
    /// peeked under `generation` may still be delivered: the session is not
    /// stopped, not frozen, and the queue was not discarded since. Abort, Clear
    /// and stop take the same lock, so they wait for an in-progress write and a
    /// write never starts after them. Returns `None` when nothing was written.
    /// The only window left is the out-of-process guard hook writing the freeze
    /// marker during the write, which no in-process lock can cover. `write` must
    /// not take the queue lock itself.
    pub(crate) fn with_frozen_delivery_gate<R>(
        &self,
        session_id: &str,
        generation: u64,
        write: impl FnOnce() -> R,
    ) -> Option<R> {
        let lock = self.frozen_session_lock(session_id);
        let _guard = lock.lock();
        if !self.frozen_delivery_allowed_locked(session_id)
            || self.frozen_queue_generation(session_id) != generation
        {
            return None;
        }
        Some(write())
    }

    /// Caller must hold `self.frozen_session_lock(session_id)`.
    fn frozen_delivery_allowed_locked(&self, session_id: &str) -> bool {
        if self.is_session_stopped_for_queue(session_id) {
            return false;
        }
        let Some(state_dir) = self.session_state_dir(session_id) else {
            return false;
        };
        !crate::guard::frozen::is_frozen(&state_dir).unwrap_or(true)
    }

    fn frozen_queue_generation(&self, session_id: &str) -> u64 {
        self.frozen_message_queue
            .generations
            .lock()
            .get(session_id)
            .copied()
            .unwrap_or(0)
    }

    /// Commits a successfully delivered item: removes the front of the queue only
    /// if the queue was not discarded since it was peeked under `generation`, and
    /// rewrites (or removes) the persisted `guard-frozen-queue.jsonl` under the
    /// per-session lock.
    pub(crate) fn commit_frozen_delivery(&self, session_id: &str, generation: u64) {
        let lock = self.frozen_session_lock(session_id);
        let _guard = lock.lock();
        if self.frozen_queue_generation(session_id) != generation {
            return;
        }
        let Some(state_dir) = self.session_state_dir(session_id) else {
            return;
        };
        let mut queues = self.frozen_message_queue.queues.lock();
        if let Some(entry) = queues.get_mut(session_id) {
            entry.items.pop_front();
            entry.total_bytes = compute_queue_bytes(&entry.items);
            if entry.items.is_empty() {
                queues.remove(session_id);
            }
        }
        let remaining = queues.get(session_id).map(|entry| &entry.items);
        if let Err(error) = rewrite_frozen_queue_file(&state_dir, remaining) {
            tracing::warn!(
                session_id,
                %error,
                "Failed to update persisted frozen delivery queue after commit"
            );
        }
    }

    /// Records a failed delivery. The item was never removed, so it stays at the
    /// front of the FIFO queue for the next resume; emits an operator event unless
    /// the session was stopped or the queue discarded meanwhile.
    pub(crate) fn report_frozen_delivery_failed(
        &self,
        session_id: &str,
        item: &QueuedFrozenDelivery,
        error: &str,
    ) {
        let kind = item.kind_label();
        let target = item.target_label().to_owned();
        let remaining_count = {
            let lock = self.frozen_session_lock(session_id);
            let _guard = lock.lock();
            if self.is_session_stopped_for_queue(session_id) {
                return;
            }
            let queues = self.frozen_message_queue.queues.lock();
            match queues.get(session_id) {
                Some(entry) => entry.items.len(),
                None => return,
            }
        };
        self.emit_frozen_delivery_failed_event(session_id, kind, &target, error, remaining_count);
    }

    /// Discards the in-memory queue and removes `guard-frozen-queue.jsonl` under
    /// the per-session lock. Emits `EventType::FrozenQueueDiscarded` when any items
    /// were discarded.
    pub(crate) fn discard_frozen_deliveries(
        &self,
        session_id: &str,
        state_dir_override: Option<&Path>,
        reason: &str,
    ) -> usize {
        let lock = self.frozen_session_lock(session_id);
        let _guard = lock.lock();
        self.discard_frozen_deliveries_locked(session_id, state_dir_override, reason)
    }

    /// Caller must hold `self.frozen_session_lock(session_id)`.
    pub(crate) fn discard_frozen_deliveries_locked(
        &self,
        session_id: &str,
        state_dir_override: Option<&Path>,
        reason: &str,
    ) -> usize {
        {
            let mut generations = self.frozen_message_queue.generations.lock();
            let generation = generations.entry(session_id.to_owned()).or_insert(0);
            *generation = generation.wrapping_add(1);
        }
        let state_dir = state_dir_override
            .map(Path::to_path_buf)
            .or_else(|| self.session_state_dir(session_id));
        let mut discarded = self
            .frozen_message_queue
            .queues
            .lock()
            .remove(session_id)
            .map_or(0, |entry| entry.items.len());
        if let Some(dir) = state_dir.as_deref() {
            let path = dir.join(FROZEN_QUEUE_FILE);
            if discarded == 0 && path.is_file() {
                if let Ok((items, _)) = read_frozen_queue_file(&path) {
                    discarded = items.len();
                }
            }
            if let Err(error) = remove_frozen_queue_file(dir) {
                tracing::warn!(
                    session_id,
                    %error,
                    "Failed to remove persisted frozen queue file"
                );
            }
        }
        if discarded > 0 {
            self.emit_frozen_queue_discarded_event(session_id, discarded, reason);
        }
        discarded
    }

    #[cfg(test)]
    pub(crate) fn frozen_queue_len(&self, session_id: &str) -> usize {
        self.frozen_message_queue
            .queues
            .lock()
            .get(session_id)
            .map_or(0, |entry| entry.items.len())
    }

    /// Loads persisted frozen delivery queues from disk on startup for every known
    /// session that is still active and still frozen (#522 F4).
    pub fn load_persisted_frozen_queues(&self) {
        let mut candidates: HashMap<String, PathBuf> = HashMap::new();
        for session in self.session_controller.read().list_sessions() {
            candidates.insert(session.id, session.project_path);
        }
        if let Ok(persisted) = self.storage.list_sessions() {
            for session in persisted {
                let project = PathBuf::from(&session.project_path);
                if project.is_absolute() {
                    candidates.entry(session.id).or_insert(project);
                }
            }
        }
        for (session_id, project_path) in candidates {
            let state_dir = crate::session::tripwire::state_dir(&project_path, &session_id);
            let queue_path = state_dir.join(FROZEN_QUEUE_FILE);
            if !queue_path.is_file() {
                continue;
            }
            let lock = self.frozen_session_lock(&session_id);
            let _guard = lock.lock();
            let still_frozen = !self.is_session_stopped_for_queue(&session_id)
                && crate::guard::frozen::is_frozen(&state_dir).unwrap_or(false);
            if !still_frozen {
                let _ = self.discard_frozen_deliveries_locked(
                    &session_id,
                    Some(&state_dir),
                    "startup_not_frozen",
                );
                continue;
            }
            match read_frozen_queue_file(&queue_path) {
                Ok((items, total_bytes)) if !items.is_empty() => {
                    let mut queues = self.frozen_message_queue.queues.lock();
                    queues.entry(session_id.clone()).or_insert(SessionFrozenQueue {
                        items,
                        total_bytes,
                    });
                }
                Ok(_) => {
                    let _ = remove_frozen_queue_file(&state_dir);
                }
                Err(error) => {
                    tracing::warn!(
                        session_id,
                        %error,
                        "Could not load persisted frozen queue file on startup"
                    );
                }
            }
        }
    }

    fn emit_frozen_queue_discarded_event(
        &self,
        session_id: &str,
        discarded_count: usize,
        reason: &str,
    ) {
        let payload = serde_json::json!({
            "session_id": session_id,
            "discarded_count": discarded_count,
            "reason": reason,
        });
        if let Some(app_handle) = self.app_handle.as_ref() {
            let _ = app_handle.emit("tripwire-frozen-queue-discarded", payload.clone());
        }
        let event = Event {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: session_id.to_owned(),
            cell_id: None,
            agent_id: None,
            event_type: EventType::FrozenQueueDiscarded,
            timestamp: chrono::Utc::now(),
            payload,
            severity: Severity::Warning,
        };
        if let Err(error) = self.event_bus.publish_sync(event) {
            tracing::warn!(
                session_id,
                %error,
                "Failed to publish frozen queue discarded event"
            );
        }
    }

    fn emit_frozen_delivery_failed_event(
        &self,
        session_id: &str,
        kind: &str,
        target: &str,
        error_message: &str,
        remaining_count: usize,
    ) {
        let payload = serde_json::json!({
            "session_id": session_id,
            "kind": kind,
            "target": target,
            "error": error_message,
            "remaining_count": remaining_count,
        });
        if let Some(app_handle) = self.app_handle.as_ref() {
            let _ = app_handle.emit("tripwire-frozen-delivery-failed", payload.clone());
        }
        let event = Event {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: session_id.to_owned(),
            cell_id: None,
            agent_id: Some(target.to_owned()),
            event_type: EventType::FrozenDeliveryFailed,
            timestamp: chrono::Utc::now(),
            payload,
            severity: Severity::Error,
        };
        if let Err(error) = self.event_bus.publish_sync(event) {
            tracing::warn!(
                session_id,
                %error,
                "Failed to publish frozen delivery failed event"
            );
        }
    }
}

fn compute_queue_bytes(items: &VecDeque<QueuedFrozenDelivery>) -> usize {
    items
        .iter()
        .map(|item| serde_json::to_string(item).map_or(0, |s| s.len() + 1))
        .sum()
}

fn append_frozen_queue_line(state_dir: &Path, line: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(state_dir)?;
    let path = state_dir.join(FROZEN_QUEUE_FILE);
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(line)?;
    file.sync_data()
}

fn rewrite_frozen_queue_file(
    state_dir: &Path,
    items: Option<&VecDeque<QueuedFrozenDelivery>>,
) -> std::io::Result<()> {
    let Some(items) = items.filter(|items| !items.is_empty()) else {
        return remove_frozen_queue_file(state_dir);
    };
    std::fs::create_dir_all(state_dir)?;
    let path = state_dir.join(FROZEN_QUEUE_FILE);
    let mut tmp = tempfile::NamedTempFile::new_in(state_dir)?;
    for item in items {
        let mut line = serde_json::to_string(item)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        line.push('\n');
        tmp.write_all(line.as_bytes())?;
    }
    tmp.as_file().sync_data()?;
    tmp.persist(path).map(|_| ()).map_err(|e| e.error)
}

fn remove_frozen_queue_file(state_dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(state_dir.join(FROZEN_QUEUE_FILE)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn read_frozen_queue_file(path: &Path) -> std::io::Result<(VecDeque<QueuedFrozenDelivery>, usize)> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take((MAX_FROZEN_QUEUE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut items = VecDeque::new();
    let mut total_bytes = 0usize;
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let line_len = trimmed.len() + 1;
        if items.len() >= MAX_FROZEN_QUEUE_ITEMS
            || total_bytes.saturating_add(line_len) > MAX_FROZEN_QUEUE_BYTES
        {
            break;
        }
        match serde_json::from_str::<QueuedFrozenDelivery>(trimmed) {
            Ok(item) => {
                items.push_back(item);
                total_bytes = total_bytes.saturating_add(line_len);
            }
            Err(error) => {
                tracing::warn!(%error, "Skipping malformed line in guard-frozen-queue.jsonl");
            }
        }
    }
    Ok((items, total_bytes))
}
