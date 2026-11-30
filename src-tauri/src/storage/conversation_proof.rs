//! Canonical conversation envelopes and authenticated reviewer proof.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};

use chrono::Utc;

use super::{parse_conversation_entries, ConversationMessage, SessionStorage, StorageError};

/// App-owned transcript entry. The authentication marker is not part of the
/// public conversation message or its user-controlled renderer payload.
pub(crate) struct StoredConversationEntry {
    pub message: ConversationMessage,
    pub authenticated_actor: Option<String>,
}

impl SessionStorage {
    /// Called with a verified actor only by the token-authenticated append route.
    pub(crate) async fn append_conversation_message_from(
        &self,
        session_id: &str,
        agent_id: &str,
        from: &str,
        content: &str,
        authenticated_actor: Option<String>,
    ) -> Result<ConversationMessage, StorageError> {
        let (renderer, data) = crate::actions::render::content_payload(content);
        let message = ConversationMessage {
            timestamp: Utc::now(),
            from: from.to_string(),
            content: content.to_string(),
            renderer,
            data,
        };
        self.append_conversation_entry(session_id, agent_id, message, authenticated_actor)
            .await
    }

    /// Preserve structured metadata alongside the human-readable conversation body.
    pub async fn append_conversation_envelope(
        &self,
        session_id: &str,
        agent_id: &str,
        from: &str,
        content: &str,
        renderer: Option<String>,
        data: Option<serde_json::Value>,
    ) -> Result<ConversationMessage, StorageError> {
        let message = ConversationMessage {
            timestamp: Utc::now(),
            from: from.to_string(),
            content: content.to_string(),
            renderer,
            data,
        };
        self.append_conversation_entry(session_id, agent_id, message, None)
            .await
    }

    async fn append_conversation_entry(
        &self,
        session_id: &str,
        agent_id: &str,
        message: ConversationMessage,
        authenticated_actor: Option<String>,
    ) -> Result<ConversationMessage, StorageError> {
        let conversations_dir = self.session_dir(session_id).join("conversations");
        fs::create_dir_all(&conversations_dir)?;
        let path = self.conversation_file_path(session_id, agent_id);
        // Always write the server's metadata line. User content starting with the
        // marker then remains body text and cannot mint an approval on reload.
        let mut metadata = serde_json::json!({
            "renderer": message.renderer, "data": message.data, "body_bytes": message.content.len(),
        });
        if let Some(actor) = authenticated_actor {
            metadata["authenticated_actor"] = serde_json::Value::String(actor);
        }
        let metadata = format!("<!-- hive-envelope: {metadata} -->\n");
        let entry = format!(
            "---\n[{}] from @{}\n{}{}\n\n",
            message.timestamp.to_rfc3339(),
            message.from,
            metadata,
            message.content
        );

        tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
            let mut file = OpenOptions::new().create(true).append(true).open(path)?;
            file.write_all(entry.as_bytes())?;
            Ok(())
        })
        .await
        .map_err(|e| {
            StorageError::InvalidPath(format!("Join error in append conversation: {}", e))
        })??;

        Ok(message)
    }

    /// Read only the canonical shared conversation for reviewer proof. Never
    /// seek into the middle of an entry: its body can contain fake envelopes.
    pub(crate) fn authenticated_shared_conversation(
        &self,
        session_id: &str,
    ) -> Result<Vec<StoredConversationEntry>, StorageError> {
        const MAX_EVIDENCE_BYTES: u64 = 4 * 1024 * 1024;
        const MAX_ENTRIES: usize = 128;
        let file = match fs::File::open(self.conversation_file_path(session_id, "shared")) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut content = String::new();
        file.take(MAX_EVIDENCE_BYTES + 1)
            .read_to_string(&mut content)?;
        if content.len() as u64 > MAX_EVIDENCE_BYTES {
            return Err(StorageError::InvalidPath(
                "Shared reviewer evidence exceeds its read budget".into(),
            ));
        }
        Ok(parse_conversation_entries(&content)
            .into_iter()
            .rev()
            .filter(|entry| entry.authenticated_actor.is_some())
            .take(MAX_ENTRIES)
            .collect())
    }
}
