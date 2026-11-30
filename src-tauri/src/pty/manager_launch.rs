use std::collections::HashSet;
use std::sync::atomic::Ordering;

use parking_lot::Mutex;

use super::{managed_session_id, AgentRole, PtyError, PtyManager};

pub(super) struct LaunchPreparation<'a> {
    launches: &'a Mutex<HashSet<String>>,
    id: String,
}

impl Drop for LaunchPreparation<'_> {
    fn drop(&mut self) {
        self.launches.lock().remove(&self.id);
    }
}

impl PtyManager {
    pub(super) fn selected_protocol(
        &self,
        id: &str,
        role: &AgentRole,
        command: &str,
    ) -> Option<crate::domain::agent_transport::AgentTransportKind> {
        let session_id = managed_session_id(id)?;
        let enabled = self
            .agent_transports
            .read()
            .get(session_id)
            .cloned()
            .unwrap_or_default();
        crate::domain::agent_transport::selected_transport(&enabled, command, role)
    }

    pub(super) fn reserve_launch(
        &self,
        id: &str,
        protocol: bool,
    ) -> Result<LaunchPreparation<'_>, PtyError> {
        let mut lifecycle = self.lifecycle.lock();
        if !self.preparing_launches.lock().insert(id.to_owned()) {
            return Err(PtyError::CreateError(format!(
                "Agent runtime already exists: {id}"
            )));
        }
        let preparation = LaunchPreparation {
            launches: &self.preparing_launches,
            id: id.to_owned(),
        };
        loop {
            if self.starting_transports.read().contains_key(id) || self.protocol_agent(id).is_some()
            {
                return Err(PtyError::CreateError(format!(
                    "Agent runtime already exists: {id}"
                )));
            }
            let existing = self.sessions.read().get(id).cloned();
            let Some(existing) = existing else {
                break;
            };
            if protocol || existing.is_alive() {
                return Err(PtyError::CreateError(format!(
                    "PTY session already exists: {id}"
                )));
            }

            // Reap a dead handle before changing any files owned by its seat.
            existing.kill()?;
            self.sessions.write().remove(id);
            self.revoke_seat_credentials(id);
            self.instances.write().remove(id);
            drop(lifecycle);
            self.release_session_master(&existing);
            drop(existing);
            lifecycle = self.lifecycle.lock();
        }
        if protocol && self.transport_shutdown.load(Ordering::Acquire) {
            return Err(PtyError::CreateError(
                "Transport manager is shutting down".into(),
            ));
        }
        Ok(preparation)
    }
}
