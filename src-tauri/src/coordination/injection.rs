use std::sync::Arc;

use chrono::{DateTime, Utc};
use parking_lot::RwLock;
use thiserror::Error;

use crate::pty::{PtyError, PtyManager};
use crate::storage::SessionStorage;
use crate::tauri_shim::{AppHandle, Emitter};

use super::{CoordinationMessage, StateManager, WorkerStateInfo};

/// Session ownership belongs to the live event envelope, not the persisted log.
#[derive(Clone, serde::Serialize)]
pub(crate) struct CoordinationMessageEvent<'a> {
    session_id: &'a str,
    #[serde(flatten)]
    message: &'a CoordinationMessage,
}

impl<'a> CoordinationMessageEvent<'a> {
    pub(crate) fn new(session_id: &'a str, message: &'a CoordinationMessage) -> Self {
        Self { session_id, message }
    }
}

/// Sender-side facts captured around a successful PTY injection.
///
/// `payload_bytes_written` and `submit_bytes_written` are measured from the actual PTY
/// writes (#256): the sanitized payload delivered inside the bracketed-paste envelope and
/// the discrete Enter write, respectively — they are not echoes of the request flags. The
/// optional PTY values are raw snapshots and compatibility counters captured immediately
/// around the write. The HTTP inject routes perform the bounded post-submit observation from the
/// after-write snapshot; neither kind of ring change proves that the agent took a turn.
#[derive(Debug, Clone)]
pub struct InjectionReceipt {
    /// Runtime generation admitted for this write, never a later same-ID seat.
    pub instance_id: uuid::Uuid,
    /// A proven operator write admitted into a frozen hive (#499). A submit
    /// retry for this receipt takes the same operator path.
    pub operator_while_frozen: bool,
    /// Protocol sends write no terminal bytes. Only correlated turn start confirms.
    pub protocol_delivery: Option<crate::delivery::Delivery>,
    pub protocol_submission_requested: bool,
    /// Exact marker in the submitted payload; absent for staging writes.
    pub nonce: Option<String>,
    pub confirmation_since: Option<DateTime<Utc>>,
    pub confirmation_expires: Option<std::time::Instant>,
    pub write_started_at: DateTime<Utc>,
    pub submitted_at: DateTime<Utc>,
    pub observation_started_at: DateTime<Utc>,
    pub payload_bytes_written: usize,
    pub submit_keystroke_issued: bool,
    pub submit_bytes_written: usize,
    pub pty_output_before: Option<String>,
    pub pty_output_after_write: Option<String>,
    pub pty_activity_observed: Option<bool>,
    pub pty_output_bytes_before: Option<usize>,
    pub pty_output_bytes_after_write: Option<usize>,
    pub pty_output_bytes_after: Option<usize>,
    pub observation_window_ms: u64,
    pub observation_elapsed_ms: u64,
}

#[derive(Debug, Error)]
pub enum InjectionError {
    #[error("hive_frozen: review the tripwire in Hive Manager")]
    HiveFrozen,
    #[allow(dead_code)]
    #[error("Session not found: {0}")]
    SessionNotFound(String),
    #[allow(dead_code)]
    #[error("Agent not found: {0}")]
    AgentNotFound(String),
    #[error("Not authorized: {0}")]
    NotAuthorized(String),
    #[error("PTY error: {0}")]
    PtyError(String),
    #[error("Storage error: {0}")]
    StorageError(String),
}

impl From<PtyError> for InjectionError {
    fn from(error: PtyError) -> Self {
        match error {
            PtyError::HiveFrozen => Self::HiveFrozen,
            other => Self::PtyError(other.to_string()),
        }
    }
}

/// Manages Queen injection and coordination
pub struct InjectionManager {
    pty_manager: Arc<RwLock<PtyManager>>,
    storage: SessionStorage,
    app_handle: Option<AppHandle>,
}

impl InjectionManager {
    /// Create a new injection manager
    pub fn new(pty_manager: Arc<RwLock<PtyManager>>, storage: SessionStorage) -> Self {
        Self {
            pty_manager,
            storage,
            app_handle: None,
        }
    }

    /// Set the app handle for event emission
    pub fn set_app_handle(&mut self, handle: AppHandle) {
        self.app_handle = Some(handle);
    }

    fn record_delivered_message(&self, session_id: &str, message: &CoordinationMessage) {
        if let Err(error) = self.storage.append_coordination_log(session_id, message) {
            // Deliveries cannot safely be repeated just because their log write failed.
            tracing::warn!(session_id, %error, "Input delivered but coordination log write failed");
            return;
        }
        if let Some(app_handle) = &self.app_handle {
            let _ = app_handle.emit("coordination-message", &CoordinationMessageEvent::new(session_id, message));
        }
    }

    /// Queen injects a message to a worker
    pub fn queen_inject(
        &self,
        session_id: &str,
        queen_id: &str,
        target_worker_id: &str,
        message: &str,
        submit: bool,
    ) -> Result<InjectionReceipt, InjectionError> {
        // Validate sender is Queen (ID should end with -queen)
        if !queen_id.ends_with("-queen") {
            return Err(InjectionError::NotAuthorized(
                "Only Queen can inject messages to workers".to_string(),
            ));
        }
        if is_qa_worker_id(target_worker_id) {
            return Err(InjectionError::NotAuthorized(
                "Queen cannot inject directly into QA workers".to_string(),
            ));
        }

        // Log to coordination.log
        let coord_message = if target_worker_id.ends_with("-evaluator") {
            CoordinationMessage::milestone_ready(
                &format_agent_display(queen_id),
                &format_agent_display(target_worker_id),
                message,
            )
        } else {
            CoordinationMessage::task(
                &format_agent_display(queen_id),
                &format_agent_display(target_worker_id),
                message,
            )
        };

        self.pty_manager.read().ensure_session_input_unfrozen(session_id)?;
        let receipt = self.write_to_agent(target_worker_id, message, submit)?;
        self.record_delivered_message(session_id, &coord_message);

        if target_worker_id.ends_with("-evaluator") {
            self.write_session_peer_message(session_id, |state| {
                state.write_milestone_ready(queen_id, target_worker_id, message)
            })?;
        }

        Ok(receipt)
    }

    /// Evaluator injects a message to the Queen or its QA workers.
    pub fn evaluator_inject(
        &self,
        session_id: &str,
        evaluator_id: &str,
        target_agent_id: &str,
        message: &str,
        submit: bool,
    ) -> Result<InjectionReceipt, InjectionError> {
        if !evaluator_id.ends_with("-evaluator") {
            return Err(InjectionError::NotAuthorized(
                "Only the Evaluator can inject peer QA messages".to_string(),
            ));
        }
        if is_queen_worker_id(target_agent_id) {
            return Err(InjectionError::NotAuthorized(
                "Evaluator cannot inject directly into Queen workers".to_string(),
            ));
        }
        let target_is_queen = target_agent_id.ends_with("-queen");
        let target_is_qa_worker = is_qa_worker_id(target_agent_id);
        if !target_is_queen && !target_is_qa_worker {
            return Err(InjectionError::NotAuthorized(
                "Evaluator can only inject into the Queen or QA workers".to_string(),
            ));
        }

        let coord_message = if target_is_queen {
            CoordinationMessage::qa_verdict(
                &format_agent_display(evaluator_id),
                &format_agent_display(target_agent_id),
                message,
            )
        } else {
            CoordinationMessage::peer_feedback(
                &format_agent_display(evaluator_id),
                &format_agent_display(target_agent_id),
                message,
            )
        };

        self.pty_manager.read().ensure_session_input_unfrozen(session_id)?;
        let receipt = self.write_to_agent(target_agent_id, message, submit)?;
        self.record_delivered_message(session_id, &coord_message);

        if target_is_queen {
            self.write_session_peer_message(session_id, |state| {
                state.write_qa_verdict(evaluator_id, target_agent_id, message, None)
            })?;
        } else {
            self.write_session_peer_message(session_id, |state| {
                state.write_evaluator_feedback(evaluator_id, target_agent_id, message)
            })?;
        }

        Ok(receipt)
    }

    /// Queen initiates a branch switch for all workers
    pub fn queen_switch_branch(
        &self,
        session_id: &str,
        queen_id: &str,
        worker_ids: &[String],
        branch: &str,
    ) -> Result<Vec<(String, Result<(), InjectionError>)>, InjectionError> {
        // Validate sender is Queen (ID should end with -queen)
        if !queen_id.ends_with("-queen") {
            return Err(InjectionError::NotAuthorized(
                "Only Queen can initiate branch switches".to_string(),
            ));
        }

        self.pty_manager.read().ensure_session_input_unfrozen(session_id)?;
        for worker_id in worker_ids {
            self.pty_manager.read().ensure_input_unfrozen(worker_id)?;
        }

        // Ctrl+C first to interrupt any running command
        let git_command = format!("\x03git switch {}", branch);

        let mut results = Vec::new();
        for worker_id in worker_ids {
            // Shell control commands must not receive conversational nonce decoration.
            let result = self
                .pty_manager
                .read()
                .submit(worker_id, git_command.as_bytes())
                .map(|_| ())
                .map_err(InjectionError::from);

            if matches!(result, Err(InjectionError::HiveFrozen)) {
                return Err(InjectionError::HiveFrozen);
            }

            let status = if result.is_ok() { "initiated" } else { "failed" };
            let log_msg = format!(
                "[BRANCH SWITCH] Worker {} switch to '{}': {}",
                format_agent_display(worker_id),
                branch,
                status
            );
            let _ = self.log_system_message(session_id, &format_agent_display(worker_id), &log_msg);

            results.push((worker_id.clone(), result));
        }

        let message = format!("[BRANCH SWITCH] Switching all workers to branch: {}", branch);
        self.record_delivered_message(session_id, &CoordinationMessage::system("ALL", &message));
        Ok(results)
    }

    /// Write a message to an agent's PTY, optionally pressing Enter to submit it.
    pub fn write_to_agent(
        &self,
        agent_id: &str,
        message: &str,
        submit: bool,
    ) -> Result<InjectionReceipt, InjectionError> {
        self.write_to_agent_as(agent_id, message, submit, false)
    }

    fn write_to_agent_as(
        &self,
        agent_id: &str,
        message: &str,
        submit: bool,
        operator_while_frozen: bool,
    ) -> Result<InjectionReceipt, InjectionError> {
        let pty_manager = self.pty_manager.read();
        let check_unfrozen = || if operator_while_frozen { Ok(()) } else { pty_manager.ensure_input_unfrozen(agent_id) };
        check_unfrozen()?;
        let instance_id = pty_manager.instance_id(agent_id)
            .ok_or_else(|| InjectionError::AgentNotFound(agent_id.to_owned()))?;
        let write_started_at = Utc::now();
        let protocol = pty_manager.with_current_instance(agent_id, instance_id, |_| pty_manager.protocol_agent(agent_id))
            .ok_or_else(|| InjectionError::AgentNotFound(agent_id.to_owned()))?;
        if let Some(entry)=protocol {
            check_unfrozen()?;
            let text=message.trim_end_matches(&['\r','\n'][..]);
            let started=std::time::Instant::now();
            let delivery=entry.transport.send_input(text,submit).map_err(InjectionError::PtyError)?;
            let submitted_at=Utc::now();
            return Ok(InjectionReceipt {
                instance_id,
                operator_while_frozen,
                protocol_delivery:Some(delivery), protocol_submission_requested:submit, nonce:None,confirmation_since:None,confirmation_expires:None,
                write_started_at,submitted_at,observation_started_at:submitted_at,payload_bytes_written:text.len(),
                submit_keystroke_issued:false,submit_bytes_written:0,pty_output_before:None,pty_output_after_write:None,
                pty_activity_observed:None,pty_output_bytes_before:None,pty_output_bytes_after_write:None,pty_output_bytes_after:None,
                observation_window_ms:0,observation_elapsed_ms:started.elapsed().as_millis() as u64,
            });
        }
        let pty_output_before = pty_manager.recent_output(agent_id);

        // Strip any existing line endings first
        let clean_message = message.trim_end_matches(&['\r', '\n'][..]);
        let nonce = (submit && !clean_message.is_empty()).then(|| format!("[hive-msg:{}]", &uuid::Uuid::new_v4().simple().to_string()[..8]));
        let submitted_message = nonce.as_ref().map(|nonce| format!("{clean_message}\n{nonce}"));
        let clean_message = submitted_message.as_deref().unwrap_or(clean_message);

        // Byte counts are measured from the actual PTY writes (#256): the payload count
        // is what survived bracketed-paste sanitization, and the submit count is the
        // discrete Enter write itself — not echoes of the request flags.
        let (payload_bytes_written, submit_bytes_written) = if submit {
            let submit_result = if operator_while_frozen {
                pty_manager.submit_instance_as_operator(agent_id, instance_id, clean_message.as_bytes())
            } else {
                pty_manager.submit_instance(agent_id, instance_id, clean_message.as_bytes())
            }
            .map_err(InjectionError::from)?;
            (
                submit_result.payload_bytes_written,
                submit_result.submit_bytes_written,
            )
        } else {
            if operator_while_frozen {
                pty_manager.write_instance_as_operator(agent_id, instance_id, clean_message.as_bytes())
            } else {
                pty_manager.write_instance(agent_id, instance_id, clean_message.as_bytes())
            }
            .map_err(InjectionError::from)?;
            (clean_message.len(), 0)
        };
        let submit_keystroke_issued = submit_bytes_written > 0;
        // This timestamp is deliberately after the successful submit/write call. Adapter submit
        // gaps can be much longer than the stall threshold; a pre-write timestamp would make a
        // just-finished injection look stale and could treat a heartbeat during the gap as recovery.
        let submitted_at = Utc::now();
        let pty_output_after_write = pty_manager.recent_output(agent_id);
        let pty_output_bytes_before = pty_output_before.as_ref().map(String::len);
        let pty_output_bytes_after_write = pty_output_after_write.as_ref().map(String::len);
        let pty_activity_observed = match (&pty_output_before, &pty_output_after_write) {
            (Some(before), Some(after)) => Some(before != after),
            _ => None,
        };

        tracing::info!("=== INJECTION COMPLETE ===");

        Ok(InjectionReceipt {
            instance_id,
            operator_while_frozen,
            protocol_delivery: None,
            protocol_submission_requested: false,
            confirmation_expires: None,
            confirmation_since: nonce.as_ref().map(|_| write_started_at),
            nonce,
            write_started_at,
            submitted_at,
            observation_started_at: submitted_at,
            payload_bytes_written,
            submit_keystroke_issued,
            submit_bytes_written,
            pty_output_before,
            pty_output_after_write,
            pty_activity_observed,
            pty_output_bytes_before,
            pty_output_bytes_after_write,
            pty_output_bytes_after: pty_output_bytes_after_write,
            observation_window_ms: 0,
            observation_elapsed_ms: 0,
        })
    }

    /// Direct injection from operator to any agent (bypasses Queen authorization)
    pub fn operator_inject(
        &self,
        session_id: &str,
        target_agent_id: &str,
        message: &str,
        submit: bool,
    ) -> Result<InjectionReceipt, InjectionError> {
        self.operator_inject_as(session_id, target_agent_id, message, submit, false)
    }

    /// Operator injection whose sender is proven: the frontend action, or an HTTP
    /// request carrying the operator token (#499). It is admitted while the hive is
    /// frozen. Agent injections never are, and tool calls stay frozen either way.
    pub fn operator_inject_verified(
        &self,
        session_id: &str,
        target_agent_id: &str,
        message: &str,
        submit: bool,
    ) -> Result<InjectionReceipt, InjectionError> {
        self.operator_inject_as(session_id, target_agent_id, message, submit, true)
    }

    fn operator_inject_as(
        &self,
        session_id: &str,
        target_agent_id: &str,
        message: &str,
        submit: bool,
        verified: bool,
    ) -> Result<InjectionReceipt, InjectionError> {
        let frozen = match self.pty_manager.read().ensure_session_input_unfrozen(session_id) {
            Ok(()) => false,
            Err(error) => match InjectionError::from(error) {
                InjectionError::HiveFrozen if verified => true,
                error => return Err(error),
            },
        };
        // The target must belong to this session: the bypass is scoped to it.
        if frozen && crate::session::tripwire::managed_session_id(target_agent_id) != Some(session_id) {
            return Err(InjectionError::HiveFrozen);
        }
        let label = if frozen { "[OPERATOR, hive frozen]" } else { "[OPERATOR]" };
        let coord_message = CoordinationMessage::system(
            &format_agent_display(target_agent_id),
            &format!("{label} {message}"),
        );
        if frozen {
            tracing::warn!(session_id, target_agent_id, "Operator injection admitted while the hive is frozen");
        }
        let receipt = self.write_to_agent_as(target_agent_id, message, submit, frozen)?;
        self.record_delivered_message(session_id, &coord_message);

        Ok(receipt)
    }

    /// Notify Queen of new worker availability (logs only, no PTY injection)
    /// Queen spawns workers via HTTP API, so she already knows - no need to inject back
    pub fn notify_queen_worker_added(
        &self,
        session_id: &str,
        queen_id: &str,
        worker: &WorkerStateInfo,
    ) -> Result<(), InjectionError> {
        let message = format!(
            "[SYSTEM] New worker available: {} ({}) - {}",
            worker.id, worker.role.label, worker.cli
        );

        // Log to coordination.log (for audit purposes)
        let coord_message = CoordinationMessage::system(&format_agent_display(queen_id), &message);

        self.storage
            .append_coordination_log(session_id, &coord_message)
            .map_err(|e| InjectionError::StorageError(e.to_string()))?;

        // NOTE: We intentionally do NOT write to Queen's PTY here.
        // Queen spawns workers via HTTP API, so she already knows about them.
        // Injecting back would cause confusing "self-injection" in her terminal.

        // Emit event for UI
        if let Some(ref app_handle) = self.app_handle {
            let _ = app_handle.emit("coordination-message", &CoordinationMessageEvent::new(session_id, &coord_message));
        }

        Ok(())
    }

    /// Notify Queen of worker status change
    #[allow(dead_code)]
    pub fn notify_queen_worker_status(
        &self,
        session_id: &str,
        queen_id: &str,
        worker_id: &str,
        status: &str,
    ) -> Result<(), InjectionError> {
        let message = format!(
            "[SYSTEM] Worker {} status changed: {}",
            format_agent_display(worker_id),
            status
        );

        let coord_message = CoordinationMessage::system(&format_agent_display(queen_id), &message);

        self.storage
            .append_coordination_log(session_id, &coord_message)
            .map_err(|e| InjectionError::StorageError(e.to_string()))?;

        // Emit event for UI
        if let Some(ref app_handle) = self.app_handle {
            let _ = app_handle.emit("coordination-message", &CoordinationMessageEvent::new(session_id, &coord_message));
        }

        Ok(())
    }

    /// Log a system message to coordination log
    pub fn log_system_message(
        &self,
        session_id: &str,
        target: &str,
        message: &str,
    ) -> Result<(), InjectionError> {
        let coord_message = CoordinationMessage::system(target, message);

        self.storage
            .append_coordination_log(session_id, &coord_message)
            .map_err(|e| InjectionError::StorageError(e.to_string()))?;

        if let Some(ref app_handle) = self.app_handle {
            let _ = app_handle.emit("coordination-message", &CoordinationMessageEvent::new(session_id, &coord_message));
        }

        Ok(())
    }

    /// Log a progress message from an agent
    #[allow(dead_code)]
    pub fn log_progress(
        &self,
        session_id: &str,
        from_agent: &str,
        message: &str,
    ) -> Result<(), InjectionError> {
        let coord_message = CoordinationMessage::progress(&format_agent_display(from_agent), message);

        self.storage
            .append_coordination_log(session_id, &coord_message)
            .map_err(|e| InjectionError::StorageError(e.to_string()))?;

        if let Some(ref app_handle) = self.app_handle {
            let _ = app_handle.emit("coordination-message", &CoordinationMessageEvent::new(session_id, &coord_message));
        }

        Ok(())
    }

    /// Get the coordination log
    pub fn get_coordination_log(
        &self,
        session_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<CoordinationMessage>, InjectionError> {
        self.storage
            .read_coordination_log(session_id, limit)
            .map_err(|e| InjectionError::StorageError(e.to_string()))
    }

    /// Broadcast a message to all workers in a session
    #[allow(dead_code)]
    pub fn broadcast_to_workers(
        &self,
        session_id: &str,
        queen_id: &str,
        worker_ids: &[String],
        message: &str,
    ) -> Result<(), InjectionError> {
        for worker_id in worker_ids {
            self.queen_inject(session_id, queen_id, worker_id, message, true)?;
        }
        Ok(())
    }

    fn write_session_peer_message<F>(&self, session_id: &str, write_fn: F) -> Result<(), InjectionError>
    where
        F: FnOnce(&StateManager) -> Result<(), super::StateError>,
    {
        let persisted = self
            .storage
            .load_session(session_id)
            .map_err(|e| InjectionError::StorageError(e.to_string()))?;
        let session_path = std::path::PathBuf::from(persisted.project_path)
            .join(".hive-manager")
            .join(session_id);
        let state = StateManager::new(session_path);
        write_fn(&state).map_err(|e| InjectionError::StorageError(e.to_string()))
    }

}

fn is_qa_worker_id(agent_id: &str) -> bool {
    agent_id.contains("-qa-worker-")
}

fn is_queen_worker_id(agent_id: &str) -> bool {
    agent_id.contains("-worker-") && !agent_id.contains("-qa-worker-")
}

/// Format agent ID for display (extract role from full ID)
fn format_agent_display(agent_id: &str) -> String {
    // IDs are like "session-id-queen" or "session-id-worker-1"
    // Extract the role part
    if agent_id.ends_with("-queen") {
        "QUEEN".to_string()
    } else if agent_id.ends_with("-evaluator") {
        "EVALUATOR".to_string()
    } else if agent_id.contains("-qa-worker-") {
        if let Some(idx) = agent_id.rfind("-qa-worker-") {
            format!("QA-WORKER-{}", &agent_id[idx + 11..])
        } else {
            "QA-WORKER".to_string()
        }
    } else if agent_id.contains("-worker-") {
        // Extract worker number
        if let Some(idx) = agent_id.rfind("-worker-") {
            format!("WORKER-{}", &agent_id[idx + 8..])
        } else {
            "WORKER".to_string()
        }
    } else if agent_id.contains("-planner-") {
        // Extract planner number
        if let Some(idx) = agent_id.rfind("-planner-") {
            let suffix = &agent_id[idx + 9..];
            if let Some(end_idx) = suffix.find('-') {
                format!("PLANNER-{}", &suffix[..end_idx])
            } else {
                format!("PLANNER-{}", suffix)
            }
        } else {
            "PLANNER".to_string()
        }
    } else {
        agent_id.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r3_live_coordination_event_adds_session_without_changing_log_message() {
        let message = CoordinationMessage::task("QUEEN", "WORKER-1", "Synthetic directive");
        let original = serde_json::to_value(&message).unwrap();
        assert!(original.get("session_id").is_none());
        for session_id in ["session-alpha", "session-beta"] {
            let event = CoordinationMessageEvent::new(session_id, &message);
            let mut expected = original.clone();
            expected["session_id"] = serde_json::json!(session_id);
            assert_eq!(serde_json::to_value(event).unwrap(), expected);
        }
        assert_eq!(serde_json::to_value(&message).unwrap(), original);
    }

    #[cfg(windows)]
    #[test]
    fn branch_switch_submits_without_nonce_but_messages_keep_nonce() {
        let root = tempfile::tempdir().unwrap();
        let storage = SessionStorage::new_with_base(root.path().to_path_buf()).unwrap();
        storage.create_session_dir("test").unwrap();
        let pty = Arc::new(RwLock::new(PtyManager::new()));
        pty.read().create_session(
            "test-worker-1".into(),
            crate::pty::AgentRole::Worker { index: 1, parent: None },
            "claude", &[], None, 80, 24,
        ).unwrap();
        let manager = InjectionManager::new(Arc::clone(&pty), storage);
        assert!(matches!(manager.queen_switch_branch("test", "test-worker-1", &[], "topic"),
            Err(InjectionError::NotAuthorized(_))));
        let results = manager.queen_switch_branch("test", "test-queen",
            &["test-worker-1".into(), "missing-worker-2".into()], "topic").unwrap();
        assert!(results[0].1.is_ok());
        assert!(matches!(results[1].1, Err(InjectionError::PtyError(_))));
        let writes = pty.read().write_records_for_test("test-worker-1").unwrap();
        let payload = writes.concat();
        let payload = String::from_utf8(payload).unwrap();
        assert!(payload.contains("git switch topic"));
        assert!(!payload.contains("[hive-msg:"));
        assert_eq!(writes.last().unwrap(), b"\r");

        let receipt = manager.write_to_agent("test-worker-1", "ordinary message", true).unwrap();
        let nonce = receipt.nonce.unwrap();
        let writes = pty.read().write_records_for_test("test-worker-1").unwrap();
        assert!(String::from_utf8(writes.concat()).unwrap().contains(&nonce));
        assert_eq!(writes.last().unwrap(), b"\r");
    }

    #[test]
    fn test_format_agent_display() {
        assert_eq!(format_agent_display("abc123-queen"), "QUEEN");
        assert_eq!(format_agent_display("abc123-evaluator"), "EVALUATOR");
        assert_eq!(format_agent_display("abc123-qa-worker-3"), "QA-WORKER-3");
        assert_eq!(format_agent_display("abc123-worker-1"), "WORKER-1");
        assert_eq!(format_agent_display("abc123-worker-12"), "WORKER-12");
        assert_eq!(format_agent_display("abc123-planner-1"), "PLANNER-1");
        assert_eq!(format_agent_display("abc123-planner-1-worker-2"), "WORKER-2");
    }

    #[test]
    fn test_role_boundaries() {
        assert!(is_qa_worker_id("abc123-qa-worker-2"));
        assert!(!is_qa_worker_id("abc123-worker-2"));
        assert!(is_queen_worker_id("abc123-worker-2"));
        assert!(!is_queen_worker_id("abc123-qa-worker-2"));
        assert!(!is_queen_worker_id("abc123-evaluator"));
    }
}
